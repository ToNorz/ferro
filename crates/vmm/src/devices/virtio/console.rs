//! virtio-console with the multiport feature: one named port, whose bytes go to and come
//! from a [`PortBackend`], such as the SPICE agent's clipboard (`crate::clipboard`).
//!
//! Linux shows a named port as `/dev/virtio-ports/<name>`. The device and driver set it up
//! over a pair of control queues: the driver says it's ready, the device adds the port, the
//! driver says the port is ready, and the device names it and says the host end is
//! connected. After that the driver says when a program in the guest opens or closes the
//! port, and data flows on the port's own pair of queues.
//!
//! Replies on the control queue, and bytes the backend has for the guest, are delivered by
//! the device's worker thread (a queue's handler can only return buffers on its own queue).

use std::collections::VecDeque;
use std::sync::Arc;

use super::queue::Queue;
use super::{DeviceWaker, QueueWorker, VirtioDevice, device_type};
use crate::Result;
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};

/// Port 0's receive queue (host to guest).
pub const PORT_RX: usize = 0;
/// Port 0's transmit queue (guest to host).
pub const PORT_TX: usize = 1;
/// The control receive queue (device to driver).
pub const CONTROL_RX: usize = 2;
/// The control transmit queue (driver to device).
pub const CONTROL_TX: usize = 3;

const QUEUE_SIZES: [u16; 4] = [128, 128, 32, 32];

/// `VIRTIO_CONSOLE_F_MULTIPORT`.
const F_MULTIPORT: u64 = 1 << 1;

/// Control events (`virtio_console.h`).
mod event {
    pub const DEVICE_READY: u16 = 0;
    pub const DEVICE_ADD: u16 = 1;
    pub const PORT_READY: u16 = 3;
    pub const PORT_OPEN: u16 = 6;
    pub const PORT_NAME: u16 = 7;
}

/// The port's ID.
const PORT: u32 = 0;
/// Size of a control message: port ID, event, value.
const CONTROL_SIZE: usize = 8;
/// The most bytes taken from the guest per transfer.
const MAX_TRANSFER: usize = 64 << 10;

/// What's at the host end of a port.
pub trait PortBackend: Send + Sync {
    /// The port's name, such as `com.redhat.spice.0`.
    fn name(&self) -> &str;

    /// The port was just built, for a guest that hasn't used it yet: forget any guest
    /// state. `wake` makes the device deliver what [`PortBackend::take`] has; call it
    /// (from any thread, never while holding a lock `take` needs) when there's more.
    fn attach(&self, wake: Box<dyn Fn() + Send + Sync>);

    /// A program in the guest opened (`true`) or closed the port.
    fn opened(&self, open: bool);

    /// Bytes the guest wrote.
    fn received(&self, data: &[u8]);

    /// Whether there are bytes for the guest.
    fn pending(&self) -> bool;

    /// Take up to `max` bytes for the guest.
    fn take(&self, max: usize) -> Vec<u8>;

    /// Save the backend's state for the guest, for suspend.
    fn save(&self, w: &mut StateWriter);

    /// Put back what [`PortBackend::save`] wrote.
    fn restore(&self, r: &mut StateReader) -> Result<()>;
}

/// A virtio console with one named port.
pub struct Console {
    backend: Arc<dyn PortBackend>,
    /// Control messages waiting for the driver's buffers.
    control_out: VecDeque<Vec<u8>>,
    /// Whether a program in the guest has the port open.
    guest_open: bool,
    worker: Arc<QueueWorker>,
}

impl Console {
    /// A console whose one port is served by `backend`.
    pub fn new(backend: Arc<dyn PortBackend>) -> Result<Console> {
        let worker = QueueWorker::spawn("virtio-console", vec![CONTROL_RX as u32, PORT_RX as u32])?;
        let w = worker.clone();
        backend.attach(Box::new(move || w.poke()));
        Ok(Console { backend, control_out: VecDeque::new(), guest_open: false, worker })
    }

    /// What to attach to the console's transport.
    pub fn waker(&self) -> DeviceWaker {
        self.worker.waker()
    }

