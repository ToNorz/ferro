//! The virtio-mmio transport, version 2: the register block a driver uses to discover a
//! device, negotiate features, configure queues and announce work.

use std::sync::Arc;

use super::{VirtioDevice, feature};
use crate::Result;
use crate::devices::bus::MmioDevice;
use crate::devices::irq::IrqLine;
use crate::devices::{read_le, write_le};
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};

/// Register offsets.
mod reg {
    pub const MAGIC_VALUE: u64 = 0x000;
    pub const VERSION: u64 = 0x004;
    pub const DEVICE_ID: u64 = 0x008;
    pub const VENDOR_ID: u64 = 0x00c;
    pub const DEVICE_FEATURES: u64 = 0x010;
    pub const DEVICE_FEATURES_SEL: u64 = 0x014;
    pub const DRIVER_FEATURES: u64 = 0x020;
    pub const DRIVER_FEATURES_SEL: u64 = 0x024;
    pub const QUEUE_SEL: u64 = 0x030;
    pub const QUEUE_NUM_MAX: u64 = 0x034;
    pub const QUEUE_NUM: u64 = 0x038;
    pub const QUEUE_READY: u64 = 0x044;
    pub const QUEUE_NOTIFY: u64 = 0x050;
    pub const INTERRUPT_STATUS: u64 = 0x060;
    pub const INTERRUPT_ACK: u64 = 0x064;
    pub const STATUS: u64 = 0x070;
    pub const QUEUE_DESC_LOW: u64 = 0x080;
    pub const QUEUE_DESC_HIGH: u64 = 0x084;
    pub const QUEUE_DRIVER_LOW: u64 = 0x090;
    pub const QUEUE_DRIVER_HIGH: u64 = 0x094;
    pub const QUEUE_DEVICE_LOW: u64 = 0x0a0;
    pub const QUEUE_DEVICE_HIGH: u64 = 0x0a4;
    pub const SHM_LEN_LOW: u64 = 0x0b0;
    pub const SHM_LEN_HIGH: u64 = 0x0b4;
    pub const SHM_BASE_LOW: u64 = 0x0b8;
    pub const SHM_BASE_HIGH: u64 = 0x0bc;
    pub const CONFIG_GENERATION: u64 = 0x0fc;
    pub const CONFIG: u64 = 0x100;
}

/// "virt", little-endian.
const MAGIC: u32 = 0x7472_6976;
/// The modern (non-legacy) transport.
const VERSION: u32 = 2;
/// "FERO", little-endian. Drivers don't look at it.
const VENDOR: u32 = 0x4f52_4546;

/// Device status bits, which the driver sets as it goes.
pub mod status {
    /// The driver has noticed the device.
    pub const ACKNOWLEDGE: u32 = 1;
    /// The driver knows how to drive it.
    pub const DRIVER: u32 = 2;
    /// The driver is ready: queues may be used.
    pub const DRIVER_OK: u32 = 4;
    /// Feature negotiation is complete.
    pub const FEATURES_OK: u32 = 8;
    /// The device hit an error it can't recover from without a reset.
    pub const DEVICE_NEEDS_RESET: u32 = 0x40;
    /// The driver gave up on the device.
    pub const FAILED: u32 = 0x80;
}

/// Interrupt status bits.
mod interrupt {
    /// Buffers were returned on a used ring.
    pub const USED_BUFFER: u32 = 1;
    /// The configuration changed (or the device needs a reset).
    pub const CONFIG_CHANGE: u32 = 2;
}

/// A virtio device behind an MMIO register block.
pub struct MmioTransport {
    device: Box<dyn VirtioDevice>,
    mem: Arc<GuestMemory>,
    irq: IrqLine,
    queues: Vec<super::Queue>,
    queue_sel: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    status: u32,
    interrupt_status: u32,
    config_generation: u32,
}

impl MmioTransport {
    /// Put `device` behind a register block, using `mem` for its queues and `irq` to
    /// interrupt the driver.
    pub fn new(device: Box<dyn VirtioDevice>, mem: Arc<GuestMemory>, irq: IrqLine) -> MmioTransport {
        let queues = device.queue_max_sizes().iter().map(|&max| super::Queue::new(max)).collect();
        MmioTransport {
            device,
            mem,
            irq,
            queues,
            queue_sel: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            status: 0,
            interrupt_status: 0,
            config_generation: 0,
        }
    }

