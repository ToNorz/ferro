//! virtio-balloon: lets the host take memory back from the guest, and the guest give back
//! what it isn't using.
//!
//! - **Inflating** the balloon: the host raises the number of pages it wants
//!   ([`BalloonControl::set_guest_memory`]); the guest's driver takes that many pages from
//!   its own allocator (dropping disk cache first) and lists them on the inflate queue. The
//!   VMM gives their host memory back to macOS. Deflating returns pages to the guest, which
//!   simply uses them again: they read as zeros.
//! - **Free page reporting**: the guest lists large runs of memory it has freed on the
//!   reporting queue, without being asked, and the VMM gives that memory back too. So a guest
//!   that touched all its memory once (an installer filling its disk cache, say) doesn't keep
//!   it all charged to the VM once it frees it.
//!
//! Guest pages are 4 KiB and the host's may be bigger (16 KiB on Apple Silicon); memory goes
//! back a whole host page at a time, so the balloon remembers which 4 KiB pieces of each host
//! page it holds until it has all of them.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::queue::Queue;
use super::{DeviceWaker, VirtioDevice, device_type};
use crate::Result;
use crate::memory::{GuestMemory, page_size};
use crate::snapshot::{StateReader, StateWriter};

/// The inflate queue's index.
pub const INFLATE: usize = 0;
/// The deflate queue's index.
pub const DEFLATE: usize = 1;
/// The free page reporting queue's index. Without the statistics and free page hinting
/// queues, which this device doesn't offer, it's the third.
pub const REPORTING: usize = 2;

const QUEUE_SIZES: [u16; 3] = [128, 128, 32];

mod feature {
    /// The guest may take pages back from the balloon when it's out of memory.
    pub const DEFLATE_ON_OOM: u64 = 1 << 2;
    /// The guest reports free pages on the reporting queue.
    pub const REPORTING: u64 = 1 << 5;
}

/// The balloon's unit: 4 KiB, whatever the guest's or host's page size.
pub const PAGE: u64 = 4096;

/// The host's side of the balloon: how much memory the guest may keep, and how much it has
/// given up. Outlives each boot, like the display's screen.
#[derive(Default)]
pub struct BalloonControl {
    /// Pages the host wants in the balloon (`num_pages`).
    target: AtomicU32,
    /// Pages the guest says are in it (`actual`).
    actual: AtomicU32,
    /// Bytes of host memory given back so far in this boot, by inflating or reporting.
    returned: AtomicU64,
    pub(crate) waker: DeviceWaker,
}

impl BalloonControl {
    /// A balloon with nothing in it.
    pub fn new() -> Arc<BalloonControl> {
        Arc::new(BalloonControl::default())
    }

    /// Let the guest keep `bytes` of its `full` bytes of memory: the balloon takes the rest.
    pub fn set_guest_memory(&self, full: u64, bytes: u64) {
        let pages = (full.saturating_sub(bytes.min(full)) / PAGE).min(u32::MAX as u64) as u32;
        if self.target.swap(pages, Ordering::AcqRel) != pages {
            self.waker.config_changed();
        }
    }

    /// The memory the guest may keep, out of `full`.
    pub fn guest_memory(&self, full: u64) -> u64 {
        full.saturating_sub(self.target.load(Ordering::Acquire) as u64 * PAGE)
    }

    /// Bytes in the balloon, as the guest last said.
    pub fn ballooned(&self) -> u64 {
        self.actual.load(Ordering::Acquire) as u64 * PAGE
    }

    /// Bytes of host memory given back in this boot, by the balloon and free page reporting.
    pub fn returned(&self) -> u64 {
        self.returned.load(Ordering::Acquire)
    }
}

/// A virtio memory balloon.
pub struct Balloon {
    control: Arc<BalloonControl>,
    /// For each host page with some but not all of its 4 KiB pieces in the balloon: which.
    partial: HashMap<u64, u64>,
}

impl Balloon {
    /// A balloon driven by `control`, empty for a fresh boot.
    pub fn new(control: Arc<BalloonControl>) -> Balloon {
        control.actual.store(0, Ordering::Release);
        control.returned.store(0, Ordering::Release);
        Balloon { control, partial: HashMap::new() }
    }

    /// Give back host memory for whole ranges the guest no longer needs.
    fn discard(&self, mem: &GuestMemory, addr: u64, len: u64) {
        match mem.discard(addr, len) {
            Ok(n) => {
                self.control.returned.fetch_add(n, Ordering::AcqRel);
            }
            Err(e) => log::debug!("virtio-balloon: {e}"),
        }
    }

    /// The guest put the 4 KiB page at `addr` in the balloon.
    fn inflated(&mut self, mem: &GuestMemory, addr: u64) {
        let host_page = page_size();
        let pieces = host_page / PAGE;
        if pieces <= 1 {
            return self.discard(mem, addr, PAGE);
        }
        let base = addr / host_page * host_page;
        let mask = self.partial.entry(base).or_default();
        *mask |= 1 << ((addr - base) / PAGE);
        if *mask == (1 << pieces) - 1 {
            self.partial.remove(&base);
            self.discard(mem, base, host_page);
        }
    }

    /// The guest took the 4 KiB page at `addr` back.
    fn deflated(&mut self, addr: u64) {
        let host_page = page_size();
        let base = addr / host_page * host_page;
        if let Some(mask) = self.partial.get_mut(&base) {
            *mask &= !(1 << ((addr - base) / PAGE));
            if *mask == 0 {
                self.partial.remove(&base);
            }
        }
    }
}

