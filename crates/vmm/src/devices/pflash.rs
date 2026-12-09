//! CFI parallel NOR flash with the Intel command set, as two 16-bit chips side by side
//! (a 32-bit bank): what QEMU's `virt` board has, and what EDK2's `NorFlashDxe` drives. The
//! firmware runs from the first bank and keeps its variables in the second.
//!
//! In read-array mode, a bank is mapped into the guest as read-only memory, so the firmware
//! can execute from it and read it with any instruction; stores trap here as commands. Once
//! a command leaves read-array mode (to show status, take data, or erase), the bank is
//! unmapped so that reads trap too and return status, and it's mapped again when the guest
//! goes back to read-array mode. Programmed and erased data of a writable bank is written
//! through to its backing file straight away.
//!
//! Commands come as 32-bit writes with the command byte in each 16-bit half (`0x00ff00ff`);
//! the low byte is what counts.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use super::bus::MmioDevice;
use super::{read_le, write_le};
use crate::hypervisor::{Access, MemoryMapper};
use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};
use crate::{Error, Result};

/// The erase block size EDK2's `NorFlashQemuLib` assumes: 256 KiB.
pub const BLOCK_SIZE: u64 = 256 << 10;

/// Commands.
mod cmd {
    pub const READ_ARRAY: u8 = 0xff;
    pub const READ_ID: u8 = 0x90;
    pub const READ_CFI: u8 = 0x98;
    pub const READ_STATUS: u8 = 0x70;
    pub const CLEAR_STATUS: u8 = 0x50;
    pub const PROGRAM: u8 = 0x40;
    pub const PROGRAM_ALT: u8 = 0x10;
    pub const BUFFERED_PROGRAM: u8 = 0xe8;
    pub const BLOCK_ERASE: u8 = 0x20;
    pub const CONFIRM: u8 = 0xd0;
    pub const LOCK_SETUP: u8 = 0x60;
}

/// The status register: ready, no errors. In both chips' halves.
const STATUS_READY: u32 = 0x0080_0080;
/// Intel's manufacturer ID and a 128 Mbit P30 part, in both halves.
const MANUFACTURER_ID: u32 = 0x0089_0089;
const DEVICE_ID: u32 = 0x0018_0018;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    ReadArray,
    ReadStatus,
    ReadId,
    ReadCfi,
    /// The next write is data to program.
    Program,
    /// The next write is the word count of a buffered program at `block`.
    BufferCount,
    /// This many more data writes, then a confirm.
    BufferData(u32),
    BufferConfirm,
    /// A confirm erases the block at this offset.
    EraseConfirm(u64),
    /// A lock, unlock or lock-down confirm.
    LockConfirm,
}

/// One flash bank.
pub struct Pflash {
    /// The bank's contents, at its guest address.
    region: Arc<GuestMemory>,
    /// Where writes are kept; `None` for a read-only bank.
    file: Option<File>,
    executable: bool,
    mapper: Arc<dyn MemoryMapper>,
    mode: Mode,
    mapped: bool,
}

impl Pflash {
    /// A bank at guest address `base`, `size` bytes, holding `contents` (padded with erased
    /// bytes). Writes are refused, so it's ready to run firmware from.
    pub fn read_only(base: u64, size: u64, contents: &[u8], mapper: Arc<dyn MemoryMapper>) -> Result<Pflash> {
        if contents.len() as u64 > size {
            return Err(Error::Config(format!(
                "firmware of {} bytes doesn't fit {size} bytes of flash",
                contents.len()
            )));
        }
        let region = Arc::new(GuestMemory::new(base, size)?);
        region.write(base, contents)?;
        Self::fill_erased(&region, contents.len() as u64)?;
        Pflash::new(region, None, true, mapper)
    }

    /// A writable bank backed by the file at `path`, which keeps its contents across boots.
    /// The file is created, or grown, to `size` bytes of erased flash.
    pub fn backed_by(base: u64, size: u64, path: &Path, mapper: Arc<dyn MemoryMapper>) -> Result<Pflash> {
        let file_err = |source| Error::File { path: path.to_owned(), source };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(file_err)?;
        let len = file.metadata().map_err(file_err)?.len().min(size);
        let region = Arc::new(GuestMemory::new(base, size)?);
        let mut contents = vec![0; len as usize];
        file.read_exact_at(&mut contents, 0).map_err(file_err)?;
        region.write(base, &contents)?;
        Self::fill_erased(&region, len)?;
        if len < size {
            let mut erased = vec![0xff; (size - len) as usize];
            region.read(base + len, &mut erased)?;
            file.write_all_at(&erased, len).map_err(file_err)?;
        }
        Pflash::new(region, Some(file), false, mapper)
    }

    fn new(
        region: Arc<GuestMemory>,
        file: Option<File>,
        executable: bool,
        mapper: Arc<dyn MemoryMapper>,
    ) -> Result<Pflash> {
        let mut flash = Pflash { region, file, executable, mapper, mode: Mode::ReadArray, mapped: false };
        flash.sync_mapping()?;
        Ok(flash)
    }