    /// Every feature bit the device offers, its own and the transport's.
    fn device_features(&self) -> u64 {
        self.device.features() | feature::VERSION_1 | feature::RING_INDIRECT_DESC
    }

    fn selected_queue(&mut self) -> Option<&mut super::Queue> {
        self.queues.get_mut(self.queue_sel as usize)
    }

    /// Change a queue's configuration, which the driver may only do before enabling it.
    fn configure_queue(&mut self, f: impl FnOnce(&mut super::Queue)) {
        match self.selected_queue() {
            Some(queue) if !queue.ready => f(queue),
            _ => log::debug!("virtio-mmio: ignoring setup of a missing or enabled queue"),
        }
    }

    fn set_interrupt(&mut self, bits: u32) {
        self.interrupt_status |= bits;
        self.irq.set(self.interrupt_status != 0);
    }

    fn reset(&mut self) {
        self.device.reset();
        self.queues.iter_mut().for_each(super::Queue::reset);
        self.queue_sel = 0;
        self.device_features_sel = 0;
        self.driver_features_sel = 0;
        self.driver_features = 0;
        self.status = 0;
        self.interrupt_status = 0;
        self.irq.set(false);
    }

    fn write_status(&mut self, value: u32) {
        if value == 0 {
            self.reset();
            return;
        }
        let mut value = value;
        // FEATURES_OK sticks only if the driver accepted a subset of what's offered,
        // including virtio 1.0. If it didn't, the driver sees it clear and gives up.
        if value & status::FEATURES_OK != 0 && self.status & status::FEATURES_OK == 0 {
            let offered = self.device_features();
            let acceptable = self.driver_features & !offered == 0 && self.driver_features & feature::VERSION_1 != 0;
            if !acceptable {
                log::warn!("virtio-mmio: driver asked for features {:#x} of {offered:#x}", self.driver_features);
                value &= !status::FEATURES_OK;
            }
        }
        self.status = value | (self.status & status::DEVICE_NEEDS_RESET);
    }

    /// The host changed the device's config: let the device update it, then interrupt the
    /// driver so it reads it again.
    pub fn config_changed(&mut self) {
        self.device.config_changed();
        self.config_generation = self.config_generation.wrapping_add(1);
        if self.status & status::DRIVER_OK != 0 {
            self.set_interrupt(interrupt::CONFIG_CHANGE);
        }
    }

    /// Process queue `index` as if the driver had notified it. Devices with work that
    /// doesn't come from the driver, such as received network frames, use this.
    pub fn process_queue(&mut self, index: u32) {
        self.notify(index);
    }

    fn notify(&mut self, index: u32) {
        if self.status & status::DRIVER_OK == 0 || self.status & status::DEVICE_NEEDS_RESET != 0 {
            return;
        }
        let Some(queue) = self.queues.get_mut(index as usize) else {
            log::debug!("virtio-mmio: notify for missing queue {index}");
            return;
        };
        if !queue.ready {
            return;
        }
        if !queue.is_valid(&self.mem) {
            log::warn!("virtio-mmio: queue {index} is set up outside guest RAM or with a bad size");
            self.needs_reset();
            return;
        }
        match self.device.process_queue(index as usize, queue, &self.mem) {
            Ok(true) => self.set_interrupt(interrupt::USED_BUFFER),
            Ok(false) => {}
            Err(e) => {
                log::warn!("virtio-mmio: device type {}: {e}", self.device.device_type());
                self.needs_reset();
            }
        }
    }

    /// Stop using the device until the driver resets it, and tell the driver.
    fn needs_reset(&mut self) {
        self.status |= status::DEVICE_NEEDS_RESET;
        self.set_interrupt(interrupt::CONFIG_CHANGE);
    }
}

/// Replace the low or high half of `value`.
fn set_half(value: &mut u64, high: bool, half: u32) {
    *value = if high { (*value & 0xffff_ffff) | ((half as u64) << 32) } else { (*value & !0xffff_ffff) | half as u64 };
}