impl VirtioDevice for Balloon {
    fn device_type(&self) -> u32 {
        device_type::BALLOON
    }

    fn features(&self) -> u64 {
        feature::DEFLATE_ON_OOM | feature::REPORTING
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // num_pages, actual, free page hint command ID (unused), poison value (unused).
        let mut config = [0u8; 16];
        config[0..4].copy_from_slice(&self.control.target.load(Ordering::Acquire).to_le_bytes());
        config[4..8].copy_from_slice(&self.control.actual.load(Ordering::Acquire).to_le_bytes());
        super::read_config_bytes(&config, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        // The driver reports how many pages it holds in `actual`.
        if offset == 4 && data.len() == 4 {
            let actual = u32::from_le_bytes(data.try_into().expect("four bytes"));
            self.control.actual.store(actual, Ordering::Release);
        }
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            match index {
                INFLATE | DEFLATE => {
                    // A list of 32-bit page frame numbers, in 4 KiB units.
                    let mut reader = chain.reader(mem);
                    let mut pfns = vec![0u8; reader.remaining() / 4 * 4];
                    reader.read_exact(&mut pfns)?;
                    for pfn in pfns.as_chunks::<4>().0 {
                        let addr = u32::from_le_bytes(*pfn) as u64 * PAGE;
                        if !mem.contains(addr, PAGE) {
                            continue;
                        }
                        if index == INFLATE { self.inflated(mem, addr) } else { self.deflated(addr) }
                    }
                }
                REPORTING => {
                    // Each buffer is a run of free guest memory.
                    for d in &chain.descriptors {
                        self.discard(mem, d.addr, d.len as u64);
                    }
                }
                _ => {}
            }
            queue.add_used(mem, chain.head, 0)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.partial.clear();
        self.control.actual.store(0, Ordering::Release);
    }

    fn save(&self, w: &mut StateWriter) {
        w.u32(self.control.actual.load(Ordering::Acquire));
    }

    fn restore(&mut self, r: &mut StateReader, _mem: &GuestMemory) -> Result<()> {
        // Pages that were in the balloon are zeros in the saved RAM, so nothing else to do.
        self.control.actual.store(r.u32()?, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};
    use crate::layout::RAM_BASE;

    #[test]
    fn the_host_sets_the_target_and_the_guest_reports_what_it_holds() {
        let control = BalloonControl::new();
        let mut b = Balloon::new(control.clone());
        let full = 1 << 30;
        control.set_guest_memory(full, 768 << 20);
        let mut config = [0u8; 8];
        b.read_config(0, &mut config);
        assert_eq!(u32::from_le_bytes(config[..4].try_into().unwrap()), (256 << 20) / 4096, "num_pages");
        assert_eq!(control.guest_memory(full), 768 << 20);
        b.write_config(4, &1000u32.to_le_bytes());
        assert_eq!(control.ballooned(), 1000 * 4096);
        control.set_guest_memory(full, full * 2);
        assert_eq!(control.guest_memory(full), full, "never more than all of it");
    }

    #[test]
    fn inflated_and_reported_memory_goes_back_whole_host_pages_at_a_time() {
        let control = BalloonControl::new();
        let mut b = Balloon::new(control.clone());
        let mut d = Driver::new(&b);
        let host = page_size();
        let pieces = host / PAGE;
        // A host page well clear of the driver's queue and buffers, filled with a pattern.
        let page_addr = RAM_BASE + (8 << 20);
        d.mem.write(page_addr, &vec![0xab; host as usize]).unwrap();

        // Inflate all but one of its 4 KiB pieces: nothing can go back yet (on 16 KiB pages).
        let list = QUEUE + 0x10000;
        let pfns: Vec<u8> =
            (0..pieces).map(|i| ((page_addr + i * PAGE) / PAGE) as u32).flat_map(|p| p.to_le_bytes()).collect();
        let held = (pieces as usize - 1) * 4;
        d.mem.write(list, &pfns[..held.max(4)]).unwrap();
        if pieces > 1 {
            d.push(&[(list, held as u32, false)]);
            assert!(b.process_queue(INFLATE, &mut d.queue, &d.mem).unwrap());
            assert_eq!(control.returned(), 0, "not a whole host page yet");
            // The last piece completes it.
            d.mem.write(list, &pfns[held..]).unwrap();
            d.push(&[(list, 4, false)]);
        } else {
            d.push(&[(list, 4, false)]);
        }
        assert!(b.process_queue(INFLATE, &mut d.queue, &d.mem).unwrap());
        assert_eq!(control.returned(), host);
        assert!(b.partial.is_empty());

        // A reported run of free memory goes back as whole host pages within it.
        let mut r = Driver::new(&b);
        let run = RAM_BASE + (10 << 20);
        r.push(&[(run + 512, (4 * host) as u32, true)]);
        assert!(b.process_queue(REPORTING, &mut r.queue, &r.mem).unwrap());
        assert_eq!(control.returned(), host + 3 * host, "the run's three whole host pages");
        assert_eq!(r.used(), vec![(0, 0)]);
    }

    #[test]
    fn deflating_forgets_pieces_waiting_for_the_rest_of_their_host_page() {
        let control = BalloonControl::new();
        let mut b = Balloon::new(control);
        let d = Driver::new(&b);
        let addr = RAM_BASE + (8 << 20);
        b.inflated(&d.mem, addr);
        if page_size() > PAGE {
            assert_eq!(b.partial.len(), 1);
        }
        b.deflated(addr);
        assert!(b.partial.is_empty());
    }
}
