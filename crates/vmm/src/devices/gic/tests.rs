//! GIC tests, driving it the way Linux's GICv3 driver does.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::arch::aarch64::sysreg::icc;
use crate::devices::bus::MmioDevice;

#[derive(Default)]
struct CountingKicker(AtomicUsize);

impl Kick for CountingKicker {
    fn kick(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn kicks(k: &CountingKicker) -> usize {
    k.0.load(Ordering::SeqCst)
}

struct Fixture {
    gic: Arc<Gic>,
    dist: GicDistributor,
    redist: GicRedistributors,
    kickers: Vec<Arc<CountingKicker>>,
}

impl Fixture {
    /// A GIC set up the way Linux leaves it after booting: distributor enabled, everything
    /// in group 1, CPU interfaces enabled with a permissive priority mask.
    fn booted(cpus: usize) -> Fixture {
        let gic = Gic::new(cpus, 64);
        let kickers: Vec<_> = (0..cpus).map(|_| Arc::new(CountingKicker::default())).collect();
        for (cpu, k) in kickers.iter().enumerate() {
            gic.set_kicker(cpu, k.clone());
        }
        let mut f = Fixture { dist: GicDistributor(gic.clone()), redist: GicRedistributors(gic.clone()), gic, kickers };
        f.dist_write(0x0000, 0b10); // GICD_CTLR: enable group 1
        for reg in 0..3 {
            f.dist_write(0x080 + 4 * reg, u32::MAX); // GICD_IGROUPR: all group 1
        }
        for cpu in 0..cpus {
            f.redist_write(cpu, 0x14, 0); // GICR_WAKER: wake up
            f.redist_write(cpu, 0x1_0080, u32::MAX); // GICR_IGROUPR0
            assert!(f.gic.sysreg_write(cpu, icc::PMR_EL1, 0xf0));
            assert!(f.gic.sysreg_write(cpu, icc::IGRPEN1_EL1, 1));
        }
        f
    }

    fn dist_write(&mut self, offset: u64, value: u32) {
        self.dist.write(offset, &value.to_le_bytes());
    }

    fn dist_read(&mut self, offset: u64) -> u32 {
        let mut b = [0; 4];
        self.dist.read(offset, &mut b);
        u32::from_le_bytes(b)
    }

    fn redist_offset(cpu: usize, offset: u64) -> u64 {
        cpu as u64 * crate::layout::GIC_REDIST_SIZE + offset
    }

    fn redist_write(&mut self, cpu: usize, offset: u64, value: u32) {
        self.redist.write(Self::redist_offset(cpu, offset), &value.to_le_bytes());
    }

    fn redist_read(&mut self, cpu: usize, offset: u64) -> u32 {
        let mut b = [0; 4];
        self.redist.read(Self::redist_offset(cpu, offset), &mut b);
        u32::from_le_bytes(b)
    }

    /// Enable SPI `intid` with priority `priority`.
    fn enable_spi(&mut self, intid: u32, priority: u8) {
        let mut prio = [0u8; 1];
        prio[0] = priority;
        self.dist.write(0x400 + intid as u64, &prio);
        self.dist_write(0x100 + (intid / 32 * 4) as u64, 1 << (intid % 32));
    }

    fn ack(&self, cpu: usize) -> u32 {
        self.gic.sysreg_read(cpu, icc::IAR1_EL1).unwrap() as u32
    }

    fn eoi(&self, cpu: usize, intid: u32) {
        assert!(self.gic.sysreg_write(cpu, icc::EOIR1_EL1, intid as u64));
    }
}

#[test]
fn identifies_as_gicv3() {
    let mut f = Fixture::booted(2);
    assert_eq!(f.dist_read(0xffe8) & 0xf0, 0x30, "GICD_PIDR2");
    assert_eq!(f.redist_read(1, 0xffe8) & 0xf0, 0x30, "GICR_PIDR2");
    let typer = f.dist_read(0x0004);
    assert_eq!(typer & 0x1f, 2, "96 interrupts = 3 lines of 32");
    assert_eq!(typer >> 19 & 0x1f, 9, "10 ID bits");
    assert_eq!(f.dist_read(0x0000), 0b101_0010, "DS, ARE and group 1 enable");
    assert_eq!(f.redist_read(0, 0x08) & 1 << 4, 0, "redistributor 0 isn't the last");
    assert_eq!(f.redist_read(1, 0x08), 1 << 8 | 1 << 4, "processor 1, last");
    assert_eq!(f.redist_read(1, 0x0c), 1, "affinity of vCPU 1");
    assert_eq!(f.redist_read(0, 0x14), 0, "awake");
    assert_eq!(f.gic.sysreg_read(0, icc::SRE_EL1), Some(7));
    assert_eq!(f.gic.sysreg_read(0, icc::CTLR_EL1).unwrap() >> 8 & 7, 4, "5 priority bits");
}

#[test]
fn level_interrupt_lifecycle() {
    let mut f = Fixture::booted(1);
    f.enable_spi(33, 0xa0);
    assert!(!f.gic.irq_line(0));

    f.gic.set_irq_level(33, true);
    assert!(f.gic.irq_line(0));
    assert_eq!(kicks(&f.kickers[0]), 1);
    assert_eq!(f.dist_read(0x204) & 2, 2, "pending in ISPENDR1");

    assert_eq!(f.ack(0), 33);
    assert!(!f.gic.irq_line(0), "active, so no longer signalled");
    assert_eq!(f.gic.sysreg_read(0, icc::RPR_EL1), Some(0xa0));
    assert_eq!(f.ack(0), SPURIOUS_INTID);

    // Ended while the device still asserts it: pending again.
    f.eoi(0, 33);
    assert!(f.gic.irq_line(0));
    assert_eq!(f.ack(0), 33);
    f.gic.set_irq_level(33, false);
    f.eoi(0, 33);
    assert!(!f.gic.irq_line(0));
    assert_eq!(f.gic.sysreg_read(0, icc::RPR_EL1), Some(0xff), "idle");
}

#[test]
fn masking_by_enable_priority_and_groups() {
    let mut f = Fixture::booted(1);
    f.gic.set_irq_level(40, true);
    assert!(!f.gic.irq_line(0), "not enabled yet");
    f.enable_spi(40, 0xf0);
    assert!(!f.gic.irq_line(0), "priority 0xf0 isn't below the mask 0xf0");
    f.gic.sysreg_write(0, icc::PMR_EL1, 0xf8);
    assert!(f.gic.irq_line(0));
    f.gic.sysreg_write(0, icc::IGRPEN1_EL1, 0);
    assert!(!f.gic.irq_line(0), "group 1 disabled at the CPU interface");
    f.gic.sysreg_write(0, icc::IGRPEN1_EL1, 1);
    f.dist_write(0x180 + 4, 1 << 8); // ICENABLER1: disable 40
    assert!(!f.gic.irq_line(0));
}

#[test]
fn higher_priority_preempts() {
    let mut f = Fixture::booted(1);
    f.enable_spi(34, 0x80);
    f.enable_spi(35, 0x40);
    f.enable_spi(36, 0xc0);
    f.gic.set_irq_level(34, true);
    assert_eq!(f.ack(0), 34);
    f.gic.set_irq_level(36, true);
    assert!(!f.gic.irq_line(0), "lower priority waits");
    f.gic.set_irq_level(35, true);
    assert!(f.gic.irq_line(0), "higher priority preempts");
    assert_eq!(f.ack(0), 35);
    f.gic.set_irq_level(35, false);
    f.eoi(0, 35);
    f.gic.set_irq_level(34, false);
    f.eoi(0, 34);
    assert_eq!(f.ack(0), 36);
}

#[test]
fn spis_follow_their_route() {
    let mut f = Fixture::booted(2);
    f.enable_spi(48, 0xa0);
    f.dist.write(0x6000 + 8 * 48, &1u64.to_le_bytes()); // GICD_IROUTER48 = vCPU 1
    f.gic.set_irq_level(48, true);
    assert!(!f.gic.irq_line(0) && f.gic.irq_line(1));
    assert_eq!(kicks(&f.kickers[1]), 1);
    let mut b = [0; 8];
    f.dist.read(0x6000 + 8 * 48, &mut b);
    assert_eq!(u64::from_le_bytes(b), 1);
}

#[test]
fn sgis_reach_their_targets() {
    let mut f = Fixture::booted(3);
    f.redist_write(1, 0x1_0100, 1 << 2); // GICR_ISENABLER0: SGI 2 on vCPU 1
    f.redist_write(2, 0x1_0100, 1 << 2);
    // vCPU 0 sends SGI 2 to target list {1} in cluster 0.
    assert!(f.gic.sysreg_write(0, icc::SGI1R_EL1, 2 << 24 | 0b10));
    assert!(f.gic.irq_line(1) && !f.gic.irq_line(2));
    assert_eq!(f.ack(1), 2);
    f.eoi(1, 2);
    assert!(!f.gic.irq_line(1), "edge: acknowledging consumed it");
    // Broadcast to everyone but the sender.
    f.gic.sysreg_write(0, icc::SGI1R_EL1, 2 << 24 | 1 << 40);
    assert!(f.gic.irq_line(1) && f.gic.irq_line(2) && !f.gic.irq_line(0));
}

#[test]
fn edge_triggered_ppi() {
    let mut f = Fixture::booted(1);
    f.redist_write(0, 0x1_0c04, 2 << (2 * 7)); // GICR_ICFGR1: PPI 23 edge-triggered
    f.redist_write(0, 0x1_0100, 1 << 23);
    f.gic.set_private_level(0, 23, true);
    f.gic.set_private_level(0, 23, false);
    assert!(f.gic.irq_line(0), "the edge was latched");
    assert_eq!(f.ack(0), 23);
    f.eoi(0, 23);
    assert!(!f.gic.irq_line(0));
}

#[test]
fn split_eoi_needs_deactivate() {
    let mut f = Fixture::booted(1);
    f.gic.sysreg_write(0, icc::CTLR_EL1, 1 << 1);
    f.enable_spi(33, 0xa0);
    f.gic.set_irq_level(33, true);
    assert_eq!(f.ack(0), 33);
    f.eoi(0, 33);
    assert!(!f.gic.irq_line(0), "priority dropped but still active");
    assert!(f.gic.sysreg_write(0, icc::DIR_EL1, 33));
    assert!(f.gic.irq_line(0), "deactivated, and the line is still high");
}

#[test]
fn unknown_registers_are_not_claimed() {
    let f = Fixture::booted(1);
    assert_eq!(f.gic.sysreg_read(0, crate::arch::aarch64::sysreg::MPIDR_EL1), None);
    assert!(!f.gic.sysreg_write(0, crate::arch::aarch64::sysreg::MPIDR_EL1, 0));
    assert_eq!(f.gic.sysreg_read(0, icc::AP1R0_EL1), Some(0));
}
