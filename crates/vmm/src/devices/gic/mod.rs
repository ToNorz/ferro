//! A GICv3 interrupt controller, emulated in userspace.
//!
//! Apple Silicon has no GIC a guest can use, and Hypervisor.framework's in-kernel one needs
//! macOS 15, so the VMM emulates the parts of a GICv3 Linux uses:
//!
//! - the **distributor** ([`dist`]): shared peripheral interrupts (SPIs) from devices, their
//!   enables, priorities, trigger modes and which vCPU each is routed to;
//! - one **redistributor** per vCPU ([`redist`]): that vCPU's software-generated (SGI) and
//!   private peripheral (PPI) interrupts, such as its timer;
//! - the **CPU interface** ([`cpuif`]): the `ICC_*` system registers a vCPU uses to
//!   acknowledge and end interrupts, set its priority mask and send SGIs to other vCPUs.
//!   Hypervisor.framework traps them and the vCPU loop hands them over.
//!
//! The model is single security state (`GICD_CTLR.DS` = 1), affinity routing only, no
//! LPIs or ITS, 5 priority bits. All of its state is behind one lock. After any change it
//! works out each vCPU's IRQ line, and kicks a vCPU whose line has just gone up so it
//! notices straight away.

mod cpuif;
mod dist;
mod redist;

use std::sync::{Arc, Mutex, MutexGuard};

pub use dist::GicDistributor;
pub use redist::GicRedistributors;

use super::irq::IrqSink;
use crate::Result;
use crate::arch::aarch64::sysreg::mpidr_affinity;
use crate::hypervisor::Kick;
use crate::snapshot::{self, StateReader, StateWriter};

/// Interrupt IDs at and above this are special (1020–1023) and never delivered.
const SPECIAL_INTID: u32 = 1020;
/// What `ICC_IAR1_EL1` returns when there's nothing to acknowledge.
pub const SPURIOUS_INTID: u32 = 1023;
/// Interrupt IDs below this are private to each vCPU: SGIs (0–15) and PPIs (16–31).
const PRIVATE_COUNT: u32 = 32;
/// The model implements 5 priority bits, like most real GICs.
const PRIORITY_MASK: u8 = 0xf8;
/// The smallest binary point a non-secure group 1 interrupt can have with 5 priority bits.
const MIN_BPR1: u8 = 3;
/// The running priority when nothing is active: lower than any real priority.
const IDLE_PRIORITY: u16 = 0x100;

/// `GICD_CTLR` bits the model keeps.
mod ctlr {
    pub const ENABLE_GRP0: u32 = 1 << 0;
    pub const ENABLE_GRP1: u32 = 1 << 1;
    pub const ARE: u32 = 1 << 4;
    pub const DS: u32 = 1 << 6;
}

/// The state of one interrupt.
#[derive(Clone, Copy, Debug, Default)]
struct Irq {
    enabled: bool,
    /// Pending from an edge, an SGI or a write to `ISPENDR`.
    latched: bool,
    /// The input line, for level-triggered interrupts.
    level: bool,
    active: bool,
    group1: bool,
    edge: bool,
    priority: u8,
    /// `GICD_IROUTER`, for SPIs.
    route: u64,
    /// The vCPU `route` resolves to.
    target: usize,
}

impl Irq {
    fn pending(&self) -> bool {
        self.latched || (!self.edge && self.level)
    }

    /// Whether it could be signalled, before priority masking.
    fn deliverable(&self) -> bool {
        self.enabled && self.group1 && self.pending() && !self.active
    }
}

/// One vCPU's interrupts and CPU interface.
struct Cpu {
    private: [Irq; PRIVATE_COUNT as usize],
    /// `ICC_PMR_EL1`: only priorities below this are signalled.
    pmr: u8,
    /// `ICC_BPR1_EL1`.
    bpr1: u8,
    /// `ICC_IGRPEN1_EL1`.
    grp1_enabled: bool,
    /// `ICC_CTLR_EL1.EOImode`: whether `EOIR` only drops priority, leaving `DIR` to
    /// deactivate.
    split_eoi: bool,
    /// Acknowledged, not yet ended interrupts: (group priority, interrupt ID), innermost last.
    active: Vec<(u8, u32)>,
    /// `GICR_WAKER.ProcessorSleep`.
    asleep: bool,
    /// The IRQ line as last computed.
    line: bool,
    /// Wakes the vCPU when its line rises.
    kicker: Option<Arc<dyn Kick>>,
}

