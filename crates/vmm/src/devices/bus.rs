//! The MMIO bus: routes the guest's loads and stores to device registers.

use std::sync::{Arc, Mutex};

use crate::snapshot::{StateReader, StateWriter};
use crate::{Error, Result};

/// A device with memory-mapped registers.
///
/// Offsets are relative to the device's base address. Accesses are 1, 2, 4 or 8 bytes,
/// little-endian. Devices can't fail an access: like hardware, they ignore writes they don't
/// understand and read those registers as zero.
pub trait MmioDevice: Send {
    /// Handle a load of `data.len()` bytes at `offset`, filling in `data`.
    fn read(&mut self, offset: u64, data: &mut [u8]);
    /// Handle a store of `data` at `offset`.
    fn write(&mut self, offset: u64, data: &[u8]);

    /// Save the device's state, for suspend. Stateless devices save nothing.
    fn save(&self, _w: &mut StateWriter) {}

    /// Put back state [`MmioDevice::save`] wrote. The device was just built for the same
    /// machine, so its configuration matches.
    fn restore(&mut self, _r: &mut StateReader) -> Result<()> {
        Ok(())
    }
}

/// A shared device on the bus.
pub type SharedDevice = Arc<Mutex<dyn MmioDevice>>;

struct Region {
    base: u64,
    size: u64,
    device: SharedDevice,
}

/// Address ranges and the devices behind them.
#[derive(Default)]
pub struct MmioBus {
    /// Sorted by base address, never overlapping.
    regions: Vec<Region>,
}

impl MmioBus {
    /// An empty bus.
    pub fn new() -> MmioBus {
        MmioBus::default()
    }

    /// Every device and its base address, in address order.
    pub(crate) fn devices(&self) -> impl Iterator<Item = (u64, &SharedDevice)> {
        self.regions.iter().map(|r| (r.base, &r.device))
    }

    /// Put `device` at `[base, base + size)`.
    pub fn insert(&mut self, base: u64, size: u64, device: SharedDevice) -> Result<()> {
        let end = base.checked_add(size).filter(|_| size > 0);
        let end = end.ok_or_else(|| Error::Config(format!("bad MMIO region {base:#x}+{size:#x}")))?;
        if let Some(r) = self.regions.iter().find(|r| base < r.base + r.size && r.base < end) {
            return Err(Error::Config(format!("MMIO region {base:#x}+{size:#x} overlaps {:#x}+{:#x}", r.base, r.size)));
        }
        let at = self.regions.partition_point(|r| r.base < base);
        self.regions.insert(at, Region { base, size, device });
        Ok(())
    }

    fn find(&self, addr: u64, len: usize) -> Option<(&Region, u64)> {
        let i = self.regions.partition_point(|r| r.base <= addr).checked_sub(1)?;
        let r = &self.regions[i];
        let offset = addr - r.base;
        (offset + len as u64 <= r.size).then_some((r, offset))
    }

    /// Route a load. Returns `false` if no device is there; `data` is then zeroed.
    pub fn read(&self, addr: u64, data: &mut [u8]) -> bool {
        match self.find(addr, data.len()) {
            Some((r, offset)) => {
                r.device.lock().expect("device lock poisoned").read(offset, data);
                true
            }
            None => {
                data.fill(0);
                false
            }
        }
    }

    /// Route a store. Returns `false` if no device is there.
    pub fn write(&self, addr: u64, data: &[u8]) -> bool {
        match self.find(addr, data.len()) {
            Some((r, offset)) => {
                r.device.lock().expect("device lock poisoned").write(offset, data);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Remembers the last access and reads back the offset.
    #[derive(Default)]
    struct Probe {
        last: Option<(u64, Vec<u8>)>,
    }

    impl MmioDevice for Probe {
        fn read(&mut self, offset: u64, data: &mut [u8]) {
            data.copy_from_slice(&offset.to_le_bytes()[..data.len()]);
        }
        fn write(&mut self, offset: u64, data: &[u8]) {
            self.last = Some((offset, data.to_vec()));
        }
    }

    #[test]
    fn routes_by_address() {
        let mut bus = MmioBus::new();
        let a = Arc::new(Mutex::new(Probe::default()));
        let b = Arc::new(Mutex::new(Probe::default()));
        bus.insert(0x2000, 0x1000, b.clone()).unwrap();
        bus.insert(0x1000, 0x1000, a.clone()).unwrap();

        let mut data = [0; 4];
        assert!(bus.read(0x1010, &mut data));
        assert_eq!(u32::from_le_bytes(data), 0x10);
        assert!(bus.write(0x2ffc, &[1, 2, 3, 4]));
        assert_eq!(b.lock().unwrap().last, Some((0xffc, vec![1, 2, 3, 4])));
        assert!(a.lock().unwrap().last.is_none());
    }

    #[test]
    fn misses_and_straddles() {
        let mut bus = MmioBus::new();
        bus.insert(0x1000, 0x1000, Arc::new(Mutex::new(Probe::default()))).unwrap();
        let mut data = [0xff; 4];
        assert!(!bus.read(0x0ffc, &mut data));
        assert_eq!(data, [0; 4]);
        assert!(!bus.write(0x1ffe, &[0; 4]), "straddles the end of the region");
        assert!(!bus.write(0x3000, &[0]));
    }

    #[test]
    fn rejects_overlaps() {
        let mut bus = MmioBus::new();
        bus.insert(0x1000, 0x1000, Arc::new(Mutex::new(Probe::default()))).unwrap();
        assert!(bus.insert(0x1800, 0x1000, Arc::new(Mutex::new(Probe::default()))).is_err());
        assert!(bus.insert(0x0800, 0x1000, Arc::new(Mutex::new(Probe::default()))).is_err());
        assert!(bus.insert(0x2000, 0, Arc::new(Mutex::new(Probe::default()))).is_err());
        assert!(bus.insert(0x2000, 0x10, Arc::new(Mutex::new(Probe::default()))).is_ok());
    }
}
