//! PCIe: a host bridge with ECAM configuration space, as QEMU's `virt` board has (the
//! `pci-host-ecam-generic` that Linux and EDK2 both drive), and the devices behind it.
//!
//! Devices sit on bus 0, one per slot, function 0. Each has a standard type 0 configuration
//! header ([`ConfigSpace`]) holding its IDs, class, command register and BARs. The firmware
//! (or Linux) sizes the BARs by writing all ones and reading back, then gives each an
//! address in the PCIe memory window. One region of the MMIO bus covers that whole window
//! ([`PciMmioWindow`]) and hands each access to the device whose BAR holds it, so BARs can
//! move at any time. Interrupts are INTx, swizzled onto four SPIs by slot.

use std::sync::{Arc, Mutex};

use super::bus::MmioDevice;
use super::irq::IrqLine;
use super::write_le;
use crate::layout;
use crate::snapshot::{self, StateReader, StateWriter};

/// A memory BAR a device asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarSpec {
    /// Size in bytes: a power of two, at least 4 KiB.
    pub size: u64,
    /// Whether it's a 64-bit BAR (taking two BAR slots).
    pub wide: bool,
}

/// A PCI device's function: its configuration and its BARs' registers.
pub trait PciFunction: Send {
    /// Vendor and device ID.
    fn ids(&self) -> (u16, u16);
    /// Class code, subclass and programming interface, as `0xCCSSPP`.
    fn class(&self) -> u32;
    /// The memory BARs it has, by BAR index (a 64-bit BAR uses its index and the next).
    fn bars(&self) -> Vec<(usize, BarSpec)>;
    /// A load from BAR `bar` at `offset`.
    fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]);
    /// A store to BAR `bar` at `offset`.
    fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]);
    /// Told the interrupt line it raises (INTA). Called once, before any access.
    fn attach_irq(&mut self, irq: IrqLine);
    /// Save the function's own state, for suspend.
    fn save(&self, _w: &mut StateWriter) {}
    /// Put back what [`PciFunction::save`] wrote, for a function built the same way.
    fn restore(&mut self, _r: &mut StateReader) -> crate::Result<()> {
        Ok(())
    }
}

/// Configuration header bits.
mod cfg {
    pub const VENDOR_ID: usize = 0x00;
    pub const COMMAND: usize = 0x04;
    pub const CLASS_REVISION: usize = 0x08;
    pub const HEADER_TYPE: usize = 0x0e;
    pub const BAR0: usize = 0x10;
    pub const SUBSYSTEM_VENDOR: usize = 0x2c;
    pub const CAPABILITIES: usize = 0x34;
    pub const INTERRUPT_LINE: usize = 0x3c;
    pub const INTERRUPT_PIN: usize = 0x3d;

    /// Command register: respond to memory accesses.
    pub const MEMORY_ENABLE: u16 = 1 << 1;
    /// Command register: may master the bus (DMA).
    pub const BUS_MASTER: u16 = 1 << 2;
    /// Command register: INTx disabled.
    pub const INTX_DISABLE: u16 = 1 << 10;
}

/// A device's configuration space: the standard 256 bytes, of which the header matters.
pub struct ConfigSpace {
    bytes: [u8; 256],
    /// BAR index → its spec, for the ones the device has.
    bars: [Option<BarSpec>; 6],
    /// Writable-mask: which bits of each byte the guest may change.
    writable: [u8; 256],
}