impl Cpu {
    fn new() -> Cpu {
        let mut private = [Irq::default(); PRIVATE_COUNT as usize];
        for sgi in &mut private[..16] {
            sgi.edge = true; // SGIs are always edge-triggered.
        }
        Cpu {
            private,
            pmr: 0,
            bpr1: MIN_BPR1,
            grp1_enabled: false,
            split_eoi: false,
            active: Vec::new(),
            asleep: true,
            line: false,
            kicker: None,
        }
    }

    /// The group priority of `priority` under this vCPU's binary point: preemption
    /// compares only these bits.
    fn group_priority(&self, priority: u8) -> u8 {
        priority & (0xff << self.bpr1)
    }

    fn running_priority(&self) -> u16 {
        self.active.iter().map(|&(p, _)| p as u16).min().unwrap_or(IDLE_PRIORITY)
    }
}

/// All of the GIC's state.
struct State {
    ctlr: u32,
    spis: Vec<Irq>,
    cpus: Vec<Cpu>,
}

impl State {
    fn irq(&self, cpu: usize, intid: u32) -> Option<&Irq> {
        if intid < PRIVATE_COUNT {
            self.cpus.get(cpu)?.private.get(intid as usize)
        } else {
            self.spis.get((intid - PRIVATE_COUNT) as usize)
        }
    }

    fn irq_mut(&mut self, cpu: usize, intid: u32) -> Option<&mut Irq> {
        if intid < PRIVATE_COUNT {
            self.cpus.get_mut(cpu)?.private.get_mut(intid as usize)
        } else {
            self.spis.get_mut((intid - PRIVATE_COUNT) as usize)
        }
    }

    /// The highest-priority interrupt that could be signalled to `cpu`, ignoring its
    /// priority mask and running priority: (interrupt ID, priority).
    fn highest_pending(&self, cpu: usize) -> Option<(u32, u8)> {
        let private = self.cpus[cpu].private.iter().enumerate().map(|(i, irq)| (i as u32, irq));
        let spis = self.spis.iter().enumerate().map(|(i, irq)| (i as u32 + PRIVATE_COUNT, irq));
        private
            .chain(spis.filter(|(_, irq)| irq.target == cpu))
            .filter(|(_, irq)| irq.deliverable())
            .min_by_key(|&(intid, irq)| (irq.priority, intid))
            .map(|(intid, irq)| (intid, irq.priority))
    }

    /// The interrupt `cpu` would take now, after masking, if any.
    fn signalled(&self, cpu: usize) -> Option<(u32, u8)> {
        let c = &self.cpus[cpu];
        if self.ctlr & ctlr::ENABLE_GRP1 == 0 || !c.grp1_enabled {
            return None;
        }
        self.highest_pending(cpu)
            .filter(|&(_, prio)| prio < c.pmr && (c.group_priority(prio) as u16) < c.running_priority())
    }

    /// Work out every vCPU's IRQ line, and kick the ones whose line just went up.
    fn update(&mut self) {
        for cpu in 0..self.cpus.len() {
            let line = self.signalled(cpu).is_some();
            let c = &mut self.cpus[cpu];
            if line
                && !c.line
                && let Some(kicker) = &c.kicker
            {
                kicker.kick();
            }
            c.line = line;
        }
    }

    /// The vCPU an `IROUTER` value routes to: the vCPU with that affinity, or vCPU 0 for
    /// "any vCPU" routing or an affinity no vCPU has.
    fn resolve_route(&self, route: u64) -> usize {
        const ANY: u64 = 1 << 31;
        if route & ANY != 0 {
            return 0;
        }
        let affinity = ((route >> 8) & 0xff_0000_0000) | (route & 0xff_ffff);
        (0..self.cpus.len()).find(|&i| mpidr_affinity(i) == affinity).unwrap_or(0)
    }
}

/// The GIC. Shared by every vCPU thread and every device; it has its own lock.
pub struct Gic {
    state: Mutex<State>,
}

impl Gic {
    /// A GIC for `cpus` vCPUs with `spis` shared peripheral interrupts (a multiple of 32).
    pub fn new(cpus: usize, spis: u32) -> Arc<Gic> {
        assert!(spis.is_multiple_of(32) && spis > 0 && spis + PRIVATE_COUNT <= SPECIAL_INTID);
        let state =
            State { ctlr: 0, spis: vec![Irq::default(); spis as usize], cpus: (0..cpus).map(|_| Cpu::new()).collect() };
        Arc::new(Gic { state: Mutex::new(state) })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves the GIC unusable either way.
        self.state.lock().expect("GIC lock poisoned")
    }

