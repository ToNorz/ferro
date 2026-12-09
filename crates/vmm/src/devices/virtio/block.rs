//! virtio-blk: a disk backed by a raw image file.
//!
//! Each request is a header (type and starting sector), data buffers, and a status byte
//! the device writes last. Reads, writes, flushes and the device ID are supported.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

use super::queue::{ChainReader, ChainWriter, DescriptorChain, Queue};
use super::{VirtioDevice, device_type, read_config_bytes};
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// Sectors are always 512 bytes in virtio-blk, whatever the disk's block size.
pub const SECTOR_SIZE: u64 = 512;
/// Entries in the device's one queue.
const QUEUE_SIZE: u16 = 256;
/// The most data buffers in one request. The header and status take two descriptors.
const SEG_MAX: u32 = QUEUE_SIZE as u32 - 2;
/// Requests are copied through a buffer of at most this size.
const MAX_CHUNK: usize = 128 * 1024;

/// Feature bits.
mod features {
    /// `seg_max` in config is valid.
    pub const SEG_MAX: u64 = 1 << 2;
    /// The disk is read-only.
    pub const RO: u64 = 1 << 5;
    /// The device supports flush requests.
    pub const FLUSH: u64 = 1 << 9;
}

/// Request types.
mod request {
    pub const IN: u32 = 0;
    pub const OUT: u32 = 1;
    pub const FLUSH: u32 = 4;
    pub const GET_ID: u32 = 8;
}

/// Request status values.
mod status {
    pub const OK: u8 = 0;
    pub const IOERR: u8 = 1;
    pub const UNSUPP: u8 = 2;
}

/// The length of a `GET_ID` reply.
const ID_LEN: usize = 20;

/// A virtio block device.
pub struct Block {
    file: File,
    read_only: bool,
    /// Size in sectors. A trailing partial sector is not visible.
    sectors: u64,
    id: [u8; ID_LEN],
    config: [u8; 16],
}

