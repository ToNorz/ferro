//! An NVMe 1.4 controller with one namespace on a raw disk image: the storage Windows and
//! Linux both drive with their own built-in drivers, and EDK2 boots from.
//!
//! The driver sets up an admin queue pair in guest memory through the BAR's registers,
//! creates I/O queues with admin commands, and announces new submissions by writing a
//! queue's tail doorbell. The controller then runs every new command, synchronously, copies
//! data to and from guest memory through the commands' PRPs (physical region pages), posts
//! completions with the phase tag, and raises INTx while any completion queue that wants
//! interrupts has entries the driver hasn't consumed.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use super::irq::IrqLine;
use super::pci::{BarSpec, PciFunction};
use super::{read_le, write_le};
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};
use crate::{Error, Result};

/// The BAR's size: registers, then doorbells.
const BAR_SIZE: u64 = 0x4000;
/// Memory page size: 4 KiB (`CC.MPS = 0`), the only one offered.
const PAGE: u64 = 4096;
/// Logical block size: 512 bytes.
const BLOCK: u64 = 512;
/// The most entries a queue may have.
const MAX_QUEUE_ENTRIES: u32 = 1024;
/// I/O queue pairs offered.
const MAX_IO_QUEUES: u16 = 16;
/// Largest transfer: 2^MDTS pages (512 KiB).
const MDTS: u8 = 7;

/// Controller registers.
mod reg {
    pub const CAP: u64 = 0x00;
    pub const VS: u64 = 0x08;
    pub const INTMS: u64 = 0x0c;
    pub const INTMC: u64 = 0x10;
    pub const CC: u64 = 0x14;
    pub const CSTS: u64 = 0x1c;
    pub const AQA: u64 = 0x24;
    pub const ASQ: u64 = 0x28;
    pub const ACQ: u64 = 0x30;
    pub const DOORBELLS: u64 = 0x1000;
}

/// Status codes (generic command status, type 0).
mod sc {
    pub const SUCCESS: u16 = 0x00;
    pub const INVALID_OPCODE: u16 = 0x01;
    pub const INVALID_FIELD: u16 = 0x02;
    pub const DATA_TRANSFER_ERROR: u16 = 0x04;
    pub const INVALID_NAMESPACE: u16 = 0x0b;
    pub const LBA_OUT_OF_RANGE: u16 = 0x80;
    /// Command specific (type 1): invalid queue identifier.
    pub const INVALID_QUEUE_ID: u16 = 0x101;
    /// Command specific: invalid queue size.
    pub const INVALID_QUEUE_SIZE: u16 = 0x102;
    /// Media error (type 2): write fault.
    pub const WRITE_FAULT: u16 = 0x280;
    /// Media error: unrecovered read error.
    pub const READ_ERROR: u16 = 0x281;
    /// Command specific: attempted write to read-only range.
    pub const READ_ONLY: u16 = 0x182;
}

#[derive(Clone, Copy, Debug)]
struct Sq {
    base: u64,
    size: u32,
    head: u32,
    cq: u16,
}

#[derive(Clone, Copy, Debug)]
struct Cq {
    base: u64,
    size: u32,
    /// Where the next completion goes.
    tail: u32,
    /// What the driver has consumed up to.
    head: u32,
    phase: bool,
    interrupts: bool,
}

/// One submission queue entry, decoded.
struct Command {
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
}

/// The controller.
pub struct Nvme {
    mem: Arc<GuestMemory>,
    file: File,
    read_only: bool,
    blocks: u64,
    serial: [u8; 20],
    irq: Option<IrqLine>,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    intms: u32,
    sqs: HashMap<u16, Sq>,
    cqs: HashMap<u16, Cq>,
}

impl Nvme {
    /// A controller for the raw disk image at `path`, doing DMA to `mem`. `serial` names
    /// the disk to the guest.
    pub fn open(path: &Path, read_only: bool, serial: &str, mem: Arc<GuestMemory>) -> Result<Nvme> {
        let file_err = |source| Error::File { path: path.to_owned(), source };
        let file = OpenOptions::new().read(true).write(!read_only).open(path).map_err(file_err)?;
        let len = file.metadata().map_err(file_err)?.len();
        let mut s = [b' '; 20];
        let n = serial.len().min(20);
        s[..n].copy_from_slice(&serial.as_bytes()[..n]);
        Ok(Nvme {
            mem,
            file,
            read_only,
            blocks: len / BLOCK,
            serial: s,
            irq: None,
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            intms: 0,
            sqs: HashMap::new(),
            cqs: HashMap::new(),
        })
    }