impl ConfigSpace {
    fn new(function: &dyn PciFunction) -> ConfigSpace {
        let mut c = ConfigSpace { bytes: [0; 256], bars: [None; 6], writable: [0; 256] };
        let (vendor, device) = function.ids();
        c.put16(cfg::VENDOR_ID, vendor);
        c.put16(cfg::VENDOR_ID + 2, device);
        c.put32(cfg::CLASS_REVISION, function.class() << 8 | 1);
        c.bytes[cfg::HEADER_TYPE] = 0;
        c.put16(cfg::SUBSYSTEM_VENDOR, vendor);
        c.put16(cfg::SUBSYSTEM_VENDOR + 2, device);
        c.bytes[cfg::CAPABILITIES] = 0;
        c.bytes[cfg::INTERRUPT_PIN] = 1; // INTA
        // Command: memory space, bus master and INTx disable can be changed.
        let cmd = cfg::MEMORY_ENABLE | cfg::BUS_MASTER | cfg::INTX_DISABLE;
        c.writable[cfg::COMMAND..cfg::COMMAND + 2].copy_from_slice(&cmd.to_le_bytes());
        c.writable[cfg::INTERRUPT_LINE] = 0xff;
        for (index, spec) in function.bars() {
            assert!(spec.size.is_power_of_two() && spec.size >= 4096, "bad BAR size");
            assert!(index < 6 && (!spec.wide || index < 5), "bad BAR index");
            c.bars[index] = Some(spec);
            let low_flags: u32 = if spec.wide { 0b100 } else { 0 };
            c.put32(cfg::BAR0 + 4 * index, low_flags);
            // Address bits above the size are writable; the low ones read as zero (sizing).
            let mask = !(spec.size - 1);
            c.writable[cfg::BAR0 + 4 * index..cfg::BAR0 + 4 * index + 4]
                .copy_from_slice(&((mask as u32) & !0xf).to_le_bytes());
            if spec.wide {
                c.writable[cfg::BAR0 + 4 * index + 4..cfg::BAR0 + 4 * index + 8]
                    .copy_from_slice(&((mask >> 32) as u32).to_le_bytes());
            }
        }
        c
    }

    fn put16(&mut self, at: usize, v: u16) {
        self.bytes[at..at + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn put32(&mut self, at: usize, v: u32) {
        self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn get16(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.bytes[at..at + 2].try_into().unwrap())
    }

    fn get32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap())
    }

    fn command(&self) -> u16 {
        self.get16(cfg::COMMAND)
    }

    /// Where BAR `index` is, if it's been given an address.
    fn bar_address(&self, index: usize) -> Option<u64> {
        let spec = self.bars[index]?;
        let low = (self.get32(cfg::BAR0 + 4 * index) & !0xf) as u64;
        let high = if spec.wide { self.get32(cfg::BAR0 + 4 * index + 4) as u64 } else { 0 };
        let addr = high << 32 | low;
        (addr != 0).then_some(addr)
    }

    fn read(&self, offset: usize, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            *b = self.bytes.get(offset + i).copied().unwrap_or(0);
        }
    }

    fn write(&mut self, offset: usize, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let at = offset + i;
            if at < 256 {
                let mask = self.writable[at];
                self.bytes[at] = (self.bytes[at] & !mask) | (b & mask);
            }
        }
    }
}

struct Slot {
    function: Box<dyn PciFunction>,
    config: ConfigSpace,
}

/// The devices on bus 0.
#[derive(Default)]
pub struct PciBus {
    slots: Vec<Slot>,
}

impl PciBus {
    /// The slot the next device will get.
    pub fn next_slot(&self) -> usize {
        self.slots.len()
    }

    /// Plug `function` into the next free slot, raising `irq` (already swizzled for that
    /// slot). Returns the slot number.
    pub fn add(&mut self, mut function: Box<dyn PciFunction>, irq: IrqLine) -> usize {
        function.attach_irq(irq);
        let config = ConfigSpace::new(function.as_ref());
        self.slots.push(Slot { function, config });
        self.slots.len() - 1
    }

