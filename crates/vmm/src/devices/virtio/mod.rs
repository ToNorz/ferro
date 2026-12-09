//! virtio 1.x devices over the MMIO transport.
//!
//! A virtio device talks to its driver through virtqueues in guest memory (`queue`). The
//! transport (`mmio`) is the register block the driver uses to find the device, agree on
//! features, set up the queues and say when it has queued work. The devices themselves
//! (`block`, `net`, `rng`) only see queues of descriptor chains and their own config space.
//!
//! Requests are handled synchronously, on the vCPU thread whose write to `QueueNotify`
//! announced them. The exception is network frames for the guest, which arrive on the
//! network backend's thread and are handled there (see `net`).

pub mod block;
pub mod mmio;
pub mod net;
pub mod queue;
pub mod rng;

pub use mmio::MmioTransport;
pub use queue::{ChainReader, ChainWriter, DescriptorChain, Queue};

use crate::Result;
use crate::memory::GuestMemory;

/// Device type IDs, from the virtio specification.
pub mod device_type {
    /// virtio-net.
    pub const NET: u32 = 1;
    /// virtio-blk.
    pub const BLOCK: u32 = 2;
    /// virtio-rng (entropy source).
    pub const RNG: u32 = 4;
}

/// Feature bits every device shares (bits 24 and up).
pub mod feature {
    /// Descriptors may point at tables of further descriptors.
    pub const RING_INDIRECT_DESC: u64 = 1 << 28;
    /// The device follows virtio 1.0 or later, not the legacy interface.
    pub const VERSION_1: u64 = 1 << 32;
}

/// A virtio device, as the transport sees it.
pub trait VirtioDevice: Send {
    /// Its device type ID (`device_type`).
    fn device_type(&self) -> u32;

    /// Its device-specific feature bits. The transport adds the ones every device has.
    fn features(&self) -> u64;

    /// The largest size each of its queues can have. The number of entries is the number of
    /// queues.
    fn queue_max_sizes(&self) -> &[u16];

    /// Read from its configuration space.
    fn read_config(&self, offset: u64, data: &mut [u8]);

    /// Write to its configuration space. Most devices' config is read-only.
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    /// The driver says queue `index` has new buffers. Take them, handle them and return
    /// them to the used ring. Returns whether any were returned, so the driver should be
    /// interrupted. An error means the driver broke the protocol.
    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool>;

    /// The driver reset the device: forget any state that came from it.
    fn reset(&mut self) {}
}

/// Serve a config space read from `config`'s bytes; reads past its end return zeros.
pub(crate) fn read_config_bytes(config: &[u8], offset: u64, data: &mut [u8]) {
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = usize::try_from(offset).ok().and_then(|o| config.get(o + i)).copied().unwrap_or(0);
    }
}

#[cfg(test)]
pub(crate) mod tests;
