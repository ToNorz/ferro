//! The GICv3 redistributors (`GICR_*`), one per vCPU, laid out back to back. Each has an RD
//! frame (identity, power) and an SGI frame (that vCPU's SGIs and PPIs).

use std::sync::Arc;

use super::dist::id_reg;
use super::{Gic, State};
use crate::arch::aarch64::sysreg::mpidr_affinity;
use crate::devices::bus::MmioDevice;
use crate::layout::GIC_REDIST_SIZE;

/// The SGI frame follows the RD frame.
const SGI_FRAME: u64 = 0x1_0000;

mod reg {
    pub const CTLR: u64 = 0x0000;
    pub const IIDR: u64 = 0x0004;
    pub const TYPER: u64 = 0x0008;
    pub const WAKER: u64 = 0x0014;
    pub const ID_REGS: u64 = 0xffd0;
}

/// `GICR_WAKER` bits.
mod waker {
    pub const PROCESSOR_SLEEP: u64 = 1 << 1;
    pub const CHILDREN_ASLEEP: u64 = 1 << 2;
}

/// The redistributor's peripheral and component ID registers (`PIDR2` says "GICv3").
const REDIST_ID_REGS: [u8; 12] = [0x44, 0, 0, 0, 0x93, 0xb4, 0x3b, 0, 0x0d, 0xf0, 0x05, 0xb1];

impl State {
    fn redist_read(&self, cpu: usize, offset: u64, size: usize) -> u64 {
        if offset >= SGI_FRAME {
            return self.read_array(cpu, true, offset - SGI_FRAME, size).unwrap_or(0);
        }
        match offset {
            reg::TYPER | 0x000c => {
                let last = if cpu + 1 == self.cpus.len() { 1 << 4 } else { 0 };
                let typer = (mpidr_affinity(cpu) & 0xff_ffff | (mpidr_affinity(cpu) >> 8 & 0xff00_0000)) << 32
                    | (cpu as u64) << 8
                    | last;
                match (offset, size) {
                    (reg::TYPER, 8) => typer,
                    (reg::TYPER, _) => typer & 0xffff_ffff,
                    _ => typer >> 32,
                }
            }
            reg::WAKER => {
                if self.cpus[cpu].asleep {
                    waker::PROCESSOR_SLEEP | waker::CHILDREN_ASLEEP
                } else {
                    0
                }
            }
            reg::CTLR | reg::IIDR => 0,
            reg::ID_REGS.. => id_reg(&REDIST_ID_REGS, offset),
            _ => 0,
        }
    }

    fn redist_write(&mut self, cpu: usize, offset: u64, size: usize, value: u64) {
        if offset >= SGI_FRAME {
            self.write_array(cpu, true, offset - SGI_FRAME, size, value);
        } else if offset == reg::WAKER {
            self.cpus[cpu].asleep = value & waker::PROCESSOR_SLEEP != 0;
        }
    }
}

/// Every vCPU's redistributor, as one MMIO region for the bus.
pub struct GicRedistributors(pub Arc<Gic>);

impl GicRedistributors {
    /// Split an offset into the region into a vCPU and an offset in its redistributor.
    fn locate(&self, offset: u64) -> (usize, u64) {
        ((offset / GIC_REDIST_SIZE) as usize, offset % GIC_REDIST_SIZE)
    }
}

impl MmioDevice for GicRedistributors {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let (cpu, offset) = self.locate(offset);
        let s = self.0.lock();
        let value = if cpu < s.cpus.len() { s.redist_read(cpu, offset, data.len()) } else { 0 };
        data.copy_from_slice(&value.to_le_bytes()[..data.len()]);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let (cpu, offset) = self.locate(offset);
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        let mut s = self.0.lock();
        if cpu < s.cpus.len() {
            s.redist_write(cpu, offset, data.len(), u64::from_le_bytes(bytes));
            s.update();
        }
    }
}
