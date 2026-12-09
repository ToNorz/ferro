//! Split virtqueues: the descriptor table, the available ring the driver fills and the
//! used ring the device returns buffers on.
//!
//! Everything here comes from the guest and is checked before use: ring indexes, chain
//! lengths (so a looping chain can't hang the VMM), indirect tables, and every buffer's
//! address and length against guest RAM.

use std::sync::atomic::{Ordering, fence};

use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};
use crate::{Error, Result};

/// Descriptor flags.
pub mod flags {
    /// The chain continues at `next`.
    pub const NEXT: u16 = 1;
    /// The device writes this buffer (otherwise it reads it).
    pub const WRITE: u16 = 2;
    /// The buffer is a table of further descriptors.
    pub const INDIRECT: u16 = 4;
}

/// The size of one descriptor in a table.
const DESCRIPTOR_SIZE: u64 = 16;

/// One virtqueue's configuration and the device's position in it.
#[derive(Clone, Debug)]
pub struct Queue {
    /// The most entries the device supports.
    pub max_size: u16,
    /// The number of entries the driver chose.
    pub size: u16,
    /// Whether the driver has finished setting it up.
    pub ready: bool,
    /// Guest address of the descriptor table.
    pub desc_table: u64,
    /// Guest address of the available ring ("driver area").
    pub avail_ring: u64,
    /// Guest address of the used ring ("device area").
    pub used_ring: u64,
    next_avail: u16,
    next_used: u16,
}

fn protocol_error(what: String) -> Error {
    Error::Guest(format!("virtqueue: {what}"))
}

impl Queue {
    /// An unconfigured queue of at most `max_size` entries.
    pub fn new(max_size: u16) -> Queue {
        Queue {
            max_size,
            size: max_size,
            ready: false,
            desc_table: 0,
            avail_ring: 0,
            used_ring: 0,
            next_avail: 0,
            next_used: 0,
        }
    }

    /// Save the driver's configuration and the device's position in the rings.
    pub(crate) fn save(&self, w: &mut StateWriter) {
        w.u16(self.size);
        w.bool(self.ready);
        w.u64(self.desc_table);
        w.u64(self.avail_ring);
        w.u64(self.used_ring);
        w.u16(self.next_avail);
        w.u16(self.next_used);
    }

    /// Put back what [`Queue::save`] wrote.
    pub(crate) fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        self.size = r.u16()?;
        self.ready = r.bool()?;
        self.desc_table = r.u64()?;
        self.avail_ring = r.u64()?;
        self.used_ring = r.u64()?;
        self.next_avail = r.u16()?;
        self.next_used = r.u16()?;
        Ok(())
    }

    /// Back to the state after a device reset.
    pub fn reset(&mut self) {
        *self = Queue::new(self.max_size);
    }

    /// Whether the driver's configuration is usable: a power-of-two size no larger than the
    /// maximum, and all three areas aligned and inside guest RAM.
    pub fn is_valid(&self, mem: &GuestMemory) -> bool {
        let size = self.size as u64;
        let area = |addr: u64, len: u64, align: u64| addr.is_multiple_of(align) && mem.contains(addr, len);
        self.size.is_power_of_two()
            && self.size <= self.max_size
            && area(self.desc_table, DESCRIPTOR_SIZE * size, 16)
            && area(self.avail_ring, 6 + 2 * size, 2)
            && area(self.used_ring, 6 + 8 * size, 4)
    }

    /// Take the next chain the driver made available, if there is one.
    pub fn pop(&mut self, mem: &GuestMemory) -> Result<Option<DescriptorChain>> {
        let avail_idx = mem.read_u16(self.avail_ring + 2)?;
        // Read ring entries only after seeing the index that covers them.
        fence(Ordering::Acquire);
        let pending = avail_idx.wrapping_sub(self.next_avail);
        if pending == 0 {
            return Ok(None);
        }
        if pending > self.size {
            return Err(protocol_error(format!("{pending} buffers available in a queue of {}", self.size)));
        }
        let slot = (self.next_avail % self.size) as u64;
        let head = mem.read_u16(self.avail_ring + 4 + 2 * slot)?;
        self.next_avail = self.next_avail.wrapping_add(1);
        DescriptorChain::parse(mem, self.desc_table, self.size, head).map(Some)
    }

    /// Return chain `head` to the driver, saying the device wrote `len` bytes into it.
    pub fn add_used(&mut self, mem: &GuestMemory, head: u16, len: u32) -> Result<()> {
        let slot = (self.next_used % self.size) as u64;
        let entry = self.used_ring + 4 + 8 * slot;
        mem.write_u32(entry, head as u32)?;
        mem.write_u32(entry + 4, len)?;
        self.next_used = self.next_used.wrapping_add(1);
        // The driver must see the entry before the index that publishes it.
        fence(Ordering::Release);
        mem.write_u16(self.used_ring + 2, self.next_used)
    }
}

