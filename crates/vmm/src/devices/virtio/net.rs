//! virtio-net: an Ethernet card whose frames go to a [`crate::net`] backend.
//!
//! Frames the guest sends (the transmit queue) are handed to the backend on the vCPU thread
//! that announced them. Frames for the guest arrive on the backend's own thread at any time:
//! it queues them in [`NetRx`] and asks the transport to process the receive queue, which
//! copies as many as there are free guest buffers into guest memory and interrupts the
//! driver. Frames that arrive while the guest has no free buffers wait in [`NetRx`].
//!
//! No offloads are offered, so the guest computes its own checksums and sends frames no
//! bigger than its MTU.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use super::queue::Queue;
use super::{VirtioDevice, device_type};
use crate::Result;
use crate::memory::GuestMemory;
use crate::net::FrameSink;

/// The receive queue's index.
pub const RX: usize = 0;
/// The transmit queue's index.
pub const TX: usize = 1;

/// Entries in each queue.
const QUEUE_SIZE: u16 = 256;
/// `struct virtio_net_hdr` as virtio 1.0 lays it out, `num_buffers` included.
pub const HEADER_LEN: usize = 12;
/// The biggest frame the guest may send: a 64 KiB IP packet plus Ethernet and VLAN headers.
/// Without offloads Linux keeps to its MTU, so this is only a sanity limit.
const MAX_TX_FRAME: usize = 65_535 + 18;
/// Frames held for the guest while it has no free receive buffers. Further ones are
/// dropped, as a real card's FIFO would, and TCP sends them again.
const MAX_PENDING_RX: usize = 1024;

/// Feature bits.
mod feature {
    /// The device has a fixed MAC address in its config space.
    pub const MAC: u64 = 1 << 5;
    /// The config space has a link status field.
    pub const STATUS: u64 = 1 << 16;
}

/// `status` in the config space: the link is up.
const LINK_UP: u16 = 1;

/// Frames waiting to be given to the guest. The backend's thread pushes them; the receive
/// queue takes them.
pub struct NetRx {
    frames: Mutex<VecDeque<Vec<u8>>>,
    /// Asks the transport to process the receive queue. Set once the device is on the bus.
    notify: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl NetRx {
    pub(crate) fn new() -> NetRx {
        NetRx { frames: Mutex::new(VecDeque::new()), notify: OnceLock::new() }
    }

    /// Give `frame` (an Ethernet frame, without the virtio header) to the guest.
    pub fn deliver(&self, frame: Vec<u8>) {
        {
            let mut frames = self.frames.lock().expect("net RX lock poisoned");
            if frames.len() >= MAX_PENDING_RX {
                log::debug!("virtio-net: dropping a {}-byte frame; the guest isn't taking any", frame.len());
                return;
            }
            frames.push_back(frame);
        }
        // Not under the frames lock: processing the queue takes it.
        if let Some(notify) = self.notify.get() {
            notify();
        }
    }

    pub(crate) fn set_notify(&self, notify: Box<dyn Fn() + Send + Sync>) {
        if self.notify.set(notify).is_err() {
            log::warn!("virtio-net: receive notifier set twice");
        }
    }

    fn pop(&self) -> Option<Vec<u8>> {
        self.frames.lock().expect("net RX lock poisoned").pop_front()
    }

    fn unpop(&self, frame: Vec<u8>) {
        self.frames.lock().expect("net RX lock poisoned").push_front(frame);
    }

    fn clear(&self) {
        self.frames.lock().expect("net RX lock poisoned").clear();
    }
}

/// A virtio network device.
pub struct Net {
    mac: [u8; 6],
    rx: std::sync::Arc<NetRx>,
    tx: Box<dyn FrameSink>,
}

impl Net {
    /// A card with address `mac` that receives from `rx` and sends to `tx`.
    pub fn new(mac: [u8; 6], rx: std::sync::Arc<NetRx>, tx: Box<dyn FrameSink>) -> Net {
        Net { mac, rx, tx }
    }

    fn receive(&mut self, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(frame) = self.rx.pop() {
            let Some(chain) = queue.pop(mem)? else {
                self.rx.unpop(frame);
                break;
            };
            let mut writer = chain.writer(mem);
            let len = HEADER_LEN + frame.len();
            if writer.remaining() < len {
                log::debug!("virtio-net: a {len}-byte frame doesn't fit a {}-byte buffer", writer.remaining());
                queue.add_used(mem, chain.head, 0)?;
            } else {
                let mut header = [0; HEADER_LEN];
                header[10] = 1; // num_buffers: the frame is in this one buffer.
                writer.write_all(&header)?;
                writer.write_all(&frame)?;
                queue.add_used(mem, chain.head, len as u32)?;
            }
            used = true;
        }
        Ok(used)
    }