    fn fill_erased(region: &GuestMemory, from: u64) -> Result<()> {
        let rest = region.size() - from;
        if rest > 0 {
            region.write(region.base() + from, &vec![0xff; rest as usize])?;
        }
        Ok(())
    }

    /// The guest address and size of the bank.
    pub fn range(&self) -> (u64, u64) {
        (self.region.base(), self.region.size())
    }

    /// Map the bank in read-array mode, unmap it otherwise.
    fn sync_mapping(&mut self) -> Result<()> {
        let want = self.mode == Mode::ReadArray;
        if want == self.mapped {
            return Ok(());
        }
        if want {
            let access = if self.executable { Access::READ_EXEC } else { Access::READ };
            self.mapper.map(&self.region, access)?;
        } else {
            self.mapper.unmap(&self.region)?;
        }
        self.mapped = want;
        Ok(())
    }

    /// Store `data` at `offset` (program), if the bank is writable.
    fn store(&mut self, offset: u64, data: &[u8]) {
        let Some(file) = &self.file else { return };
        let addr = self.region.base() + offset;
        if self.region.write(addr, data).is_err() {
            return;
        }
        if let Err(e) = file.write_all_at(data, offset) {
            log::warn!("pflash: saving firmware variables: {e}");
        }
    }

    fn erase(&mut self, block: u64) {
        if self.file.is_some() && block + BLOCK_SIZE <= self.region.size() {
            self.store(block, &vec![0xff; BLOCK_SIZE as usize]);
        }
    }

    fn command(&mut self, offset: u64, command: u8) {
        self.mode = match command {
            cmd::READ_ARRAY => Mode::ReadArray,
            cmd::READ_STATUS => Mode::ReadStatus,
            cmd::CLEAR_STATUS => Mode::ReadArray,
            cmd::READ_ID => Mode::ReadId,
            cmd::READ_CFI => Mode::ReadCfi,
            cmd::PROGRAM | cmd::PROGRAM_ALT => Mode::Program,
            cmd::BUFFERED_PROGRAM => Mode::BufferCount,
            cmd::BLOCK_ERASE => Mode::EraseConfirm(offset & !(BLOCK_SIZE - 1)),
            cmd::LOCK_SETUP => Mode::LockConfirm,
            other => {
                log::debug!("pflash: unknown command {other:#x} at {offset:#x}");
                Mode::ReadArray
            }
        };
    }

    fn handle_write(&mut self, offset: u64, data: &[u8]) {
        let value = read_le(data);
        let command = value as u8;
        self.mode = match self.mode {
            Mode::Program => {
                self.store(offset, data);
                Mode::ReadStatus
            }
            Mode::BufferCount => {
                // Words less one, per chip; a word is the whole bank width.
                Mode::BufferData((value & 0xffff) as u32 + 1)
            }
            Mode::BufferData(left) => {
                self.store(offset, data);
                if left <= 1 { Mode::BufferConfirm } else { Mode::BufferData(left - 1) }
            }
            Mode::BufferConfirm => Mode::ReadStatus,
            Mode::EraseConfirm(block) if command == cmd::CONFIRM => {
                self.erase(block);
                Mode::ReadStatus
            }
            Mode::EraseConfirm(_) => Mode::ReadArray,
            Mode::LockConfirm => Mode::ReadStatus,
            Mode::ReadArray | Mode::ReadStatus | Mode::ReadId | Mode::ReadCfi => {
                self.command(offset, command);
                self.mode
            }
        };
    }

    fn handle_read(&self, offset: u64, data: &mut [u8]) {
        let value = match self.mode {
            Mode::ReadArray => {
                // Only when mapping failed; serve the contents.
                let _ = self.region.read(self.region.base() + offset, data);
                return;
            }
            Mode::ReadId => match offset / 4 {
                0 => MANUFACTURER_ID,
                1 => DEVICE_ID,
                _ => 0, // block lock status: unlocked
            },
            Mode::ReadCfi => 0,
            _ => STATUS_READY,
        };
        write_le(data, value as u64);
    }
}

impl MmioDevice for Pflash {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        self.handle_read(offset, data);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        self.handle_write(offset, data);
        if let Err(e) = self.sync_mapping() {
            log::error!("pflash: {e}");
        }
    }

    fn save(&self, w: &mut StateWriter) {
        w.str(if self.file.is_some() { "pflash-vars" } else { "pflash-code" });
        let (kind, arg) = match self.mode {
            Mode::ReadArray => (0, 0),
            Mode::ReadStatus => (1, 0),
            Mode::ReadId => (2, 0),
            Mode::ReadCfi => (3, 0),
            Mode::Program => (4, 0),
            Mode::BufferCount => (5, 0),
            Mode::BufferData(left) => (6, left as u64),
            Mode::BufferConfirm => (7, 0),
            Mode::EraseConfirm(block) => (8, block),
            Mode::LockConfirm => (9, 0),
        };
        w.u8(kind);
        w.u64(arg);
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag(if self.file.is_some() { "pflash-vars" } else { "pflash-code" })?;
        let (kind, arg) = (r.u8()?, r.u64()?);
        self.mode = match kind {
            0 => Mode::ReadArray,
            1 => Mode::ReadStatus,
            2 => Mode::ReadId,
            3 => Mode::ReadCfi,
            4 => Mode::Program,
            5 => Mode::BufferCount,
            6 => Mode::BufferData(arg as u32),
            7 => Mode::BufferConfirm,
            8 => Mode::EraseConfirm(arg),
            9 => Mode::LockConfirm,
            _ => return Err(crate::snapshot::bad("unknown saved flash mode")),
        };
        // The contents are the variable file's, which was kept up to date as it was written.
        self.sync_mapping()
    }
}