/// One buffer of a chain, already checked to lie inside guest RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    /// Guest address.
    pub addr: u64,
    /// Length in bytes.
    pub len: u32,
    /// Whether the device writes it.
    pub writable: bool,
}

/// A request: the buffers of one descriptor chain, in order.
#[derive(Clone, Debug)]
pub struct DescriptorChain {
    /// The index of its first descriptor, which identifies it in the used ring.
    pub head: u16,
    /// Its buffers, with indirect tables expanded.
    pub descriptors: Vec<Descriptor>,
}

impl DescriptorChain {
    /// Walk the chain starting at `head` in the table at `table` of `size` entries.
    fn parse(mem: &GuestMemory, table: u64, size: u16, head: u16) -> Result<DescriptorChain> {
        let mut descriptors = Vec::new();
        let (mut table, mut table_len) = (table, size as u64);
        let mut index = head as u64;
        let mut indirect = false;
        // A chain visits each entry of a table at most once; more means it loops.
        let mut budget = table_len;
        loop {
            if index >= table_len {
                return Err(protocol_error(format!("descriptor {index} is outside a table of {table_len}")));
            }
            let base = table + DESCRIPTOR_SIZE * index;
            let addr = mem.read_u64(base)?;
            let len = mem.read_u32(base + 8)?;
            let desc_flags = mem.read_u16(base + 12)?;
            let next = mem.read_u16(base + 14)?;

            if desc_flags & flags::INDIRECT != 0 {
                if indirect {
                    return Err(protocol_error("an indirect table points at another".into()));
                }
                if desc_flags & flags::NEXT != 0 {
                    return Err(protocol_error("a descriptor is both indirect and chained".into()));
                }
                if len == 0 || !(len as u64).is_multiple_of(DESCRIPTOR_SIZE) || !mem.contains(addr, len as u64) {
                    return Err(protocol_error(format!("bad indirect table at {addr:#x}, {len} bytes")));
                }
                (table, table_len) = (addr, len as u64 / DESCRIPTOR_SIZE);
                (index, budget, indirect) = (0, table_len, true);
                continue;
            }
            if budget == 0 {
                return Err(protocol_error(format!("the chain starting at {head} loops")));
            }
            budget -= 1;
            if !mem.contains(addr, len as u64) {
                return Err(protocol_error(format!("buffer at {addr:#x}, {len} bytes, is outside guest RAM")));
            }
            descriptors.push(Descriptor { addr, len, writable: desc_flags & flags::WRITE != 0 });
            if desc_flags & flags::NEXT == 0 {
                return Ok(DescriptorChain { head, descriptors });
            }
            index = next as u64;
        }
    }

    /// Reads the chain's device-readable buffers in order, as one stream.
    pub fn reader<'a>(&self, mem: &'a GuestMemory) -> ChainReader<'a> {
        ChainReader(Cursor::new(mem, self.descriptors.iter().filter(|d| !d.writable)))
    }

    /// Writes the chain's device-writable buffers in order, as one stream.
    pub fn writer<'a>(&self, mem: &'a GuestMemory) -> ChainWriter<'a> {
        ChainWriter(Cursor::new(mem, self.descriptors.iter().filter(|d| d.writable)))
    }
}