    fn send_control(&mut self, event: u16, value: u16, extra: &[u8]) {
        let mut msg = Vec::with_capacity(CONTROL_SIZE + extra.len());
        msg.extend_from_slice(&PORT.to_le_bytes());
        msg.extend_from_slice(&event.to_le_bytes());
        msg.extend_from_slice(&value.to_le_bytes());
        msg.extend_from_slice(extra);
        self.control_out.push_back(msg);
    }

    fn control(&mut self, msg: &[u8; CONTROL_SIZE]) {
        let id = u32::from_le_bytes(msg[0..4].try_into().unwrap());
        let event = u16::from_le_bytes(msg[4..6].try_into().unwrap());
        let value = u16::from_le_bytes(msg[6..8].try_into().unwrap());
        match event {
            event::DEVICE_READY if value == 1 => self.send_control(event::DEVICE_ADD, 0, &[]),
            event::PORT_READY if id == PORT && value == 1 => {
                let name = self.backend.name().as_bytes().to_vec();
                self.send_control(event::PORT_NAME, 1, &name);
                // The host end is always connected.
                self.send_control(event::PORT_OPEN, 1, &[]);
            }
            event::PORT_OPEN if id == PORT => {
                self.guest_open = value == 1;
                self.backend.opened(self.guest_open);
            }
            _ => log::debug!("virtio-console: control event {event} for port {id}, value {value}, ignored"),
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.worker.close();
    }
}

impl VirtioDevice for Console {
    fn device_type(&self) -> u32 {
        device_type::CONSOLE
    }

    fn features(&self) -> u64 {
        F_MULTIPORT
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Columns and rows (unused), the number of ports, emergency write (unused).
        let mut config = [0u8; 12];
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        super::read_config_bytes(&config, offset, data);
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        match index {
            CONTROL_TX => {
                while let Some(chain) = queue.pop(mem)? {
                    let mut reader = chain.reader(mem);
                    let mut msg = [0; CONTROL_SIZE];
                    if reader.remaining() >= CONTROL_SIZE {
                        reader.read_exact(&mut msg)?;
                        self.control(&msg);
                    }
                    queue.add_used(mem, chain.head, 0)?;
                    used = true;
                }
                self.worker.poke();
            }
            CONTROL_RX => {
                while !self.control_out.is_empty() {
                    let Some(chain) = queue.pop(mem)? else { break };
                    let msg = self.control_out.pop_front().expect("checked above");
                    let mut writer = chain.writer(mem);
                    let n = msg.len().min(writer.remaining());
                    writer.write_all(&msg[..n])?;
                    queue.add_used(mem, chain.head, n as u32)?;
                    used = true;
                }
            }
            PORT_TX => {
                while let Some(chain) = queue.pop(mem)? {
                    let mut reader = chain.reader(mem);
                    let mut data = vec![0; reader.remaining().min(MAX_TRANSFER)];
                    reader.read_exact(&mut data)?;
                    self.backend.received(&data);
                    queue.add_used(mem, chain.head, 0)?;
                    used = true;
                }
                // The backend may have answered.
                self.worker.poke();
            }
            PORT_RX => {
                while self.guest_open && self.backend.pending() {
                    let Some(chain) = queue.pop(mem)? else { break };
                    let mut writer = chain.writer(mem);
                    let data = self.backend.take(writer.remaining());
                    writer.write_all(&data)?;
                    queue.add_used(mem, chain.head, data.len() as u32)?;
                    used = true;
                }
            }
            _ => {}
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.control_out.clear();
        if self.guest_open {
            self.guest_open = false;
            self.backend.opened(false);
        }
    }

    fn save(&self, w: &mut StateWriter) {
        w.bool(self.guest_open);
        w.u64(self.control_out.len() as u64);
        for msg in &self.control_out {
            w.bytes(msg);
        }
        self.backend.save(w);
    }

    fn restore(&mut self, r: &mut StateReader, _mem: &GuestMemory) -> Result<()> {
        self.guest_open = r.bool()?;
        self.control_out.clear();
        for _ in 0..r.count(8)? {
            let msg = r.bytes()?;
            if msg.len() < CONTROL_SIZE {
                return Err(snapshot::bad("a saved console control message is too short"));
            }
            self.control_out.push_back(msg.to_vec());
        }
        self.backend.restore(r)?;
        self.worker.poke();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
