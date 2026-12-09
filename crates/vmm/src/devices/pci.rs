//! A PCIe host bridge with ECAM configuration space, as QEMU's `virt` board has: the
//! `pci-host-ecam-generic` that Linux and EDK2 both drive from the device tree.
//!
//! There are no PCI devices yet, so every configuration read finds none (all ones) and
//! writes are ignored. The bridge is still worth having: EDK2's boot order code needs a PCI
//! root bridge to exist before it applies the host's boot order, and PCI devices (NVMe for
//! Windows) will sit behind it.

use super::bus::MmioDevice;
use super::write_le;

/// ECAM configuration space for a range of buses: an empty bus, as far as anyone asking can
/// tell.
#[derive(Default)]
pub struct EcamHost;

impl MmioDevice for EcamHost {
    fn read(&mut self, _offset: u64, data: &mut [u8]) {
        // No function anywhere: the vendor ID, and everything else, reads as all ones.
        write_le(data, u64::MAX);
    }

    fn write(&mut self, offset: u64, _data: &[u8]) {
        log::trace!("pci: ignoring a config write at {offset:#x}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_function_is_absent() {
        let mut host = EcamHost;
        let mut id = [0; 4];
        host.read(0, &mut id);
        assert_eq!(id, [0xff; 4], "no device at 00:00.0");
        host.write(0x4, &[6, 0]);
        let mut b = [0; 2];
        host.read((3 << 15) | 0x2, &mut b);
        assert_eq!(b, [0xff; 2]);
    }
}