impl MmioDevice for MmioTransport {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        if offset >= reg::CONFIG {
            self.device.read_config(offset - reg::CONFIG, data);
            return;
        }
        if data.len() != 4 {
            data.fill(0);
            return;
        }
        let value = match offset {
            reg::MAGIC_VALUE => MAGIC,
            reg::VERSION => VERSION,
            reg::DEVICE_ID => self.device.device_type(),
            reg::VENDOR_ID => VENDOR,
            reg::DEVICE_FEATURES => match self.device_features_sel {
                0 => self.device_features() as u32,
                1 => (self.device_features() >> 32) as u32,
                _ => 0,
            },
            reg::QUEUE_NUM_MAX => self.selected_queue().map_or(0, |q| q.max_size as u32),
            reg::QUEUE_READY => self.selected_queue().is_some_and(|q| q.ready) as u32,
            reg::INTERRUPT_STATUS => self.interrupt_status,
            reg::STATUS => self.status,
            reg::CONFIG_GENERATION => self.config_generation,
            // No shared memory regions: the spec has their length and base read as all ones.
            // Zero would describe an empty region at address 0, which drivers try to claim.
            reg::SHM_LEN_LOW | reg::SHM_LEN_HIGH | reg::SHM_BASE_LOW | reg::SHM_BASE_HIGH => u32::MAX,
            _ => 0,
        };
        write_le(data, value as u64);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        if offset >= reg::CONFIG {
            self.device.write_config(offset - reg::CONFIG, data);
            return;
        }
        if data.len() != 4 {
            return;
        }
        let value = read_le(data) as u32;
        match offset {
            reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            reg::DRIVER_FEATURES => match self.driver_features_sel {
                sel @ (0 | 1) if self.status & status::FEATURES_OK == 0 => {
                    set_half(&mut self.driver_features, sel == 1, value);
                }
                _ => {}
            },
            reg::QUEUE_SEL => self.queue_sel = value,
            reg::QUEUE_NUM => self.configure_queue(|q| q.size = value.min(u16::MAX as u32) as u16),
            reg::QUEUE_READY => {
                if let Some(queue) = self.selected_queue() {
                    queue.ready = value == 1;
                }
            }
            reg::QUEUE_NOTIFY => self.notify(value),
            reg::INTERRUPT_ACK => {
                self.interrupt_status &= !value;
                self.irq.set(self.interrupt_status != 0);
            }
            reg::STATUS => self.write_status(value),
            reg::QUEUE_DESC_LOW => self.configure_queue(|q| set_half(&mut q.desc_table, false, value)),
            reg::QUEUE_DESC_HIGH => self.configure_queue(|q| set_half(&mut q.desc_table, true, value)),
            reg::QUEUE_DRIVER_LOW => self.configure_queue(|q| set_half(&mut q.avail_ring, false, value)),
            reg::QUEUE_DRIVER_HIGH => self.configure_queue(|q| set_half(&mut q.avail_ring, true, value)),
            reg::QUEUE_DEVICE_LOW => self.configure_queue(|q| set_half(&mut q.used_ring, false, value)),
            reg::QUEUE_DEVICE_HIGH => self.configure_queue(|q| set_half(&mut q.used_ring, true, value)),
            _ => log::debug!("virtio-mmio: write of {value:#x} to unknown register {offset:#x}"),
        }
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("virtio-mmio");
        w.u32(self.device.device_type());
        for v in [self.queue_sel, self.device_features_sel, self.driver_features_sel] {
            w.u32(v);
        }
        w.u64(self.driver_features);
        w.u32(self.status);
        w.u32(self.interrupt_status);
        w.u32(self.config_generation);
        w.u64(self.queues.len() as u64);
        self.queues.iter().for_each(|q| q.save(w));
        let mut device = StateWriter::new();
        self.device.save(&mut device);
        w.bytes(&device.into_bytes());
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("virtio-mmio")?;
        let kind = r.u32()?;
        if kind != self.device.device_type() {
            return Err(snapshot::bad(format!(
                "the saved state has virtio device type {kind} where this VM has type {}",
                self.device.device_type()
            )));
        }
        self.queue_sel = r.u32()?;
        self.device_features_sel = r.u32()?;
        self.driver_features_sel = r.u32()?;
        self.driver_features = r.u64()?;
        self.status = r.u32()?;
        self.interrupt_status = r.u32()?;
        self.config_generation = r.u32()?;
        if r.u64()? as usize != self.queues.len() {
            return Err(snapshot::bad("a virtio device has a different number of queues"));
        }
        for q in &mut self.queues {
            q.restore(r)?;
        }
        let mut device = StateReader::new(r.bytes()?);
        self.device.restore(&mut device, &self.mem)?;
        device.finish("virtio device")?;
        self.irq.set(self.interrupt_status != 0);
        Ok(())
    }
}