impl Drop for Pflash {
    fn drop(&mut self) {
        if self.mapped {
            let _ = self.mapper.unmap(&self.region);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypervisor::mock::MockMapper;
    use crate::memory::page_size;

    fn dual(cmd: u8) -> [u8; 4] {
        ((cmd as u32) << 16 | cmd as u32).to_le_bytes()
    }

    fn temp_file(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ferro-pflash-{tag}-{}", std::process::id()))
    }

    #[test]
    fn programs_erases_and_keeps_variables() {
        let size = (BLOCK_SIZE * 2).max(page_size());
        let path = temp_file("vars");
        let _ = std::fs::remove_file(&path);
        let mapper = Arc::new(MockMapper::default());
        let mut f = Pflash::backed_by(0x400_0000, size, &path, mapper.clone()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size, "a new file is erased flash");
        assert_eq!(mapper.mapped.lock().unwrap().get(&0x400_0000), Some(&Access::READ), "mapped in read-array mode");

        // Word program: the bank unmaps so status reads trap, then maps again.
        f.write(0x100, &dual(cmd::PROGRAM));
        assert!(mapper.mapped.lock().unwrap().is_empty(), "unmapped while taking data");
        f.write(0x100, &0x1234_5678u32.to_le_bytes());
        let mut status = [0; 4];
        f.read(0x100, &mut status);
        assert_eq!(u32::from_le_bytes(status), STATUS_READY);
        f.write(0, &dual(cmd::READ_ARRAY));
        assert!(mapper.mapped.lock().unwrap().contains_key(&0x400_0000));

        // Buffered program of two words.
        f.write(0x200, &dual(cmd::BUFFERED_PROGRAM));
        f.write(0x200, &0x0001_0001u32.to_le_bytes());
        f.write(0x200, &0xaaaa_aaaau32.to_le_bytes());
        f.write(0x204, &0xbbbb_bbbbu32.to_le_bytes());
        f.write(0x200, &dual(cmd::CONFIRM));
        f.write(0, &dual(cmd::READ_ARRAY));

        let saved = std::fs::read(&path).unwrap();
        assert_eq!(&saved[0x100..0x104], &0x1234_5678u32.to_le_bytes());
        assert_eq!(&saved[0x200..0x208], &[0xaa, 0xaa, 0xaa, 0xaa, 0xbb, 0xbb, 0xbb, 0xbb]);
        drop(f);

        // It's all still there next boot; then erase the block.
        let mut f = Pflash::backed_by(0x400_0000, size, &path, mapper.clone()).unwrap();
        let mut word = [0; 4];
        f.region.read(0x400_0100, &mut word).unwrap();
        assert_eq!(u32::from_le_bytes(word), 0x1234_5678);
        f.write(0x123, &dual(cmd::BLOCK_ERASE));
        f.write(0x123, &dual(cmd::CONFIRM));
        f.write(0, &dual(cmd::READ_ARRAY));
        assert!(std::fs::read(&path).unwrap()[..BLOCK_SIZE as usize].iter().all(|&b| b == 0xff));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn firmware_runs_in_place_and_ignores_writes() {
        let mapper = Arc::new(MockMapper::default());
        let size = page_size() * 4;
        let mut f = Pflash::read_only(0, size, &[1, 2, 3, 4], mapper.clone()).unwrap();
        assert_eq!(mapper.mapped.lock().unwrap().get(&0), Some(&Access::READ_EXEC));
        f.write(0, &dual(cmd::PROGRAM));
        f.write(0, &[9, 9, 9, 9]);
        f.write(0, &dual(cmd::READ_ID));
        let mut id = [0; 4];
        f.read(0, &mut id);
        assert_eq!(u32::from_le_bytes(id), MANUFACTURER_ID);
        f.write(0, &dual(cmd::READ_ARRAY));
        let mut b = [0; 8];
        f.region.read(0, &mut b).unwrap();
        assert_eq!(b, [1, 2, 3, 4, 0xff, 0xff, 0xff, 0xff], "unchanged, padded with erased bytes");
        assert!(Pflash::read_only(0, size, &vec![0; size as usize + 1], mapper).is_err());
    }
}
