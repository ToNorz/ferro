//! virtqueue and transport tests, plus a minimal driver the device tests share.

use std::sync::Arc;

use super::queue::flags;
use super::*;
use crate::devices::bus::MmioDevice;
use crate::devices::irq::tests::line;
use crate::layout::RAM_BASE;

/// Where the test driver puts its queue; data buffers go above it.
pub(crate) const QUEUE: u64 = RAM_BASE + 0x10_0000;
const AVAIL: u64 = QUEUE + 0x1000;
const USED: u64 = QUEUE + 0x2000;
const QUEUE_SIZE: u16 = 16;

/// Plays the guest driver's part of a virtqueue.
pub(crate) struct Driver {
    pub(crate) mem: Arc<GuestMemory>,
    pub(crate) queue: Queue,
    /// Where its descriptor table is; the avail and used rings follow it.
    base: u64,
    next_desc: u16,
    avail_idx: u16,
    used_seen: u16,
}

impl Driver {
    /// A driver for `device`'s first queue, set up and ready.
    pub(crate) fn new(device: &dyn VirtioDevice) -> Driver {
        let mem = Arc::new(GuestMemory::new(RAM_BASE, 16 << 20).unwrap());
        Driver::at(mem, device.queue_max_sizes()[0], QUEUE)
    }

    /// A driver for another queue of the same device, in the same memory, with its
    /// descriptor table at `base` (keep 0x3000 bytes free there).
    pub(crate) fn sharing(&self, max_size: u16, base: u64) -> Driver {
        Driver::at(self.mem.clone(), max_size, base)
    }

    fn at(mem: Arc<GuestMemory>, max_size: u16, base: u64) -> Driver {
        let mut queue = Queue::new(max_size);
        queue.size = QUEUE_SIZE;
        queue.desc_table = base;
        queue.avail_ring = base + (AVAIL - QUEUE);
        queue.used_ring = base + (USED - QUEUE);
        queue.ready = true;
        assert!(queue.is_valid(&mem));
        Driver { mem, queue, base, next_desc: 0, avail_idx: 0, used_seen: 0 }
    }

    /// Write a descriptor.
    fn write_desc(&self, table: u64, index: u16, addr: u64, len: u32, desc_flags: u16, next: u16) {
        let base = table + 16 * index as u64;
        self.mem.write_u64(base, addr).unwrap();
        self.mem.write_u32(base + 8, len).unwrap();
        self.mem.write_u16(base + 12, desc_flags).unwrap();
        self.mem.write_u16(base + 14, next).unwrap();
    }

    /// Make the head descriptor `head` available.
    pub(crate) fn publish(&mut self, head: u16) {
        let slot = (self.avail_idx % QUEUE_SIZE) as u64;
        self.mem.write_u16(self.queue.avail_ring + 4 + 2 * slot, head).unwrap();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.mem.write_u16(self.queue.avail_ring + 2, self.avail_idx).unwrap();
    }

    /// Queue a chain of `(address, length, device-writable)` buffers. Returns its head.
    pub(crate) fn push(&mut self, buffers: &[(u64, u32, bool)]) -> u16 {
        let head = self.next_desc;
        for (i, &(addr, len, writable)) in buffers.iter().enumerate() {
            let index = self.next_desc;
            self.next_desc = (self.next_desc + 1) % QUEUE_SIZE;
            let last = i == buffers.len() - 1;
            let desc_flags = if writable { flags::WRITE } else { 0 } | if last { 0 } else { flags::NEXT };
            self.write_desc(self.base, index, addr, len, desc_flags, self.next_desc);
        }
        self.publish(head);
        head
    }

    /// Queue a chain whose head points at an indirect table holding `buffers`.
    pub(crate) fn push_indirect(&mut self, table: u64, buffers: &[(u64, u32, bool)]) -> u16 {
        for (i, &(addr, len, writable)) in buffers.iter().enumerate() {
            let last = i == buffers.len() - 1;
            let desc_flags = if writable { flags::WRITE } else { 0 } | if last { 0 } else { flags::NEXT };
            self.write_desc(table, i as u16, addr, len, desc_flags, i as u16 + 1);
        }
        let head = self.next_desc;
        self.next_desc = (self.next_desc + 1) % QUEUE_SIZE;
        self.write_desc(self.base, head, table, 16 * buffers.len() as u32, flags::INDIRECT, 0);
        self.publish(head);
        head
    }