impl Block {
    /// A disk backed by the raw image at `path`. `id` names it to the guest (it appears as
    /// `/sys/block/vdX/serial`) and is cut to 20 bytes.
    pub fn open(path: &Path, read_only: bool, id: &str) -> Result<Block> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|source| Error::File { path: path.to_owned(), source })?;
        let len = file.metadata().map_err(|source| Error::File { path: path.to_owned(), source })?.len();
        Ok(Block::new(file, len / SECTOR_SIZE, read_only, id))
    }

    fn new(file: File, sectors: u64, read_only: bool, id: &str) -> Block {
        let mut id_bytes = [0; ID_LEN];
        let n = id.len().min(ID_LEN);
        id_bytes[..n].copy_from_slice(&id.as_bytes()[..n]);
        // Config space: capacity (u64), size_max (u32, unused), seg_max (u32).
        let mut config = [0; 16];
        config[0..8].copy_from_slice(&sectors.to_le_bytes());
        config[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        Block { file, read_only, sectors, id: id_bytes, config }
    }

    /// Handle one request. Returns the number of bytes written to the guest's buffers.
    fn handle(&mut self, chain: &DescriptorChain, mem: &GuestMemory) -> Result<u32> {
        let mut reader = chain.reader(mem);
        let mut writer = chain.writer(mem);
        let mut header = [0; 16];
        reader.read_exact(&mut header)?;
        let kind = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header[8..16].try_into().unwrap());
        // The status byte is the last writable byte; data goes before it.
        let data_len = writer
            .remaining()
            .checked_sub(1)
            .ok_or_else(|| Error::Guest("virtio-blk: request has no room for its status".into()))?;

        let status = match kind {
            request::IN => self.read(sector, &mut writer, data_len, mem),
            request::OUT if self.read_only => status::IOERR,
            request::OUT => self.write(sector, &mut reader, mem),
            request::FLUSH => match self.file.sync_data() {
                Ok(()) => status::OK,
                Err(e) => {
                    log::warn!("virtio-blk: flush failed: {e}");
                    status::IOERR
                }
            },
            request::GET_ID if data_len >= ID_LEN => {
                writer.write_all(&self.id)?;
                status::OK
            }
            request::GET_ID => status::IOERR,
            other => {
                log::debug!("virtio-blk: unsupported request type {other}");
                status::UNSUPP
            }
        };
        // Whatever happened to the data, the status goes in the last byte.
        let data_written = writer.written();
        writer.skip(data_len - data_written);
        writer.write_all(&[status])?;
        Ok(writer.written() as u32)
    }

    /// Whether `len` bytes from `sector` are inside the disk.
    fn in_range(&self, sector: u64, len: usize) -> bool {
        let end = sector.checked_mul(SECTOR_SIZE).and_then(|start| start.checked_add(len as u64));
        end.is_some_and(|end| end <= self.sectors * SECTOR_SIZE)
    }

    fn read(&mut self, sector: u64, writer: &mut ChainWriter, len: usize, mem: &GuestMemory) -> u8 {
        if !self.in_range(sector, len) {
            return status::IOERR;
        }
        let mut offset = sector * SECTOR_SIZE;
        let mut buf = vec![0; len.min(MAX_CHUNK)];
        let mut left = len;
        while let Some((addr, n)) = writer.next_chunk(left.min(MAX_CHUNK)) {
            let chunk = &mut buf[..n];
            if let Err(e) = self.file.read_exact_at(chunk, offset) {
                log::warn!("virtio-blk: read at {offset:#x} failed: {e}");
                return status::IOERR;
            }
            if mem.write(addr, chunk).is_err() {
                return status::IOERR;
            }
            offset += n as u64;
            left -= n;
        }
        status::OK
    }

    fn write(&mut self, sector: u64, reader: &mut ChainReader, mem: &GuestMemory) -> u8 {
        let len = reader.remaining();
        if !self.in_range(sector, len) {
            return status::IOERR;
        }
        let mut offset = sector * SECTOR_SIZE;
        let mut buf = vec![0; len.min(MAX_CHUNK)];
        while let Some((addr, n)) = reader.next_chunk(MAX_CHUNK) {
            let chunk = &mut buf[..n];
            if mem.read(addr, chunk).is_err() {
                return status::IOERR;
            }
            if let Err(e) = self.file.write_all_at(chunk, offset) {
                log::warn!("virtio-blk: write at {offset:#x} failed: {e}");
                return status::IOERR;
            }
            offset += n as u64;
        }
        status::OK
    }
}

impl VirtioDevice for Block {
    fn device_type(&self) -> u32 {
        device_type::BLOCK
    }