    fn cap() -> u64 {
        // MQES, CQR (contiguous queues), TO (2.5 s), CSS: NVM command set.
        (MAX_QUEUE_ENTRIES as u64 - 1) | 1 << 16 | 5 << 24 | 1 << 37
    }

    fn enable(&mut self) {
        let asqs = (self.aqa & 0xfff) + 1;
        let acqs = ((self.aqa >> 16) & 0xfff) + 1;
        self.sqs.clear();
        self.cqs.clear();
        self.cqs.insert(0, Cq { base: self.acq, size: acqs, tail: 0, head: 0, phase: true, interrupts: true });
        self.sqs.insert(0, Sq { base: self.asq, size: asqs, head: 0, cq: 0 });
        self.csts = 1; // RDY
    }

    fn reset(&mut self) {
        self.sqs.clear();
        self.cqs.clear();
        self.csts = 0;
        self.update_irq();
    }

    fn write_cc(&mut self, value: u32) {
        let was = self.cc & 1;
        self.cc = value;
        match (was, value & 1) {
            (0, 1) => self.enable(),
            (1, 0) => self.reset(),
            _ => {}
        }
        // Shutdown notification: shut down at once.
        if (value >> 14) & 3 != 0 {
            self.csts = (self.csts & !(3 << 2)) | 2 << 2;
        }
    }

    fn update_irq(&self) {
        let pending = self.intms & 1 == 0 && self.cqs.values().any(|cq| cq.interrupts && cq.head != cq.tail);
        if let Some(irq) = &self.irq {
            irq.set(pending);
        }
    }

    fn doorbell(&mut self, index: u64, value: u32) {
        let qid = (index / 2) as u16;
        if index.is_multiple_of(2) {
            // A submission queue's new tail: run everything up to it.
            let Some(sq) = self.sqs.get(&qid).copied() else { return };
            if value >= sq.size {
                return;
            }
            let mut head = sq.head;
            while head != value {
                let cmd = self.fetch(sq.base + head as u64 * 64);
                head = (head + 1) % sq.size;
                if let Some(sq) = self.sqs.get_mut(&qid) {
                    sq.head = head;
                }
                match cmd {
                    Some(cmd) => self.execute(qid, sq.cq, cmd, head),
                    None => break,
                }
            }
        } else if let Some(cq) = self.cqs.get_mut(&qid) {
            // A completion queue's new head: the driver consumed up to here.
            if value < cq.size {
                cq.head = value;
            }
        }
        self.update_irq();
    }