    /// Used ring entries returned since the last call: `(head, length)`.
    pub(crate) fn used(&mut self) -> Vec<(u16, u32)> {
        let idx = self.mem.read_u16(self.queue.used_ring + 2).unwrap();
        let mut entries = Vec::new();
        while self.used_seen != idx {
            let entry = self.queue.used_ring + 4 + 8 * (self.used_seen % QUEUE_SIZE) as u64;
            entries.push((self.mem.read_u32(entry).unwrap() as u16, self.mem.read_u32(entry + 4).unwrap()));
            self.used_seen = self.used_seen.wrapping_add(1);
        }
        entries
    }
}

/// A device that just echoes: it copies each request's readable bytes into its writable
/// buffers.
struct Echo;

impl VirtioDevice for Echo {
    fn device_type(&self) -> u32 {
        42
    }
    fn features(&self) -> u64 {
        1 << 3
    }
    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 32]
    }
    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&[1, 2, 3, 4], offset, data);
    }
    fn process_queue(&mut self, _index: usize, queue: &mut Queue, mem: &GuestMemory) -> crate::Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut reader = chain.reader(mem);
            let mut data = vec![0; reader.remaining()];
            reader.read_exact(&mut data)?;
            let mut writer = chain.writer(mem);
            let n = data.len().min(writer.remaining());
            writer.write_all(&data[..n])?;
            queue.add_used(mem, chain.head, n as u32)?;
            used = true;
        }
        Ok(used)
    }
}

// ---- virtqueues ----

#[test]
fn reads_and_writes_across_buffers() {
    let mut d = Driver::new(&Echo);
    let (a, b, c) = (QUEUE + 0x10000, QUEUE + 0x11000, QUEUE + 0x12000);
    d.mem.write(a, b"hello ").unwrap();
    d.mem.write(b, b"world").unwrap();
    let head = d.push(&[(a, 6, false), (b, 5, false), (c, 4, true), (c + 0x100, 20, true)]);
    let chain = d.queue.pop(&d.mem).unwrap().unwrap();
    assert_eq!(chain.head, head);
    assert_eq!(chain.descriptors.len(), 4);

    let mut reader = chain.reader(&d.mem);
    assert_eq!(reader.remaining(), 11);
    let mut text = [0; 11];
    reader.read_exact(&mut text).unwrap();
    assert_eq!(&text, b"hello world");
    assert!(reader.read_exact(&mut [0]).is_err(), "reading past the end fails");

    let mut writer = chain.writer(&d.mem);
    assert_eq!(writer.remaining(), 24);
    writer.write_all(b"split across").unwrap();
    assert_eq!(writer.written(), 12);
    let mut out = [0; 8];
    d.mem.read(c + 0x100, &mut out).unwrap();
    assert_eq!(&out, b"t across", "the first 4 bytes went to the first buffer");

    assert!(d.queue.pop(&d.mem).unwrap().is_none());
    d.queue.add_used(&d.mem, head, 12).unwrap();
    assert_eq!(d.used(), vec![(head, 12)]);
}

#[test]
fn follows_indirect_tables() {
    let mut d = Driver::new(&Echo);
    let table = QUEUE + 0x8000;
    let buf = QUEUE + 0x10000;
    d.push_indirect(table, &[(buf, 8, false), (buf + 8, 8, true)]);
    let chain = d.queue.pop(&d.mem).unwrap().unwrap();
    assert_eq!(
        chain.descriptors,
        vec![
            queue::Descriptor { addr: buf, len: 8, writable: false },
            queue::Descriptor { addr: buf + 8, len: 8, writable: true }
        ]
    );
}