    fn features(&self) -> u64 {
        features::SEG_MAX | features::FLUSH | if self.read_only { features::RO } else { 0 }
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn process_queue(&mut self, _index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let len = self.handle(&chain, mem)?;
            queue.add_used(mem, chain.head, len)?;
            used = true;
        }
        Ok(used)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, SeekFrom, Write};

    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};

    fn disk(sectors: u64, read_only: bool) -> (Block, File) {
        let mut file = tempfile();
        let pattern: Vec<u8> = (0..sectors * SECTOR_SIZE).map(|i| (i % 251) as u8).collect();
        file.write_all(&pattern).unwrap();
        let clone = file.try_clone().unwrap();
        (Block::new(file, sectors, read_only, "ferro-test-disk"), clone)
    }

    fn tempfile() -> File {
        let path = std::env::temp_dir().join(format!(
            "ferro-vmm-blk-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        file
    }

    fn header(kind: u32, sector: u64) -> Vec<u8> {
        let mut h = kind.to_le_bytes().to_vec();
        h.extend([0; 4]);
        h.extend(sector.to_le_bytes());
        h
    }

    #[test]
    fn reads_sectors() {
        let (mut blk, _) = disk(8, false);
        let mut d = Driver::new(&blk);
        let (data, status) = (QUEUE + 0x10000, QUEUE + 0x20000);
        d.mem.write(QUEUE + 0x30000, &header(request::IN, 2)).unwrap();
        d.push(&[(QUEUE + 0x30000, 16, false), (data, 1024, true), (status, 1, true)]);
        assert!(blk.process_queue(0, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, 1025)]);
        assert_eq!(d.mem.read_u16(status).unwrap() as u8, status::OK);
        let mut buf = vec![0; 1024];
        d.mem.read(data, &mut buf).unwrap();
        assert!(buf.iter().enumerate().all(|(i, &b)| b == ((1024 + i) % 251) as u8));
    }

    #[test]
    fn writes_sectors_and_flushes() {
        let (mut blk, mut file) = disk(8, false);
        let mut d = Driver::new(&blk);
        let (hdr, data, status) = (QUEUE + 0x30000, QUEUE + 0x10000, QUEUE + 0x20000);
        d.mem.write(hdr, &header(request::OUT, 7)).unwrap();
        d.mem.write(data, &[0xab; 512]).unwrap();
        d.push(&[(hdr, 16, false), (data, 512, false), (status, 1, true)]);
        d.mem.write(hdr + 64, &header(request::FLUSH, 0)).unwrap();
        d.push(&[(hdr + 64, 16, false), (status + 64, 1, true)]);
        assert!(blk.process_queue(0, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, 1), (3, 1)]);
        assert_eq!(d.mem.read_u16(status).unwrap() as u8, status::OK);
        assert_eq!(d.mem.read_u16(status + 64).unwrap() as u8, status::OK);
        let mut buf = vec![0; 512];
        file.seek(SeekFrom::Start(7 * 512)).unwrap();
        file.read_exact(&mut buf).unwrap();
        assert_eq!(buf, vec![0xab; 512]);
    }

    #[test]
    fn rejects_out_of_range_and_read_only_writes() {
        let (mut blk, _) = disk(4, true);
        assert_eq!(blk.features() & features::RO, features::RO);
        let mut d = Driver::new(&blk);
        let (hdr, data, status) = (QUEUE + 0x30000, QUEUE + 0x10000, QUEUE + 0x20000);
        d.mem.write(hdr, &header(request::IN, 3)).unwrap();
        d.push(&[(hdr, 16, false), (data, 1024, true), (status, 1, true)]); // past the end
        d.mem.write(hdr + 64, &header(request::OUT, 0)).unwrap();
        d.push(&[(hdr + 64, 16, false), (data, 512, false), (status + 64, 1, true)]);
        d.mem.write(hdr + 128, &header(99, 0)).unwrap();
        d.push(&[(hdr + 128, 16, false), (status + 128, 1, true)]);
        blk.process_queue(0, &mut d.queue, &d.mem).unwrap();
        assert_eq!(d.mem.read_u16(status).unwrap() as u8, status::IOERR);
        assert_eq!(d.mem.read_u16(status + 64).unwrap() as u8, status::IOERR);
        assert_eq!(d.mem.read_u16(status + 128).unwrap() as u8, status::UNSUPP);
    }

    #[test]
    fn reports_its_id_and_capacity() {
        let (mut blk, _) = disk(4, false);
        let mut cap = [0; 8];
        blk.read_config(0, &mut cap);
        assert_eq!(u64::from_le_bytes(cap), 4);
        let mut seg = [0; 4];
        blk.read_config(12, &mut seg);
        assert_eq!(u32::from_le_bytes(seg), SEG_MAX);

        let mut d = Driver::new(&blk);
        let (hdr, data, status) = (QUEUE + 0x30000, QUEUE + 0x10000, QUEUE + 0x20000);
        d.mem.write(hdr, &header(request::GET_ID, 0)).unwrap();
        d.push(&[(hdr, 16, false), (data, 20, true), (status, 1, true)]);
        blk.process_queue(0, &mut d.queue, &d.mem).unwrap();
        let mut id = [0; 20];
        d.mem.read(data, &mut id).unwrap();
        assert_eq!(&id[..15], b"ferro-test-disk");
        assert_eq!(d.used(), vec![(0, 21)]);
    }

    #[test]
    fn a_request_without_a_status_byte_is_a_protocol_error() {
        let (mut blk, _) = disk(4, false);
        let mut d = Driver::new(&blk);
        d.mem.write(QUEUE + 0x30000, &header(request::FLUSH, 0)).unwrap();
        d.push(&[(QUEUE + 0x30000, 16, false)]);
        assert!(blk.process_queue(0, &mut d.queue, &d.mem).is_err());
    }
}