    fn fetch(&self, addr: u64) -> Option<Command> {
        let mut e = [0u8; 64];
        self.mem.read(addr, &mut e).ok()?;
        let u32_at = |o: usize| u32::from_le_bytes(e[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(e[o..o + 8].try_into().unwrap());
        Some(Command {
            opcode: e[0],
            cid: u16::from_le_bytes([e[2], e[3]]),
            nsid: u32_at(4),
            prp1: u64_at(24),
            prp2: u64_at(32),
            cdw10: u32_at(40),
            cdw11: u32_at(44),
            cdw12: u32_at(48),
        })
    }

    fn execute(&mut self, sqid: u16, cqid: u16, cmd: Command, sq_head: u32) {
        // Asynchronous event requests complete only when there's an event, and there never is.
        if sqid == 0 && cmd.opcode == 0x0c {
            return;
        }
        let (status, result) = if sqid == 0 { self.admin(&cmd) } else { self.io(&cmd) };
        self.complete(cqid, sqid, sq_head, cmd.cid, status, result);
    }

    fn complete(&mut self, cqid: u16, sqid: u16, sq_head: u32, cid: u16, status: u16, result: u32) {
        let Some(cq) = self.cqs.get_mut(&cqid) else { return };
        let mut e = [0u8; 16];
        e[0..4].copy_from_slice(&result.to_le_bytes());
        e[8..10].copy_from_slice(&(sq_head as u16).to_le_bytes());
        e[10..12].copy_from_slice(&sqid.to_le_bytes());
        e[12..14].copy_from_slice(&cid.to_le_bytes());
        e[14..16].copy_from_slice(&((status << 1) | cq.phase as u16).to_le_bytes());
        let addr = cq.base + cq.tail as u64 * 16;
        // The phase-tagged status goes in last, so the driver never sees half an entry.
        let _ = self.mem.write(addr, &e[..14]);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let _ = self.mem.write(addr + 14, &e[14..16]);
        cq.tail += 1;
        if cq.tail == cq.size {
            cq.tail = 0;
            cq.phase = !cq.phase;
        }
    }

    /// The guest pages a transfer of `len` bytes uses, from its PRP1 and PRP2.
    fn prps(&self, cmd: &Command, len: u64) -> Option<Vec<(u64, u64)>> {
        let mut segs = Vec::new();
        let first = (PAGE - (cmd.prp1 % PAGE)).min(len);
        segs.push((cmd.prp1, first));
        let mut left = len - first;
        if left == 0 {
            return Some(segs);
        }
        if left <= PAGE {
            segs.push((cmd.prp2, left));
            return Some(segs);
        }
        // PRP2 points at a list of page addresses; its last entry may chain to another list.
        let mut list = cmd.prp2;
        while left > 0 {
            let entries = (PAGE - list % PAGE) / 8;
            for i in 0..entries {
                let mut a = [0u8; 8];
                self.mem.read(list + i * 8, &mut a).ok()?;
                let addr = u64::from_le_bytes(a);
                if i == entries - 1 && left > PAGE {
                    list = addr;
                    break;
                }
                let n = left.min(PAGE);
                segs.push((addr, n));
                left -= n;
                if left == 0 {
                    break;
                }
            }
        }
        Some(segs)
    }

    /// Copy `data` to the guest through the command's PRPs.
    fn write_guest(&self, cmd: &Command, data: &[u8]) -> u16 {
        let Some(segs) = self.prps(cmd, data.len() as u64) else { return sc::DATA_TRANSFER_ERROR };
        let mut at = 0usize;
        for (addr, len) in segs {
            if self.mem.write(addr, &data[at..at + len as usize]).is_err() {
                return sc::DATA_TRANSFER_ERROR;
            }
            at += len as usize;
        }
        sc::SUCCESS
    }

    fn read_guest(&self, cmd: &Command, len: u64) -> std::result::Result<Vec<u8>, u16> {
        let segs = self.prps(cmd, len).ok_or(sc::DATA_TRANSFER_ERROR)?;
        let mut data = vec![0u8; len as usize];
        let mut at = 0usize;
        for (addr, n) in segs {
            self.mem.read(addr, &mut data[at..at + n as usize]).map_err(|_| sc::DATA_TRANSFER_ERROR)?;
            at += n as usize;
        }
        Ok(data)
    }

    fn admin(&mut self, cmd: &Command) -> (u16, u32) {
        match cmd.opcode {
            0x06 => (self.identify(cmd), 0),
            0x09 | 0x0a => {
                // Set or get features: the number of queues, and anything else accepted.
                let fid = cmd.cdw10 & 0xff;
                if fid == 0x07 {
                    let n = (MAX_IO_QUEUES - 1) as u32;
                    (sc::SUCCESS, n | n << 16)
                } else {
                    (sc::SUCCESS, 0)
                }
            }
            0x05 => self.create_cq(cmd),
            0x01 => self.create_sq(cmd),
            0x00 => {
                let qid = (cmd.cdw10 & 0xffff) as u16;
                if qid == 0 || self.sqs.remove(&qid).is_none() {
                    return (sc::INVALID_QUEUE_ID, 0);
                }
                (sc::SUCCESS, 0)
            }
            0x04 => {
                let qid = (cmd.cdw10 & 0xffff) as u16;
                if qid == 0 || self.cqs.remove(&qid).is_none() {
                    return (sc::INVALID_QUEUE_ID, 0);
                }
                (sc::SUCCESS, 0)
            }
            0x02 => {
                // Get log page: an empty one of the size asked for.
                let dwords = ((cmd.cdw10 >> 16) & 0xffff) as u64 + 1;
                (self.write_guest(cmd, &vec![0u8; (dwords * 4).min(PAGE * 2) as usize]), 0)
            }
            0x08 => (sc::SUCCESS, 1), // abort: the command wasn't aborted
            _ => (sc::INVALID_OPCODE, 0),
        }
    }

    fn create_cq(&mut self, cmd: &Command) -> (u16, u32) {
        let qid = (cmd.cdw10 & 0xffff) as u16;
        let size = ((cmd.cdw10 >> 16) & 0xffff) + 1;
        if qid == 0 || qid > MAX_IO_QUEUES || self.cqs.contains_key(&qid) {
            return (sc::INVALID_QUEUE_ID, 0);
        }
        if !(2..=MAX_QUEUE_ENTRIES).contains(&size) || cmd.cdw11 & 1 == 0 {
            return (sc::INVALID_QUEUE_SIZE, 0);
        }
        let interrupts = cmd.cdw11 & 2 != 0;
        self.cqs.insert(qid, Cq { base: cmd.prp1, size, tail: 0, head: 0, phase: true, interrupts });
        (sc::SUCCESS, 0)
    }

    fn create_sq(&mut self, cmd: &Command) -> (u16, u32) {
        let qid = (cmd.cdw10 & 0xffff) as u16;
        let size = ((cmd.cdw10 >> 16) & 0xffff) + 1;
        let cq = (cmd.cdw11 >> 16) as u16;
        if qid == 0 || qid > MAX_IO_QUEUES || self.sqs.contains_key(&qid) || !self.cqs.contains_key(&cq) || cq == 0 {
            return (sc::INVALID_QUEUE_ID, 0);
        }
        if !(2..=MAX_QUEUE_ENTRIES).contains(&size) || cmd.cdw11 & 1 == 0 {
            return (sc::INVALID_QUEUE_SIZE, 0);
        }
        self.sqs.insert(qid, Sq { base: cmd.prp1, size, head: 0, cq });
        (sc::SUCCESS, 0)
    }

    fn identify(&self, cmd: &Command) -> u16 {
        let mut d = vec![0u8; PAGE as usize];
        match cmd.cdw10 & 0xff {
            // Namespace.
            0x00 => {
                if cmd.nsid != 1 {
                    return sc::INVALID_NAMESPACE;
                }
                for at in [0, 8, 16] {
                    d[at..at + 8].copy_from_slice(&self.blocks.to_le_bytes()); // size, capacity, use
                }
                d[25] = 0; // one LBA format
                d[26] = 0; // using format 0
                d[128..132].copy_from_slice(&(9u32 << 16).to_le_bytes()); // 512-byte blocks
            }
            // Controller.
            0x01 => {
                d[0..2].copy_from_slice(&0x1b36u16.to_le_bytes()); // PCI vendor
                d[2..4].copy_from_slice(&0x1b36u16.to_le_bytes()); // subsystem vendor
                d[4..24].copy_from_slice(&self.serial);
                let mut model = [b' '; 40];
                model[..15].copy_from_slice(b"Ferro NVMe Disk");
                d[24..64].copy_from_slice(&model);
                d[64..72].copy_from_slice(b"1.0     ");
                d[77] = MDTS;
                d[78..80].copy_from_slice(&1u16.to_le_bytes()); // controller ID
                d[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes()); // version 1.4
                d[512] = 0x66; // SQ entries: 64 bytes
                d[513] = 0x44; // CQ entries: 16 bytes
                d[516..520].copy_from_slice(&1u32.to_le_bytes()); // one namespace
                d[525] = 1; // volatile write cache: flush means something
            }
            // Active namespace list.
            0x02 => d[0..4].copy_from_slice(&1u32.to_le_bytes()),
            // Namespace identification descriptors: none.
            0x03 => {}
            _ => return sc::INVALID_FIELD,
        }
        self.write_guest(cmd, &d)
    }

    fn io(&mut self, cmd: &Command) -> (u16, u32) {
        if cmd.opcode != 0x00 && cmd.nsid != 1 {
            return (sc::INVALID_NAMESPACE, 0);
        }
        match cmd.opcode {
            0x00 => match self.file.sync_data() {
                Ok(()) => (sc::SUCCESS, 0),
                Err(_) => (sc::WRITE_FAULT, 0),
            },
            0x01 | 0x02 => {
                let lba = cmd.cdw10 as u64 | (cmd.cdw11 as u64) << 32;
                let count = (cmd.cdw12 & 0xffff) as u64 + 1;
                if lba.checked_add(count).is_none_or(|end| end > self.blocks) {
                    return (sc::LBA_OUT_OF_RANGE, 0);
                }
                let len = count * BLOCK;
                if len > PAGE << MDTS {
                    return (sc::INVALID_FIELD, 0);
                }
                if cmd.opcode == 0x02 {
                    let mut data = vec![0u8; len as usize];
                    if self.file.read_exact_at(&mut data, lba * BLOCK).is_err() {
                        return (sc::READ_ERROR, 0);
                    }
                    (self.write_guest(cmd, &data), 0)
                } else {
                    if self.read_only {
                        return (sc::READ_ONLY, 0);
                    }
                    match self.read_guest(cmd, len) {
                        Ok(data) => match self.file.write_all_at(&data, lba * BLOCK) {
                            Ok(()) => (sc::SUCCESS, 0),
                            Err(_) => (sc::WRITE_FAULT, 0),
                        },
                        Err(status) => (status, 0),
                    }
                }
            }
            _ => (sc::INVALID_OPCODE, 0),
        }
    }
}

impl PciFunction for Nvme {
    fn save(&self, w: &mut StateWriter) {
        for v in [self.cc, self.csts, self.aqa, self.intms] {
            w.u32(v);
        }
        w.u64(self.asq);
        w.u64(self.acq);
        let mut sqs: Vec<_> = self.sqs.iter().collect();
        sqs.sort_by_key(|(id, _)| **id);
        w.u64(sqs.len() as u64);
        for (&id, sq) in sqs {
            w.u16(id);
            w.u64(sq.base);
            w.u32(sq.size);
            w.u32(sq.head);
            w.u16(sq.cq);
        }
        let mut cqs: Vec<_> = self.cqs.iter().collect();
        cqs.sort_by_key(|(id, _)| **id);
        w.u64(cqs.len() as u64);
        for (&id, cq) in cqs {
            w.u16(id);
            w.u64(cq.base);
            for v in [cq.size, cq.tail, cq.head] {
                w.u32(v);
            }
            w.bool(cq.phase);
            w.bool(cq.interrupts);
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        (self.cc, self.csts, self.aqa, self.intms) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        self.asq = r.u64()?;
        self.acq = r.u64()?;
        let bad = || snapshot::bad("a saved NVMe queue is inconsistent");
        self.sqs.clear();
        for _ in 0..r.count(20)? {
            let id = r.u16()?;
            let sq = Sq { base: r.u64()?, size: r.u32()?, head: r.u32()?, cq: r.u16()? };
            if sq.size == 0 || sq.size > 65536 || sq.head >= sq.size {
                return Err(bad());
            }
            self.sqs.insert(id, sq);
        }
        self.cqs.clear();
        for _ in 0..r.count(24)? {
            let id = r.u16()?;
            let (base, size, tail, head) = (r.u64()?, r.u32()?, r.u32()?, r.u32()?);
            let cq = Cq { base, size, tail, head, phase: r.bool()?, interrupts: r.bool()? };
            if cq.size == 0 || cq.size > 65536 || cq.tail >= cq.size || cq.head >= cq.size {
                return Err(bad());
            }
            self.cqs.insert(id, cq);
        }
        self.update_irq();
        Ok(())
    }

    fn ids(&self) -> (u16, u16) {
        // QEMU's NVMe IDs, which guests recognise; drivers bind to the class anyway.
        (0x1b36, 0x0010)
    }

    fn class(&self) -> u32 {
        0x01_08_02 // mass storage, non-volatile memory, NVMe
    }

    fn bars(&self) -> Vec<(usize, BarSpec)> {
        vec![(0, BarSpec { size: BAR_SIZE, wide: true })]
    }

    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        let value = match offset {
            reg::CAP => Self::cap(),
            o if o == reg::CAP + 4 => Self::cap() >> 32,
            reg::VS => 0x0001_0400,
            reg::INTMS | reg::INTMC => self.intms as u64,
            reg::CC => self.cc as u64,
            reg::CSTS => self.csts as u64,
            reg::AQA => self.aqa as u64,
            reg::ASQ => self.asq,
            o if o == reg::ASQ + 4 => self.asq >> 32,
            reg::ACQ => self.acq,
            o if o == reg::ACQ + 4 => self.acq >> 32,
            _ => 0,
        };
        write_le(data, value);
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) {
        let value = read_le(data);
        let set_half = |reg: &mut u64, high: bool| {
            if data.len() == 8 {
                *reg = value;
            } else if high {
                *reg = (*reg & 0xffff_ffff) | value << 32;
            } else {
                *reg = (*reg & !0xffff_ffff) | value;
            }
        };
        match offset {
            reg::INTMS => {
                self.intms |= value as u32;
                self.update_irq();
            }
            reg::INTMC => {
                self.intms &= !(value as u32);
                self.update_irq();
            }
            reg::CC => self.write_cc(value as u32),
            reg::AQA => self.aqa = value as u32,
            reg::ASQ => set_half(&mut self.asq, false),
            o if o == reg::ASQ + 4 => set_half(&mut self.asq, true),
            reg::ACQ => set_half(&mut self.acq, false),
            o if o == reg::ACQ + 4 => set_half(&mut self.acq, true),
            o if o >= reg::DOORBELLS && self.csts & 1 != 0 => self.doorbell((o - reg::DOORBELLS) / 4, value as u32),
            _ => {}
        }
    }

    fn attach_irq(&mut self, irq: IrqLine) {
        self.irq = Some(irq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::irq::tests::line;
    use crate::layout::RAM_BASE;

    const ASQ: u64 = RAM_BASE + 0x1_0000;
    const ACQ: u64 = RAM_BASE + 0x2_0000;
    const IOSQ: u64 = RAM_BASE + 0x3_0000;
    const IOCQ: u64 = RAM_BASE + 0x4_0000;
    const BUF: u64 = RAM_BASE + 0x10_0000;

    struct Host {
        nvme: Nvme,
        mem: Arc<GuestMemory>,
        sq_tail: [u32; 2],
        cq_head: [u32; 2],
        _path: std::path::PathBuf,
    }

    impl Host {
        fn new(tag: &str, blocks: u64) -> (Host, Arc<crate::devices::irq::tests::RecordingSink>) {
            let path = std::env::temp_dir().join(format!("ferro-nvme-{tag}-{}", std::process::id()));
            std::fs::write(&path, vec![0u8; (blocks * BLOCK) as usize]).unwrap();
            let mem = Arc::new(GuestMemory::new(RAM_BASE, 4 << 20).unwrap());
            let mut nvme = Nvme::open(&path, false, "FERRO0001", mem.clone()).unwrap();
            let (irq, sink) = line(40);
            nvme.attach_irq(irq);
            let mut h = Host { nvme, mem, sq_tail: [0; 2], cq_head: [0; 2], _path: path };
            h.w32(reg::AQA, 15 << 16 | 15);
            h.w64(reg::ASQ, ASQ);
            h.w64(reg::ACQ, ACQ);
            h.w32(reg::CC, 1 | 6 << 16 | 4 << 20);
            assert_eq!(h.r32(reg::CSTS) & 1, 1, "ready");
            (h, sink)
        }

        fn r32(&mut self, off: u64) -> u32 {
            let mut b = [0; 4];
            self.nvme.bar_read(0, off, &mut b);
            u32::from_le_bytes(b)
        }

        fn w32(&mut self, off: u64, v: u32) {
            self.nvme.bar_write(0, off, &v.to_le_bytes());
        }

        fn w64(&mut self, off: u64, v: u64) {
            self.nvme.bar_write(0, off, &v.to_le_bytes());
        }

        /// Submit a command on queue `q` and return its completion's status and result.
        fn submit(&mut self, q: usize, opcode: u8, nsid: u32, prp: (u64, u64), cdw: [u32; 3]) -> (u16, u32) {
            let (sq, cq, size) = if q == 0 { (ASQ, ACQ, 16) } else { (IOSQ, IOCQ, 8) };
            let mut e = [0u8; 64];
            e[0] = opcode;
            e[2..4].copy_from_slice(&(0x40 + self.sq_tail[q] as u16).to_le_bytes());
            e[4..8].copy_from_slice(&nsid.to_le_bytes());
            e[24..32].copy_from_slice(&prp.0.to_le_bytes());
            e[32..40].copy_from_slice(&prp.1.to_le_bytes());
            for (i, v) in cdw.iter().enumerate() {
                e[40 + 4 * i..44 + 4 * i].copy_from_slice(&v.to_le_bytes());
            }
            self.mem.write(sq + self.sq_tail[q] as u64 * 64, &e).unwrap();
            self.sq_tail[q] = (self.sq_tail[q] + 1) % size;
            self.w32(reg::DOORBELLS + 8 * q as u64, self.sq_tail[q]);
            let mut c = [0u8; 16];
            self.mem.read(cq + self.cq_head[q] as u64 * 16, &mut c).unwrap();
            self.cq_head[q] = (self.cq_head[q] + 1) % size;
            self.w32(reg::DOORBELLS + 8 * q as u64 + 4, self.cq_head[q]);
            let status = u16::from_le_bytes([c[14], c[15]]);
            assert_eq!(status & 1, 1, "phase tag set on the first pass");
            (status >> 1, u32::from_le_bytes(c[0..4].try_into().unwrap()))
        }
    }

    #[test]
    fn identifies_creates_queues_and_moves_data() {
        let (mut h, irq) = Host::new("io", 2048);
        assert_eq!(h.r32(reg::VS), 0x0001_0400);

        assert_eq!(h.submit(0, 0x06, 0, (BUF, 0), [1, 0, 0]).0, sc::SUCCESS);
        let mut id = [0u8; 64];
        h.mem.read(BUF, &mut id).unwrap();
        assert_eq!(&id[4..13], b"FERRO0001");
        assert_eq!(&id[24..39], b"Ferro NVMe Disk");
        assert_eq!(h.submit(0, 0x06, 1, (BUF, 0), [0, 0, 0]).0, sc::SUCCESS);
        let mut ns = [0u8; 8];
        h.mem.read(BUF, &mut ns).unwrap();
        assert_eq!(u64::from_le_bytes(ns), 2048, "namespace size in blocks");
        assert_eq!(h.submit(0, 0x09, 0, (0, 0), [7, 0, 0]), (sc::SUCCESS, 15 | 15 << 16));
        assert!(!irq.level(40), "every completion consumed");

        // An I/O queue pair of 8 entries, interrupts on.
        assert_eq!(h.submit(0, 0x05, 0, (IOCQ, 0), [1 | 7 << 16, 0b11, 0]).0, sc::SUCCESS);
        assert_eq!(h.submit(0, 0x01, 0, (IOSQ, 0), [1 | 7 << 16, 1 | 1 << 16, 0]).0, sc::SUCCESS);
        assert_eq!(h.submit(0, 0x01, 0, (IOSQ, 0), [2 | 7 << 16, 1 | 9 << 16, 0]).0, sc::INVALID_QUEUE_ID);

        // Write 3 pages (needs a PRP list), read them back elsewhere.
        let data: Vec<u8> = (0..3 * PAGE).map(|i| (i % 251) as u8).collect();
        let pages = [BUF + 0x1_0000, BUF + 0x3_0000, BUF + 0x5_0000];
        for (i, p) in pages.iter().enumerate() {
            h.mem.write(*p, &data[i * PAGE as usize..(i + 1) * PAGE as usize]).unwrap();
        }
        let list = BUF + 0x9_0000;
        h.mem.write(list, &pages[1].to_le_bytes()).unwrap();
        h.mem.write(list + 8, &pages[2].to_le_bytes()).unwrap();
        let blocks = (3 * PAGE / BLOCK) as u32;
        assert_eq!(h.submit(1, 0x01, 1, (pages[0], list), [16, 0, blocks - 1]).0, sc::SUCCESS);
        assert_eq!(h.submit(1, 0x00, 1, (0, 0), [0, 0, 0]).0, sc::SUCCESS, "flush");
        let out = BUF + 0x20_0000;
        let out_list = BUF + 0x9_1000;
        h.mem.write(out_list, &(out + PAGE).to_le_bytes()).unwrap();
        h.mem.write(out_list + 8, &(out + 2 * PAGE).to_le_bytes()).unwrap();
        assert_eq!(h.submit(1, 0x02, 1, (out, out_list), [16, 0, blocks - 1]).0, sc::SUCCESS);
        let mut back = vec![0u8; data.len()];
        h.mem.read(out, &mut back).unwrap();
        assert_eq!(back, data);
        let disk = std::fs::read(&h._path).unwrap();
        assert_eq!(&disk[16 * 512..16 * 512 + 3 * PAGE as usize], &data[..]);

        assert_eq!(h.submit(1, 0x02, 1, (out, 0), [2047, 0, 1]).0, sc::LBA_OUT_OF_RANGE);
        assert_eq!(h.submit(1, 0x02, 2, (out, 0), [0, 0, 0]).0, sc::INVALID_NAMESPACE);
        assert_eq!(h.submit(1, 0x7f, 1, (out, 0), [0, 0, 0]).0, sc::INVALID_OPCODE);

        // Disabling resets the controller.
        h.w32(reg::CC, 0);
        assert_eq!(h.r32(reg::CSTS) & 1, 0);
        let _ = std::fs::remove_file(&h._path);
    }
}