    fn transmit(&mut self, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut reader = chain.reader(mem);
            let len = reader.remaining();
            if !(HEADER_LEN..=HEADER_LEN + MAX_TX_FRAME).contains(&len) {
                log::debug!("virtio-net: dropping a {len}-byte transmit buffer");
            } else {
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf)?;
                self.tx.send(&buf[HEADER_LEN..]);
            }
            queue.add_used(mem, chain.head, 0)?;
            used = true;
        }
        Ok(used)
    }
}

impl VirtioDevice for Net {
    fn device_type(&self) -> u32 {
        device_type::NET
    }

    fn features(&self) -> u64 {
        feature::MAC | feature::STATUS
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0; 8];
        config[..6].copy_from_slice(&self.mac);
        config[6..8].copy_from_slice(&LINK_UP.to_le_bytes());
        super::read_config_bytes(&config, offset, data);
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        match index {
            RX => self.receive(queue, mem),
            TX => self.transmit(queue, mem),
            _ => Ok(false),
        }
    }

    fn reset(&mut self) {
        self.rx.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Vec<u8>>>>);

    impl FrameSink for Recorder {
        fn send(&mut self, frame: &[u8]) {
            self.0.lock().unwrap().push(frame.to_vec());
        }
    }

    fn net() -> (Net, Arc<NetRx>, Recorder) {
        let rx = Arc::new(NetRx::new());
        let sent = Recorder::default();
        (Net::new([0x52, 0x54, 0, 1, 2, 3], rx.clone(), Box::new(sent.clone())), rx, sent)
    }

    #[test]
    fn config_has_the_mac_and_link_up() {
        let (net, _, _) = net();
        let mut config = [0; 8];
        net.read_config(0, &mut config);
        assert_eq!(config, [0x52, 0x54, 0, 1, 2, 3, 1, 0]);
        assert_eq!(net.features() & (feature::MAC | feature::STATUS), feature::MAC | feature::STATUS);
    }

    #[test]
    fn transmits_frames_without_the_header() {
        let (mut net, _, sent) = net();
        let mut d = Driver::new(&net);
        let buf = QUEUE + 0x10000;
        d.mem.write(buf, &[0; HEADER_LEN]).unwrap();
        d.mem.write(buf + HEADER_LEN as u64, b"frame!").unwrap();
        d.push(&[(buf, HEADER_LEN as u32, false), (buf + HEADER_LEN as u64, 6, false)]);
        assert!(net.process_queue(TX, &mut d.queue, &d.mem).unwrap());
        assert_eq!(*sent.0.lock().unwrap(), vec![b"frame!".to_vec()]);
        assert_eq!(d.used(), vec![(0, 0)]);
    }

    #[test]
    fn received_frames_wait_for_buffers() {
        let (mut net, rx, _) = net();
        let mut d = Driver::new(&net);
        rx.deliver(b"one".to_vec());
        rx.deliver(b"two".to_vec());
        assert!(!net.process_queue(RX, &mut d.queue, &d.mem).unwrap(), "no buffers yet");

        let buf = QUEUE + 0x10000;
        d.push(&[(buf, 1526, true)]);
        assert!(net.process_queue(RX, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, HEADER_LEN as u32 + 3)]);
        let mut got = [0; HEADER_LEN + 3];
        d.mem.read(buf, &mut got).unwrap();
        assert_eq!(&got[HEADER_LEN..], b"one");
        assert_eq!(got[10], 1, "num_buffers");

        d.push(&[(buf, 1526, true)]);
        assert!(net.process_queue(RX, &mut d.queue, &d.mem).unwrap());
        d.mem.read(buf + HEADER_LEN as u64, &mut got[..3]).unwrap();
        assert_eq!(&got[..3], b"two");
    }

    #[test]
    fn frames_too_big_for_the_buffer_are_dropped() {
        let (mut net, rx, _) = net();
        let mut d = Driver::new(&net);
        rx.deliver(vec![7; 100]);
        d.push(&[(QUEUE + 0x10000, 50, true)]);
        assert!(net.process_queue(RX, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, 0)]);
    }

    #[test]
    fn delivery_notifies_and_reset_forgets() {
        let (mut net, rx, _) = net();
        let count = Arc::new(Mutex::new(0));
        let c = count.clone();
        rx.set_notify(Box::new(move || *c.lock().unwrap() += 1));
        rx.deliver(vec![1]);
        assert_eq!(*count.lock().unwrap(), 1);
        net.reset();
        assert!(rx.pop().is_none());
        for _ in 0..MAX_PENDING_RX + 5 {
            rx.deliver(vec![1]);
        }
        assert_eq!(rx.frames.lock().unwrap().len(), MAX_PENDING_RX);
    }
}
