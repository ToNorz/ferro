//! The GICv3 distributor (`GICD_*`), and the interrupt register arrays it shares with the
//! redistributors' SGI frames.

use std::sync::Arc;

use super::{Gic, Irq, PRIORITY_MASK, PRIVATE_COUNT, State, ctlr};
use crate::devices::bus::MmioDevice;

/// Offsets of the interrupt register arrays, in both `GICD_*` and the `GICR_*` SGI frame.
mod array {
    pub const IGROUPR: u64 = 0x080;
    pub const ISENABLER: u64 = 0x100;
    pub const ICENABLER: u64 = 0x180;
    pub const ISPENDR: u64 = 0x200;
    pub const ICPENDR: u64 = 0x280;
    pub const ISACTIVER: u64 = 0x300;
    pub const ICACTIVER: u64 = 0x380;
    pub const IPRIORITYR: u64 = 0x400;
    pub const IPRIORITYR_END: u64 = 0x800;
    pub const ICFGR: u64 = 0xc00;
    pub const IGRPMODR: u64 = 0xd00;
    pub const END: u64 = 0xd80;
}

/// Distributor-only registers.
mod reg {
    pub const CTLR: u64 = 0x0000;
    pub const TYPER: u64 = 0x0004;
    pub const IIDR: u64 = 0x0008;
    pub const IROUTER: u64 = 0x6000;
    pub const IROUTER_END: u64 = 0x8000;
    pub const ID_REGS: u64 = 0xffd0;
}

/// The distributor's peripheral and component ID registers, `GICD_PIDR4` to `GICD_CIDR3`.
/// `PIDR2` (0x3b) says "GICv3", which Linux checks.
pub(super) const DIST_ID_REGS: [u8; 12] = [0x44, 0, 0, 0, 0x92, 0xb4, 0x3b, 0, 0x0d, 0xf0, 0x05, 0xb1];

/// Read an ID register from a table like [`DIST_ID_REGS`].
pub(super) fn id_reg(table: &[u8; 12], offset: u64) -> u64 {
    table.get(((offset - reg::ID_REGS) / 4) as usize).copied().unwrap_or(0) as u64
}

impl State {
    /// Whether `intid` is one this register array covers: the vCPU's private interrupts in
    /// a redistributor, the SPIs in the distributor (whose private part reads as zero under
    /// affinity routing).
    fn covers(&self, private: bool, intid: u32) -> bool {
        if private { intid < PRIVATE_COUNT } else { intid >= PRIVATE_COUNT && self.irq(0, intid).is_some() }
    }

    /// Read from an interrupt register array at `offset`. `None` if `offset` isn't in one.
    pub(super) fn read_array(&self, cpu: usize, private: bool, offset: u64, size: usize) -> Option<u64> {
        let get = |intid: u32| self.covers(private, intid).then(|| self.irq(cpu, intid)).flatten();
        let bitmap = |base: u64, bit: fn(&Irq) -> bool| {
            let first = ((offset - base) / 4 * 32) as u32;
            (0..32).filter(|&i| get(first + i).is_some_and(bit)).fold(0u64, |acc, i| acc | 1 << i)
        };
        Some(match offset {
            array::IPRIORITYR..array::IPRIORITYR_END => {
                let first = (offset - array::IPRIORITYR) as u32;
                (0..size as u32)
                    .fold(0, |acc, i| acc | (get(first + i).map_or(0, |irq| irq.priority) as u64) << (8 * i))
            }
            _ if size != 4 => return Some(0),
            array::IGROUPR..array::ISENABLER => bitmap(array::IGROUPR, |irq| irq.group1),
            array::ISENABLER..array::ICENABLER => bitmap(array::ISENABLER, |irq| irq.enabled),
            array::ICENABLER..array::ISPENDR => bitmap(array::ICENABLER, |irq| irq.enabled),
            array::ISPENDR..array::ICPENDR => bitmap(array::ISPENDR, Irq::pending),
            array::ICPENDR..array::ISACTIVER => bitmap(array::ICPENDR, Irq::pending),
            array::ISACTIVER..array::ICACTIVER => bitmap(array::ISACTIVER, |irq| irq.active),
            array::ICACTIVER..array::IPRIORITYR => bitmap(array::ICACTIVER, |irq| irq.active),
            array::ICFGR..array::IGRPMODR => {
                let first = ((offset - array::ICFGR) / 4 * 16) as u32;
                (0..16).filter(|&i| get(first + i).is_some_and(|irq| irq.edge)).fold(0, |acc, i| acc | 2 << (2 * i))
            }
            array::IGRPMODR..array::END => 0,
            _ => return None,
        })
    }

