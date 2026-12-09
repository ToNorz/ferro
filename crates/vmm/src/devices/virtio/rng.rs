//! virtio-rng: fills the guest's buffers with random bytes from the host.

use super::queue::Queue;
use super::{VirtioDevice, device_type};
use crate::Result;
use crate::entropy;
use crate::memory::GuestMemory;

/// Entries in the device's one queue.
const QUEUE_SIZE: u16 = 64;
/// The most bytes handed out per request. Linux asks for small amounts at a time anyway.
const MAX_REQUEST: usize = 64 * 1024;

/// A virtio entropy device.
#[derive(Default)]
pub struct Rng;

impl VirtioDevice for Rng {
    fn device_type(&self) -> u32 {
        device_type::RNG
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE]
    }

    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn process_queue(&mut self, _index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut writer = chain.writer(mem);
            let mut bytes = vec![0; writer.remaining().min(MAX_REQUEST)];
            entropy::fill(&mut bytes)?;
            writer.write_all(&bytes)?;
            queue.add_used(mem, chain.head, bytes.len() as u32)?;
            used = true;
        }
        Ok(used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};

    #[test]
    fn fills_buffers_with_random_bytes() {
        let mut rng = Rng;
        let mut d = Driver::new(&rng);
        let buf = QUEUE + 0x10000;
        d.push(&[(buf, 32, true), (buf + 32, 32, true)]);
        assert!(rng.process_queue(0, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, 64)]);
        let mut bytes = [0; 64];
        d.mem.read(buf, &mut bytes).unwrap();
        assert!(bytes.iter().any(|&b| b != 0), "64 zero bytes from a random source");
        assert!(!rng.process_queue(0, &mut d.queue, &d.mem).unwrap(), "nothing new to do");
    }
}