/// A position in a list of buffers.
struct Cursor<'a> {
    mem: &'a GuestMemory,
    buffers: Vec<(u64, usize)>,
    /// The current buffer, and how far into it.
    index: usize,
    offset: usize,
    /// Bytes passed so far.
    done: usize,
    total: usize,
}

impl<'a> Cursor<'a> {
    fn new<'d>(mem: &'a GuestMemory, descriptors: impl Iterator<Item = &'d Descriptor>) -> Cursor<'a> {
        let buffers: Vec<_> = descriptors.map(|d| (d.addr, d.len as usize)).collect();
        let total = buffers.iter().map(|&(_, len)| len).sum();
        Cursor { mem, buffers, index: 0, offset: 0, done: 0, total }
    }

    fn remaining(&self) -> usize {
        self.total - self.done
    }

    /// The next contiguous piece of at most `max` bytes, and move past it.
    fn next_chunk(&mut self, max: usize) -> Option<(u64, usize)> {
        while let Some(&(addr, len)) = self.buffers.get(self.index) {
            if self.offset < len && max > 0 {
                let n = (len - self.offset).min(max);
                let chunk = (addr + self.offset as u64, n);
                self.offset += n;
                self.done += n;
                return Some(chunk);
            }
            if max == 0 {
                return None;
            }
            self.index += 1;
            self.offset = 0;
        }
        None
    }
}

/// Reads a chain's device-readable buffers. See [`DescriptorChain::reader`].
pub struct ChainReader<'a>(Cursor<'a>);

impl ChainReader<'_> {
    /// Bytes left to read.
    pub fn remaining(&self) -> usize {
        self.0.remaining()
    }

    /// Fill `buf`, or fail if the buffers run out first.
    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<()> {
        if buf.len() > self.remaining() {
            return Err(protocol_error(format!("request is shorter than {} bytes", buf.len())));
        }
        let mut filled = 0;
        while let Some((addr, n)) = self.0.next_chunk(buf.len() - filled) {
            self.0.mem.read(addr, &mut buf[filled..filled + n])?;
            filled += n;
        }
        Ok(())
    }

    /// The next contiguous guest buffer of at most `max` bytes, and move past it.
    pub fn next_chunk(&mut self, max: usize) -> Option<(u64, usize)> {
        self.0.next_chunk(max)
    }
}

/// Writes a chain's device-writable buffers. See [`DescriptorChain::writer`].
pub struct ChainWriter<'a>(Cursor<'a>);

impl ChainWriter<'_> {
    /// Bytes left to write.
    pub fn remaining(&self) -> usize {
        self.0.remaining()
    }

    /// Bytes written so far.
    pub fn written(&self) -> usize {
        self.0.done
    }

    /// Write all of `data`, or fail if the buffers run out first.
    pub fn write_all(&mut self, data: &[u8]) -> Result<()> {
        if data.len() > self.remaining() {
            return Err(protocol_error(format!("no room for {} bytes in the reply", data.len())));
        }
        let mut written = 0;
        while let Some((addr, n)) = self.0.next_chunk(data.len() - written) {
            self.0.mem.write(addr, &data[written..written + n])?;
            written += n;
        }
        Ok(())
    }

    /// The next contiguous guest buffer of at most `max` bytes, and move past it.
    pub fn next_chunk(&mut self, max: usize) -> Option<(u64, usize)> {
        self.0.next_chunk(max)
    }

    /// Skip `len` bytes, leaving whatever the buffers held.
    pub fn skip(&mut self, len: usize) {
        let mut left = len.min(self.remaining());
        while let Some((_, n)) = self.0.next_chunk(left) {
            left -= n;
        }
    }
}