    /// The slot whose BAR holds `addr`, the BAR, and the offset into it.
    fn find_bar(&self, addr: u64) -> Option<(usize, usize, u64)> {
        self.slots.iter().enumerate().find_map(|(s, slot)| {
            if slot.config.command() & cfg::MEMORY_ENABLE == 0 {
                return None;
            }
            (0..6).find_map(|i| {
                let base = slot.config.bar_address(i)?;
                let size = slot.config.bars[i]?.size;
                (base..base + size).contains(&addr).then_some((s, i, addr - base))
            })
        })
    }
}

/// The interrupt for slot `slot`'s INTA, as the device tree and ACPI `_PRT` swizzle it.
pub fn intx_spi(slot: usize) -> u32 {
    layout::spi::PCI_INTX + (slot % 4) as u32
}

/// ECAM configuration space for buses 0 to 15.
pub struct EcamHost(pub Arc<Mutex<PciBus>>);

impl EcamHost {
    /// Bus, device and function, and the register offset, of an ECAM offset.
    fn decode(offset: u64) -> (u64, usize, u64, usize) {
        ((offset >> 20) & 0xff, ((offset >> 15) & 0x1f) as usize, (offset >> 12) & 7, (offset & 0xfff) as usize)
    }
}

impl MmioDevice for EcamHost {
    /// The whole bus: each slot's configuration space (where its BARs were put, whether it
    /// decodes memory and masters the bus) and its function's own state.
    fn save(&self, w: &mut StateWriter) {
        let pci = self.0.lock().expect("PCI lock poisoned");
        w.str("pci");
        w.u64(pci.slots.len() as u64);
        for slot in &pci.slots {
            w.bytes(&slot.config.bytes);
            let mut f = StateWriter::new();
            slot.function.save(&mut f);
            w.bytes(&f.into_bytes());
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> crate::Result<()> {
        let mut pci = self.0.lock().expect("PCI lock poisoned");
        r.expect_tag("pci")?;
        if r.u64()? as usize != pci.slots.len() {
            return Err(snapshot::bad("the saved VM has different PCI devices"));
        }
        for slot in &mut pci.slots {
            let config = r.bytes()?;
            if config.len() != slot.config.bytes.len() || config[..4] != slot.config.bytes[..4] {
                return Err(snapshot::bad("a saved PCI device isn't the one in this slot"));
            }
            slot.config.bytes.copy_from_slice(config);
            let mut f = StateReader::new(r.bytes()?);
            slot.function.restore(&mut f)?;
            f.finish("PCI device")?;
        }
        Ok(())
    }

    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let (bus, dev, func, reg) = Self::decode(offset);
        let pci = self.0.lock().expect("PCI lock poisoned");
        match pci.slots.get(dev) {
            Some(slot) if bus == 0 && func == 0 => slot.config.read(reg, data),
            // No function here: everything, the vendor ID included, reads as all ones.
            _ => write_le(data, u64::MAX),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let (bus, dev, func, reg) = Self::decode(offset);
        let mut pci = self.0.lock().expect("PCI lock poisoned");
        if let Some(slot) = pci.slots.get_mut(dev)
            && bus == 0
            && func == 0
        {
            slot.config.write(reg, data);
        }
    }
}

/// The PCIe memory window: forwards each access to the BAR that holds it.
pub struct PciMmioWindow(pub Arc<Mutex<PciBus>>);

impl MmioDevice for PciMmioWindow {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let addr = layout::PCIE_MMIO_BASE + offset;
        let mut pci = self.0.lock().expect("PCI lock poisoned");
        match pci.find_bar(addr) {
            Some((s, bar, off)) => pci.slots[s].function.bar_read(bar, off, data),
            None => write_le(data, u64::MAX),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let addr = layout::PCIE_MMIO_BASE + offset;
        let mut pci = self.0.lock().expect("PCI lock poisoned");
        if let Some((s, bar, off)) = pci.find_bar(addr) {
            pci.slots[s].function.bar_write(bar, off, data);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::irq::tests::line;
    use crate::devices::read_le;

    struct Dummy {
        last_write: Option<(usize, u64, u64)>,
    }

    impl PciFunction for Dummy {
        fn ids(&self) -> (u16, u16) {
            (0x1234, 0x5678)
        }
        fn class(&self) -> u32 {
            0x01_08_02
        }
        fn bars(&self) -> Vec<(usize, BarSpec)> {
            vec![(0, BarSpec { size: 0x4000, wide: true })]
        }
        fn bar_read(&mut self, bar: usize, offset: u64, data: &mut [u8]) {
            write_le(data, (bar as u64) << 32 | offset);
        }
        fn bar_write(&mut self, bar: usize, offset: u64, data: &[u8]) {
            self.last_write = Some((bar, offset, read_le(data)));
        }
        fn attach_irq(&mut self, _irq: IrqLine) {}
    }

    fn r32(e: &mut EcamHost, off: u64) -> u32 {
        let mut b = [0; 4];
        e.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn enumerates_sizes_and_maps_bars() {
        let bus = Arc::new(Mutex::new(PciBus::default()));
        let (irq, _) = line(spi_for_test());
        assert_eq!(bus.lock().unwrap().add(Box::new(Dummy { last_write: None }), irq), 0);
        let mut ecam = EcamHost(bus.clone());
        let mut window = PciMmioWindow(bus.clone());

        assert_eq!(r32(&mut ecam, 0), 0x5678_1234, "vendor and device");
        assert_eq!(r32(&mut ecam, 0x08) >> 8, 0x01_08_02, "class");
        assert_eq!(r32(&mut ecam, 1 << 15), u32::MAX, "nothing in slot 1");
        assert_eq!(r32(&mut ecam, 1 << 20), u32::MAX, "nothing on bus 1");

        // Size BAR0 (64-bit, 16 KiB): write ones, read back the mask.
        ecam.write(0x10, &u32::MAX.to_le_bytes());
        ecam.write(0x14, &u32::MAX.to_le_bytes());
        assert_eq!(r32(&mut ecam, 0x10), 0xffff_c004, "16 KiB, 64-bit");
        assert_eq!(r32(&mut ecam, 0x14), u32::MAX);
        // Give it an address in the window, then enable memory decoding.
        let base = layout::PCIE_MMIO_BASE + 0x10_0000;
        ecam.write(0x10, &(base as u32).to_le_bytes());
        ecam.write(0x14, &0u32.to_le_bytes());
        let mut b = [0; 8];
        window.read(0x10_0008, &mut b);
        assert_eq!(b, [0xff; 8], "not decoding until enabled");
        ecam.write(0x04, &(cfg::MEMORY_ENABLE | cfg::BUS_MASTER).to_le_bytes());
        window.read(0x10_0008, &mut b);
        assert_eq!(u64::from_le_bytes(b), 8, "BAR 0, offset 8");
        window.write(0x10_1000, &7u32.to_le_bytes());
        // The class register isn't writable.
        ecam.write(0x08, &0u32.to_le_bytes());
        assert_eq!(r32(&mut ecam, 0x08) >> 8, 0x01_08_02);

        // Saved and restored, the BAR stays where it was put, decoding.
        let mut w = StateWriter::new();
        ecam.save(&mut w);
        let bus = Arc::new(Mutex::new(PciBus::default()));
        let (irq, _) = line(spi_for_test());
        bus.lock().unwrap().add(Box::new(Dummy { last_write: None }), irq);
        let mut ecam = EcamHost(bus.clone());
        ecam.restore(&mut StateReader::new(&w.into_bytes())).unwrap();
        let mut window = PciMmioWindow(bus);
        window.read(0x10_0008, &mut b);
        assert_eq!(u64::from_le_bytes(b), 8, "BAR 0, offset 8, after restoring");
        assert_eq!(r32(&mut ecam, 0x10), base as u32 | 0b100);
    }

    fn spi_for_test() -> u32 {
        crate::layout::spi_intid(intx_spi(0))
    }
}
