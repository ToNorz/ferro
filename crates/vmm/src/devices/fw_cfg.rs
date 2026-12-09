//! QEMU's firmware configuration interface (`fw_cfg`), MMIO flavour, with only what EDK2
//! needs from the host: the signature, the feature word, and a file directory. Ferro
//! serves `bootorder`, the devices to boot from in order (EDK2's `ArmVirtQemu` reads it on
//! every boot and puts its boot options in that order, so an installer ISO attached to an
//! existing VM boots first), and `etc/ramfb`, which the firmware writes to say where its
//! framebuffer is (see [`super::ramfb`]).
//!
//! Registers (QEMU's `docs/specs/fw_cfg.rst`): data at offset 0, read as a byte stream of
//! the selected item; the selector at offset 8, a big-endian 16-bit write that also rewinds
//! the stream; and the DMA address at 16, a big-endian 64-bit write (or two 32-bit ones,
//! high half first) of the guest address of a `FWCfgDmaAccess`, which starts the transfer.

use std::sync::Arc;

use super::bus::MmioDevice;
use crate::Result;
use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};

/// Size of the register block.
pub const SIZE: u64 = 0x18;

/// Item selectors.
mod key {
    pub const SIGNATURE: u16 = 0x0000;
    pub const ID: u16 = 0x0001;
    pub const FILE_DIR: u16 = 0x0019;
    pub const FIRST_FILE: u16 = 0x0020;
}

/// The ID item's feature bits: the traditional (register) interface and DMA.
const FEATURES: u32 = 0b11;
/// "QEMU CFG" in big-endian, which the DMA register reads as.
const DMA_SIGNATURE: u64 = 0x5145_4d55_2043_4647;
/// The longest file name, NUL included.
const NAME_LEN: usize = 56;

/// `FWCfgDmaAccess.control` bits.
mod dma {
    pub const ERROR: u32 = 0x01;
    pub const READ: u32 = 0x02;
    pub const SKIP: u32 = 0x04;
    pub const SELECT: u32 = 0x08;
    pub const WRITE: u32 = 0x10;
}

/// Called with a file's new contents when the guest writes it.
pub type OnWrite = Box<dyn FnMut(&[u8]) + Send>;

/// A file the device serves.
pub struct File {
    name: String,
    data: Vec<u8>,
    on_write: Option<OnWrite>,
}

impl File {
    /// A read-only file.
    pub fn read_only(name: &str, data: Vec<u8>) -> File {
        File { name: name.into(), data, on_write: None }
    }

    /// A file of `len` bytes the guest may write; `on_write` gets each new version.
    pub fn writable(name: &str, len: usize, on_write: OnWrite) -> File {
        File { name: name.into(), data: vec![0; len], on_write: Some(on_write) }
    }
}

/// A firmware configuration device serving a fixed set of files.
pub struct FwCfg {
    files: Vec<File>,
    mem: Arc<GuestMemory>,
    selected: u16,
    /// The selected item's bytes.
    item: Vec<u8>,
    offset: usize,
    /// The high half of the DMA address, written first.
    dma_high: u32,
}

impl FwCfg {
    /// A device serving `files`, doing DMA to and from `mem`.
    pub fn new(files: Vec<File>, mem: Arc<GuestMemory>) -> FwCfg {
        FwCfg { files, mem, selected: 0, item: Vec::new(), offset: 0, dma_high: 0 }
    }