    /// Write to an interrupt register array at `offset`. Returns whether `offset` is in one.
    pub(super) fn write_array(&mut self, cpu: usize, private: bool, offset: u64, size: usize, value: u64) -> bool {
        let mut each = |base: u64, per_reg: u64, f: &mut dyn FnMut(&mut Irq, u32)| {
            let first = ((offset - base) / 4 * per_reg) as u32;
            for i in 0..per_reg as u32 {
                if self.covers(private, first + i)
                    && let Some(irq) = self.irq_mut(cpu, first + i)
                {
                    f(irq, i);
                }
            }
        };
        let bit = |i: u32| value >> i & 1 == 1;
        match offset {
            array::IPRIORITYR..array::IPRIORITYR_END => {
                let first = (offset - array::IPRIORITYR) as u32;
                for i in 0..size as u32 {
                    if self.covers(private, first + i)
                        && let Some(irq) = self.irq_mut(cpu, first + i)
                    {
                        irq.priority = (value >> (8 * i)) as u8 & PRIORITY_MASK;
                    }
                }
            }
            _ if size != 4 => {}
            array::IGROUPR..array::ISENABLER => each(array::IGROUPR, 32, &mut |irq, i| irq.group1 = bit(i)),
            array::ISENABLER..array::ICENABLER => each(array::ISENABLER, 32, &mut |irq, i| irq.enabled |= bit(i)),
            array::ICENABLER..array::ISPENDR => each(array::ICENABLER, 32, &mut |irq, i| irq.enabled &= !bit(i)),
            array::ISPENDR..array::ICPENDR => each(array::ISPENDR, 32, &mut |irq, i| irq.latched |= bit(i)),
            array::ICPENDR..array::ISACTIVER => each(array::ICPENDR, 32, &mut |irq, i| irq.latched &= !bit(i)),
            array::ISACTIVER..array::ICACTIVER => each(array::ISACTIVER, 32, &mut |irq, i| irq.active |= bit(i)),
            array::ICACTIVER..array::IPRIORITYR => each(array::ICACTIVER, 32, &mut |irq, i| irq.active &= !bit(i)),
            array::ICFGR..array::IGRPMODR => each(array::ICFGR, 16, &mut |irq, i| {
                // SGIs are always edge-triggered.
                if (offset - array::ICFGR) / 4 * 16 + i as u64 >= 16 {
                    irq.edge = value >> (2 * i + 1) & 1 == 1;
                }
            }),
            array::IGRPMODR..array::END => {}
            _ => return false,
        }
        true
    }

    fn dist_read(&self, offset: u64, size: usize) -> u64 {
        match offset {
            reg::CTLR => (self.ctlr | ctlr::ARE | ctlr::DS) as u64,
            reg::TYPER => {
                let lines = (self.spis.len() as u64 + PRIVATE_COUNT as u64) / 32 - 1;
                // ITLinesNumber, 10 interrupt ID bits, and no "1 of N" SPI routing.
                lines | (9 << 19) | (1 << 25)
            }
            reg::IIDR => 0,
            reg::IROUTER..reg::IROUTER_END => {
                let intid = ((offset - reg::IROUTER) / 8) as u32;
                let route = self.covers(false, intid).then(|| self.irq(0, intid)).flatten().map_or(0, |irq| irq.route);
                if offset % 8 == 4 {
                    route >> 32
                } else if size == 8 {
                    route
                } else {
                    route & 0xffff_ffff
                }
            }
            reg::ID_REGS.. => id_reg(&DIST_ID_REGS, offset),
            _ => self.read_array(0, false, offset, size).unwrap_or_else(|| {
                log::debug!("GICD: read of unimplemented register {offset:#x}");
                0
            }),
        }
    }

    fn dist_write(&mut self, offset: u64, size: usize, value: u64) {
        match offset {
            reg::CTLR => self.ctlr = value as u32 & (ctlr::ENABLE_GRP0 | ctlr::ENABLE_GRP1),
            reg::IROUTER..reg::IROUTER_END => {
                let intid = ((offset - reg::IROUTER) / 8) as u32;
                if !self.covers(false, intid) {
                    return;
                }
                let old = self.irq(0, intid).map_or(0, |irq| irq.route);
                let route = match (offset % 8, size) {
                    (0, 8) => value,
                    (0, _) => (old & !0xffff_ffff) | (value & 0xffff_ffff),
                    _ => (old & 0xffff_ffff) | (value << 32),
                };
                let target = self.resolve_route(route);
                if let Some(irq) = self.irq_mut(0, intid) {
                    irq.route = route;
                    irq.target = target;
                }
            }
            _ => {
                if !self.write_array(0, false, offset, size, value) {
                    log::debug!("GICD: write of unimplemented register {offset:#x}");
                }
            }
        }
    }
}

/// The distributor's MMIO frame, for the bus.
pub struct GicDistributor(pub Arc<Gic>);

impl MmioDevice for GicDistributor {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = self.0.lock().dist_read(offset, data.len());
        data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        let mut s = self.0.lock();
        s.dist_write(offset, data.len(), u64::from_le_bytes(bytes));
        s.update();
    }
}