    /// Number of vCPUs.
    pub fn cpus(&self) -> usize {
        self.lock().cpus.len()
    }

    /// Give the GIC a way to make vCPU `cpu` exit when its IRQ line goes up.
    pub fn set_kicker(&self, cpu: usize, kicker: Arc<dyn Kick>) {
        self.lock().cpus[cpu].kicker = Some(kicker);
    }

    /// Whether vCPU `cpu`'s IRQ line is asserted.
    pub fn irq_line(&self, cpu: usize) -> bool {
        self.lock().cpus[cpu].line
    }

    /// Drive the input of private interrupt `intid` (a PPI, 16–31) of vCPU `cpu`.
    pub fn set_private_level(&self, cpu: usize, intid: u32, level: bool) {
        let mut s = self.lock();
        if let Some(irq) = s.cpus.get_mut(cpu).and_then(|c| c.private.get_mut(intid as usize)) {
            set_level(irq, level);
            s.update();
        }
    }
}

impl Irq {
    fn save(&self, w: &mut StateWriter) {
        for b in [self.enabled, self.latched, self.level, self.active, self.group1, self.edge] {
            w.bool(b);
        }
        w.u8(self.priority);
        w.u64(self.route);
        w.u64(self.target as u64);
    }

    fn restore(&mut self, r: &mut StateReader, cpus: usize) -> Result<()> {
        for b in
            [&mut self.enabled, &mut self.latched, &mut self.level, &mut self.active, &mut self.group1, &mut self.edge]
        {
            *b = r.bool()?;
        }
        self.priority = r.u8()?;
        self.route = r.u64()?;
        self.target = r.u64()? as usize;
        if self.target >= cpus {
            return Err(snapshot::bad("an interrupt is routed to a vCPU this VM doesn't have"));
        }
        Ok(())
    }
}

impl Gic {
    /// Save the distributor, every redistributor and every CPU interface.
    pub(crate) fn save(&self, w: &mut StateWriter) {
        let s = self.lock();
        w.str("gicv3");
        w.u32(s.ctlr);
        w.u64(s.spis.len() as u64);
        s.spis.iter().for_each(|irq| irq.save(w));
        w.u64(s.cpus.len() as u64);
        for cpu in &s.cpus {
            cpu.private.iter().for_each(|irq| irq.save(w));
            w.u8(cpu.pmr);
            w.u8(cpu.bpr1);
            w.bool(cpu.grp1_enabled);
            w.bool(cpu.split_eoi);
            w.bool(cpu.asleep);
            w.u64(cpu.active.len() as u64);
            for &(priority, intid) in &cpu.active {
                w.u8(priority);
                w.u32(intid);
            }
        }
    }

    /// Put back what [`Gic::save`] wrote, for a GIC of the same shape.
    pub(crate) fn restore(&self, r: &mut StateReader) -> Result<()> {
        let mut s = self.lock();
        r.expect_tag("gicv3")?;
        s.ctlr = r.u32()?;
        let cpus = s.cpus.len();
        if r.u64()? as usize != s.spis.len() {
            return Err(snapshot::bad("the saved GIC has a different number of interrupts"));
        }
        for irq in &mut s.spis {
            irq.restore(r, cpus)?;
        }
        if r.u64()? as usize != cpus {
            return Err(snapshot::bad("the saved VM has a different number of vCPUs"));
        }
        for cpu in &mut s.cpus {
            for irq in &mut cpu.private {
                irq.restore(r, cpus)?;
            }
            cpu.pmr = r.u8()?;
            cpu.bpr1 = r.u8()?;
            cpu.grp1_enabled = r.bool()?;
            cpu.split_eoi = r.bool()?;
            cpu.asleep = r.bool()?;
            let n = r.count(5)?;
            cpu.active = (0..n).map(|_| Ok((r.u8()?, r.u32()?))).collect::<Result<_>>()?;
        }
        s.update();
        Ok(())
    }
}

/// Drive an interrupt's input line.
fn set_level(irq: &mut Irq, level: bool) {
    if irq.edge && level && !irq.level {
        irq.latched = true;
    }
    irq.level = level;
}

impl IrqSink for Gic {
    /// Drive the input of shared peripheral interrupt `intid` (32 and up).
    fn set_irq_level(&self, intid: u32, level: bool) {
        if intid < PRIVATE_COUNT {
            return;
        }
        let mut s = self.lock();
        if let Some(irq) = s.irq_mut(0, intid) {
            set_level(irq, level);
            s.update();
        }
    }
}

#[cfg(test)]
mod tests;
