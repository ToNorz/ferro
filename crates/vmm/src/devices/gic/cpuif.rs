//! The GICv3 CPU interface: the `ICC_*` system registers, which Hypervisor.framework traps
//! and the vCPU loop passes here.
//!
//! Only group 1 is implemented; Linux puts every interrupt in group 1. Group 0 registers
//! read as zero (or "spurious") and ignore writes.

use super::{Gic, MIN_BPR1, PRIORITY_MASK, SPECIAL_INTID, SPURIOUS_INTID, State};
use crate::arch::aarch64::sysreg::{SysReg, icc, mpidr_affinity};

/// `ICC_CTLR_EL1` fields.
/// Common binary point (CBPR) isn't supported and reads as zero.
mod ctlr {
    pub const EOIMODE: u64 = 1 << 1;
    /// Priority bits implemented, minus one.
    pub const PRIBITS: u64 = 4 << 8;
}

/// `ICC_SRE_EL1`: the system register interface is always on (SRE, DFB, DIB).
const SRE: u64 = 0b111;

/// `ICC_AP0Rn_EL1` and `ICC_AP1Rn_EL1`: the active priorities, which the model keeps in its
/// own form. They read as zero and ignore writes, which is what Linux expects at boot.
fn is_active_priority_reg(reg: SysReg) -> bool {
    (icc::AP0R0_EL1.encoding()..=icc::AP0R3_EL1.encoding()).contains(&reg.encoding())
        || (icc::AP1R0_EL1.encoding()..=icc::AP1R3_EL1.encoding()).contains(&reg.encoding())
}

impl State {
    /// Acknowledge the interrupt `cpu` would take: it becomes active, and its priority
    /// becomes the running priority.
    fn acknowledge(&mut self, cpu: usize) -> u32 {
        let Some((intid, priority)) = self.signalled(cpu) else { return SPURIOUS_INTID };
        let group = self.cpus[cpu].group_priority(priority);
        let irq = self.irq_mut(cpu, intid).expect("signalled interrupt exists");
        irq.active = true;
        irq.latched = false;
        self.cpus[cpu].active.push((group, intid));
        intid
    }

    /// Drop the running priority of `intid` and, unless EOI is split, deactivate it.
    fn end_of_interrupt(&mut self, cpu: usize, intid: u32) {
        if intid >= SPECIAL_INTID {
            return;
        }
        let c = &mut self.cpus[cpu];
        match c.active.iter().rposition(|&(_, id)| id == intid) {
            Some(i) => {
                c.active.remove(i);
            }
            None => {
                c.active.pop();
            }
        }
        if !c.split_eoi {
            self.deactivate(cpu, intid);
        }
    }

    fn deactivate(&mut self, cpu: usize, intid: u32) {
        if let Some(irq) = self.irq_mut(cpu, intid) {
            irq.active = false;
        }
    }

    /// `ICC_SGI1R_EL1`: send software-generated interrupt to a set of vCPUs.
    fn send_sgi(&mut self, sender: usize, value: u64) {
        let intid = (value >> 24 & 0xf) as usize;
        let all_but_self = value >> 40 & 1 == 1;
        let targets = value & 0xffff;
        let range_base = (value >> 44 & 0xf) * 16;
        let upper = (value >> 16 & 0xff) << 8 | (value >> 32 & 0xff) << 16 | (value >> 48 & 0xff) << 32;
        for cpu in 0..self.cpus.len() {
            let affinity = mpidr_affinity(cpu);
            let aff0 = affinity & 0xff;
            let chosen = if all_but_self {
                cpu != sender
            } else {
                affinity & !0xff == upper
                    && (range_base..range_base + 16).contains(&aff0)
                    && targets >> (aff0 - range_base) & 1 == 1
            };
            if chosen {
                self.cpus[cpu].private[intid].latched = true;
            }
        }
    }

    fn cpuif_read(&mut self, cpu: usize, reg: SysReg) -> Option<u64> {
        let c = &self.cpus[cpu];
        Some(match reg {
            icc::IAR1_EL1 => self.acknowledge(cpu) as u64,
            icc::HPPIR1_EL1 => self.highest_pending(cpu).map_or(SPURIOUS_INTID, |(intid, _)| intid) as u64,
            icc::PMR_EL1 => c.pmr as u64,
            icc::BPR1_EL1 => c.bpr1 as u64,
            icc::RPR_EL1 => c.running_priority().min(0xff) as u64,
            icc::CTLR_EL1 => ctlr::PRIBITS | if c.split_eoi { ctlr::EOIMODE } else { 0 },
            icc::SRE_EL1 => SRE,
            icc::IGRPEN1_EL1 => c.grp1_enabled as u64,
            icc::IAR0_EL1 | icc::HPPIR0_EL1 => SPURIOUS_INTID as u64,
            icc::BPR0_EL1 => (MIN_BPR1 - 1) as u64,
            icc::IGRPEN0_EL1 => 0,
            r if is_active_priority_reg(r) => 0,
            _ => return None,
        })
    }

    fn cpuif_write(&mut self, cpu: usize, reg: SysReg, value: u64) -> bool {
        let c = &mut self.cpus[cpu];
        match reg {
            icc::EOIR1_EL1 => self.end_of_interrupt(cpu, value as u32 & 0xff_ffff),
            icc::DIR_EL1 => self.deactivate(cpu, value as u32 & 0xff_ffff),
            icc::SGI1R_EL1 | icc::ASGI1R_EL1 => self.send_sgi(cpu, value),
            icc::PMR_EL1 => c.pmr = value as u8 & PRIORITY_MASK,
            icc::BPR1_EL1 => c.bpr1 = (value as u8 & 7).max(MIN_BPR1),
            icc::CTLR_EL1 => c.split_eoi = value & ctlr::EOIMODE != 0,
            icc::IGRPEN1_EL1 => c.grp1_enabled = value & 1 != 0,
            icc::SRE_EL1 | icc::IGRPEN0_EL1 | icc::EOIR0_EL1 | icc::BPR0_EL1 | icc::SGI0R_EL1 => {}
            r if is_active_priority_reg(r) => {}
            _ => return false,
        }
        true
    }
}

impl Gic {
    /// Handle a read of system register `reg` by vCPU `cpu`. `None` if it isn't a GIC
    /// CPU interface register.
    pub fn sysreg_read(&self, cpu: usize, reg: SysReg) -> Option<u64> {
        let mut s = self.lock();
        let value = s.cpuif_read(cpu, reg);
        if value.is_some() {
            s.update();
        }
        value
    }

    /// Handle a write of `value` to system register `reg` by vCPU `cpu`. Returns whether it
    /// was a GIC CPU interface register.
    pub fn sysreg_write(&self, cpu: usize, reg: SysReg, value: u64) -> bool {
        let mut s = self.lock();
        let handled = s.cpuif_write(cpu, reg, value);
        if handled {
            s.update();
        }
        handled
    }
}