    /// The bytes of item `key`; unknown items are empty.
    fn item(&self, key: u16) -> Vec<u8> {
        match key {
            key::SIGNATURE => b"QEMU".to_vec(),
            key::ID => FEATURES.to_le_bytes().to_vec(),
            key::FILE_DIR => {
                let mut dir = (self.files.len() as u32).to_be_bytes().to_vec();
                for (i, file) in self.files.iter().enumerate() {
                    dir.extend_from_slice(&(file.data.len() as u32).to_be_bytes());
                    dir.extend_from_slice(&(key::FIRST_FILE + i as u16).to_be_bytes());
                    dir.extend_from_slice(&[0, 0]);
                    let mut field = [0u8; NAME_LEN];
                    let n = file.name.len().min(NAME_LEN - 1);
                    field[..n].copy_from_slice(&file.name.as_bytes()[..n]);
                    dir.extend_from_slice(&field);
                }
                dir
            }
            k if k >= key::FIRST_FILE => {
                self.files.get((k - key::FIRST_FILE) as usize).map(|f| f.data.clone()).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    fn select(&mut self, key: u16) {
        log::debug!("fw_cfg: select {key:#06x}");
        self.selected = key;
        self.item = self.item(key);
        self.offset = 0;
    }

    /// Write `data` at the stream position of the selected item, if it's a writable file.
    fn write_item(&mut self, data: &[u8]) -> bool {
        let Some(file) = self.selected.checked_sub(key::FIRST_FILE).and_then(|i| self.files.get_mut(i as usize)) else {
            return false;
        };
        let Some(on_write) = &mut file.on_write else { return false };
        let end = self.offset + data.len();
        if end > file.data.len() {
            return false;
        }
        file.data[self.offset..end].copy_from_slice(data);
        self.offset = end;
        on_write(&file.data);
        self.item = file.data.clone();
        true
    }

    /// Carry out the `FWCfgDmaAccess` at guest address `addr`.
    fn dma(&mut self, addr: u64) {
        let mut access = [0u8; 16];
        if self.mem.read(addr, &mut access).is_err() {
            log::debug!("fw_cfg: DMA access structure at {addr:#x} is outside RAM");
            return;
        }
        let control = u32::from_be_bytes(access[0..4].try_into().unwrap());
        let len = u32::from_be_bytes(access[4..8].try_into().unwrap()) as usize;
        let target = u64::from_be_bytes(access[8..16].try_into().unwrap());
        if control & dma::SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        let ok = if control & dma::READ != 0 {
            // The item's next bytes, and zeros past its end.
            let mut buf = vec![0u8; len];
            let start = self.offset.min(self.item.len());
            let avail = (self.item.len() - start).min(len);
            buf[..avail].copy_from_slice(&self.item[start..start + avail]);
            self.offset += len;
            self.mem.write(target, &buf).is_ok()
        } else if control & dma::WRITE != 0 {
            let mut buf = vec![0u8; len];
            self.mem.read(target, &mut buf).is_ok() && self.write_item(&buf)
        } else {
            if control & dma::SKIP != 0 {
                self.offset += len;
            }
            true
        };
        let result: u32 = if ok { 0 } else { dma::ERROR };
        let _ = self.mem.write(addr, &result.to_be_bytes());
    }
}

impl MmioDevice for FwCfg {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        match offset {
            0 => {
                // The next bytes of the stream, in order; zeros past its end.
                for byte in data.iter_mut() {
                    *byte = self.item.get(self.offset).copied().unwrap_or(0);
                    self.offset += 1;
                }
            }
            16..=23 => {
                let sig = DMA_SIGNATURE.to_be_bytes();
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte = sig.get(offset as usize - 16 + i).copied().unwrap_or(0);
                }
            }
            _ => data.fill(0),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        match (offset, data.len()) {
            (8, 2) => self.select(u16::from_be_bytes([data[0], data[1]])),
            (16, 8) => self.dma(u64::from_be_bytes(data.try_into().unwrap())),
            (16, 4) => self.dma_high = u32::from_be_bytes(data.try_into().unwrap()),
            (20, 4) => {
                let low = u32::from_be_bytes(data.try_into().unwrap());
                self.dma((self.dma_high as u64) << 32 | low as u64);
            }
            _ => log::debug!("fw_cfg: ignoring a {}-byte write at {offset:#x}", data.len()),
        }
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("fw_cfg");
        w.u16(self.selected);
        w.u64(self.offset as u64);
        w.u32(self.dma_high);
        // What the guest wrote to writable files (where its framebuffer is, say).
        for file in self.files.iter().filter(|f| f.on_write.is_some()) {
            w.str(&file.name);
            w.bytes(&file.data);
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("fw_cfg")?;
        let (selected, offset, dma_high) = (r.u16()?, r.u64()? as usize, r.u32()?);
        for file in self.files.iter_mut().filter(|f| f.on_write.is_some()) {
            if r.str()? != file.name {
                return Err(crate::snapshot::bad("the saved fw_cfg files differ from this VM's"));
            }
            let data = r.bytes()?;
            if data.len() != file.data.len() {
                return Err(crate::snapshot::bad("a saved fw_cfg file has the wrong size"));
            }
            file.data.copy_from_slice(data);
            if let Some(on_write) = &mut file.on_write {
                on_write(&file.data);
            }
        }
        self.select(selected);
        self.offset = offset;
        self.dma_high = dma_high;
        Ok(())
    }
}

/// A disk in the `bootorder` file.
pub enum BootPath {
    /// A virtio-blk disk at this virtio-mmio base address.
    VirtioMmio(u64),
    /// An NVMe controller in this PCI slot of bus 0, namespace 1.
    Nvme(usize),
    /// A USB storage device on this (1-based) port of the XHCI controller in this PCI slot.
    UsbStorage {
        /// The controller's PCI slot.
        slot: usize,
        /// The device's port, counted from 1.
        port: usize,
    },
}

/// The `bootorder` file: one OpenFirmware path per line, as QEMU writes them and EDK2's
/// `QemuBootOrderLib` reads them (`/virtio-mmio@<base>/disk@0,0`, and for NVMe the
/// `/pci@i0cf8/pci8086,5845@<slot>/namespace@1,0` EDK2 matches by name), ending in a NUL,
/// without which EDK2 ignores it.
pub fn boot_order(paths: &[BootPath]) -> Vec<u8> {
    let mut order = paths
        .iter()
        .map(|p| match p {
            BootPath::VirtioMmio(base) => format!("/virtio-mmio@{base:016x}/disk@0,0\n"),
            BootPath::Nvme(slot) => format!("/pci@i0cf8/pci8086,5845@{slot:x}/namespace@1,0\n"),
            BootPath::UsbStorage { slot, port } => {
                format!("/pci@i0cf8/usb@{slot:x}/storage@{port:x}/channel@0/disk@0,0\n")
            }
        })
        .collect::<String>()
        .into_bytes();
    order.push(0);
    order
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::layout::RAM_BASE;

    fn device(files: Vec<File>) -> (FwCfg, Arc<GuestMemory>) {
        let mem = Arc::new(GuestMemory::new(RAM_BASE, 1 << 20).unwrap());
        (FwCfg::new(files, mem.clone()), mem)
    }

    fn select(f: &mut FwCfg, key: u16) {
        f.write(8, &key.to_be_bytes());
    }

    fn read(f: &mut FwCfg, n: usize) -> Vec<u8> {
        let mut out = vec![0; n];
        for chunk in out.chunks_mut(8) {
            f.read(0, chunk);
        }
        out
    }

    /// Run a DMA operation and return its resulting control word.
    fn dma(f: &mut FwCfg, mem: &GuestMemory, control: u32, len: u32, target: u64) -> u32 {
        let access = RAM_BASE + 0x1000;
        let mut s = control.to_be_bytes().to_vec();
        s.extend_from_slice(&len.to_be_bytes());
        s.extend_from_slice(&target.to_be_bytes());
        mem.write(access, &s).unwrap();
        f.write(16, &((access >> 32) as u32).to_be_bytes());
        f.write(20, &(access as u32).to_be_bytes());
        let mut c = [0; 4];
        mem.read(access, &mut c).unwrap();
        u32::from_be_bytes(c)
    }

    #[test]
    fn serves_the_signature_features_and_files() {
        let order = boot_order(&[BootPath::VirtioMmio(0xa00_0200), BootPath::Nvme(1)]);
        assert_eq!(order, b"/virtio-mmio@000000000a000200/disk@0,0\n/pci@i0cf8/pci8086,5845@1/namespace@1,0\n\0");
        let (mut f, _) = device(vec![File::read_only("bootorder", order.clone())]);
        select(&mut f, key::SIGNATURE);
        assert_eq!(read(&mut f, 4), b"QEMU");
        select(&mut f, key::ID);
        assert_eq!(read(&mut f, 4), [3, 0, 0, 0], "traditional and DMA");
        let mut sig = [0; 8];
        f.read(16, &mut sig);
        assert_eq!(&sig, b"QEMU CFG");

        select(&mut f, key::FILE_DIR);
        let dir = read(&mut f, 4 + 64);
        assert_eq!(&dir[..4], &1u32.to_be_bytes());
        assert_eq!(u32::from_be_bytes(dir[4..8].try_into().unwrap()) as usize, order.len());
        let sel = u16::from_be_bytes([dir[8], dir[9]]);
        assert_eq!(&dir[12..21], b"bootorder");

        select(&mut f, sel);
        assert_eq!(read(&mut f, order.len()), order);
        assert_eq!(read(&mut f, 2), [0, 0], "zeros past the end");
        select(&mut f, 0x0008);
        assert_eq!(read(&mut f, 4), [0; 4], "no kernel to load");
    }

    #[test]
    fn dma_reads_skips_and_writes() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let w = written.clone();
        let (mut f, mem) = device(vec![
            File::read_only("data", b"0123456789".to_vec()),
            File::writable("etc/ramfb", 4, Box::new(move |d| *w.lock().unwrap() = d.to_vec())),
        ]);
        let buf = RAM_BASE + 0x2000;
        // Select the first file, skip 2 bytes, read 4 (and 8 more, past the end).
        assert_eq!(dma(&mut f, &mem, (key::FIRST_FILE as u32) << 16 | dma::SELECT | dma::SKIP, 2, 0), 0);
        assert_eq!(dma(&mut f, &mem, dma::READ, 4, buf), 0);
        let mut got = [0; 4];
        mem.read(buf, &mut got).unwrap();
        assert_eq!(&got, b"2345");
        assert_eq!(dma(&mut f, &mem, dma::READ, 8, buf), 0);
        let mut got = [0; 8];
        mem.read(buf, &mut got).unwrap();
        assert_eq!(&got, b"6789\0\0\0\0");

        // Writes go only to writable files.
        mem.write(buf, b"abcd").unwrap();
        assert_eq!(dma(&mut f, &mem, (key::FIRST_FILE as u32) << 16 | dma::SELECT | dma::WRITE, 4, buf), dma::ERROR);
        assert_eq!(dma(&mut f, &mem, (key::FIRST_FILE as u32 + 1) << 16 | dma::SELECT | dma::WRITE, 4, buf), 0);
        assert_eq!(*written.lock().unwrap(), b"abcd");
        assert_eq!(dma(&mut f, &mem, dma::READ, 4, 0x10), dma::ERROR, "a target outside RAM");
    }
}