#[test]
fn rejects_malformed_chains() {
    let buf = QUEUE + 0x10000;

    // A chain that loops back on itself.
    let mut d = Driver::new(&Echo);
    d.write_desc(QUEUE, 0, buf, 4, flags::NEXT, 1);
    d.write_desc(QUEUE, 1, buf, 4, flags::NEXT, 0);
    d.publish(0);
    assert!(d.queue.pop(&d.mem).is_err());

    // A buffer outside guest RAM.
    let mut d = Driver::new(&Echo);
    d.push(&[(RAM_BASE + (64 << 20), 4, false)]);
    assert!(d.queue.pop(&d.mem).is_err());

    // A next index past the table.
    let mut d = Driver::new(&Echo);
    d.write_desc(QUEUE, 0, buf, 4, flags::NEXT, QUEUE_SIZE);
    d.publish(0);
    assert!(d.queue.pop(&d.mem).is_err());

    // An indirect table inside an indirect table.
    let mut d = Driver::new(&Echo);
    let table = QUEUE + 0x8000;
    d.push_indirect(table, &[(buf, 4, false)]);
    d.write_desc(table, 0, table, 16, flags::INDIRECT, 0);
    assert!(d.queue.pop(&d.mem).is_err());

    // The driver claims more buffers than the queue holds.
    let mut d = Driver::new(&Echo);
    d.mem.write_u16(AVAIL + 2, QUEUE_SIZE + 1).unwrap();
    assert!(d.queue.pop(&d.mem).is_err());
}

#[test]
fn validates_queue_setup() {
    let d = Driver::new(&Echo);
    let mut q = d.queue.clone();
    q.size = 12;
    assert!(!q.is_valid(&d.mem), "size must be a power of two");
    let mut q = d.queue.clone();
    q.size = 128;
    assert!(!q.is_valid(&d.mem), "size must not exceed the maximum");
    let mut q = d.queue.clone();
    q.used_ring = AVAIL + 2;
    assert!(!q.is_valid(&d.mem), "the used ring must be 4-byte aligned");
    let mut q = d.queue.clone();
    q.desc_table = 0x1000;
    assert!(!q.is_valid(&d.mem), "the table must be in guest RAM");
}

// ---- the MMIO transport ----

fn r32(t: &mut MmioTransport, offset: u64) -> u32 {
    let mut b = [0; 4];
    t.read(offset, &mut b);
    u32::from_le_bytes(b)
}

fn w32(t: &mut MmioTransport, offset: u64, value: u32) {
    t.write(offset, &value.to_le_bytes());
}

/// Bring the transport up the way Linux does, with queue 0 at the test driver's addresses.
fn bring_up(t: &mut MmioTransport) {
    w32(t, 0x70, mmio::status::ACKNOWLEDGE);
    w32(t, 0x70, mmio::status::ACKNOWLEDGE | mmio::status::DRIVER);
    w32(t, 0x24, 1);
    w32(t, 0x20, 1); // VERSION_1
    w32(t, 0x24, 0);
    w32(t, 0x20, 1 << 3);
    w32(t, 0x70, 0b1011);
    assert_eq!(r32(t, 0x70) & mmio::status::FEATURES_OK, mmio::status::FEATURES_OK);
    w32(t, 0x30, 0);
    w32(t, 0x38, QUEUE_SIZE as u32);
    for (low, addr) in [(0x80, QUEUE), (0x90, AVAIL), (0xa0, USED)] {
        w32(t, low, addr as u32);
        w32(t, low + 4, (addr >> 32) as u32);
    }
    w32(t, 0x44, 1);
    w32(t, 0x70, 0b1111);
}

#[test]
fn identifies_the_device() {
    let d = Driver::new(&Echo);
    let (irq, _) = line(48);
    let mut t = MmioTransport::new(Box::new(Echo), d.mem.clone(), irq);
    assert_eq!(r32(&mut t, 0x00), 0x7472_6976, "magic");
    assert_eq!(r32(&mut t, 0x04), 2, "version");
    assert_eq!(r32(&mut t, 0x08), 42, "device ID");
    assert_eq!(r32(&mut t, 0x10), (1 << 3) | (1 << 28), "low features");
    w32(&mut t, 0x14, 1);
    assert_eq!(r32(&mut t, 0x10), 1, "high features: VERSION_1");
    w32(&mut t, 0x30, 1);
    assert_eq!(r32(&mut t, 0x34), 32, "queue 1's maximum size");
    w32(&mut t, 0x30, 2);
    assert_eq!(r32(&mut t, 0x34), 0, "no queue 2");
    assert_eq!(r32(&mut t, 0x100), 0x0403_0201, "config space");
    for shm in [0xb0, 0xb4, 0xb8, 0xbc] {
        assert_eq!(r32(&mut t, shm), u32::MAX, "no shared memory region ({shm:#x})");
    }
}

#[test]
fn refuses_drivers_without_virtio_1() {
    let d = Driver::new(&Echo);
    let (irq, _) = line(48);
    let mut t = MmioTransport::new(Box::new(Echo), d.mem.clone(), irq);
    w32(&mut t, 0x20, 1 << 3);
    w32(&mut t, 0x70, 0b1011);
    assert_eq!(r32(&mut t, 0x70) & mmio::status::FEATURES_OK, 0);
}

#[test]
fn notify_processes_the_queue_and_interrupts() {
    let mut d = Driver::new(&Echo);
    let (irq, sink) = line(48);
    let mut t = MmioTransport::new(Box::new(Echo), d.mem.clone(), irq);
    bring_up(&mut t);

    let buf = QUEUE + 0x10000;
    d.mem.write(buf, b"ping").unwrap();
    d.push(&[(buf, 4, false), (buf + 0x100, 4, true)]);
    w32(&mut t, 0x50, 0);
    assert!(sink.level(48), "the used buffer raises the interrupt");
    assert_eq!(r32(&mut t, 0x60), 1);
    assert_eq!(d.used(), vec![(0, 4)]);
    let mut echo = [0; 4];
    d.mem.read(buf + 0x100, &mut echo).unwrap();
    assert_eq!(&echo, b"ping");

    w32(&mut t, 0x64, 1);
    assert!(!sink.level(48), "acknowledging lowers it");

    w32(&mut t, 0x70, 0);
    assert_eq!(r32(&mut t, 0x70), 0);
    assert_eq!(r32(&mut t, 0x44), 0, "reset disables the queues");
}

#[test]
fn a_misbehaving_driver_gets_needs_reset() {
    let mut d = Driver::new(&Echo);
    let (irq, sink) = line(48);
    let mut t = MmioTransport::new(Box::new(Echo), d.mem.clone(), irq);
    bring_up(&mut t);
    d.push(&[(RAM_BASE + (64 << 20), 4, false)]);
    w32(&mut t, 0x50, 0);
    assert_eq!(r32(&mut t, 0x70) & mmio::status::DEVICE_NEEDS_RESET, mmio::status::DEVICE_NEEDS_RESET);
    assert_eq!(r32(&mut t, 0x60), 2, "a config change interrupt says so");
    assert!(sink.level(48));
    w32(&mut t, 0x70, 0);
    assert_eq!(r32(&mut t, 0x70), 0, "a reset clears it");
}

#[test]
fn ignores_notifies_before_driver_ok() {
    let mut d = Driver::new(&Echo);
    let (irq, sink) = line(48);
    let mut t = MmioTransport::new(Box::new(Echo), d.mem.clone(), irq);
    d.push(&[(QUEUE + 0x10000, 4, false)]);
    w32(&mut t, 0x50, 0);
    assert!(!sink.level(48));
    assert!(d.used().is_empty());
}

#[test]
fn wakers_wait_for_the_gate() {
    let mut d = Driver::new(&Echo);
    let (irq, sink) = line(48);
    let t = Arc::new(Mutex::new(MmioTransport::new(Box::new(Echo), d.mem.clone(), irq)));
    bring_up(&mut t.lock().unwrap());
    let gate = Arc::new(WorkGate::default());
    let waker = DeviceWaker::default();
    waker.attach(&t, gate.clone());

    let buf = QUEUE + 0x10000;
    d.push(&[(buf, 4, false), (buf + 0x100, 4, true)]);
    waker.process_queue(0);
    waker.process_queue(0);
    assert!(d.used().is_empty() && !sink.level(48), "held back until the VM runs");
    gate.open();
    assert_eq!(d.used(), vec![(0, 4)], "done once the gate opens");
    assert!(sink.level(48));

    gate.close();
    d.push(&[(buf, 4, false), (buf + 0x100, 4, true)]);
    waker.process_queue(0);
    assert!(d.used().is_empty(), "held back while paused");
    gate.open();
    assert_eq!(d.used().len(), 1);
    waker.process_queue(0);
    assert!(d.used().is_empty(), "nothing new, and an open gate runs work straight away");

    // Other device work waits the same way, and runs once however often it was asked for.
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = runs.clone();
    let job: GateJob = Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    gate.close();
    gate.run_job(&job);
    gate.run_job(&job);
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "held back while paused");
    gate.open();
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    gate.run_job(&job);
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2, "run straight away while open");
}
