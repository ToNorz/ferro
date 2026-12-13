//! virtio 1.x devices over the MMIO transport.
//!
//! A virtio device talks to its driver through virtqueues in guest memory (`queue`). The
//! transport (`mmio`) is the register block the driver uses to find the device, agree on
//! features, set up the queues and say when it has queued work. The devices themselves
//! (`balloon`, `block`, `console`, `fs`, `gpu`, `input`, `net`, `rng`, `sound`) only see queues of descriptor chains and their own config space.
//!
//! Requests are handled synchronously, on the vCPU thread whose write to `QueueNotify`
//! announced them. The exception is network frames for the guest, which arrive on the
//! network backend's thread and are handled there (see `net`).

pub mod balloon;
pub mod block;
pub mod console;
pub mod fs;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
pub mod queue;
pub mod rng;
pub mod sound;

pub use mmio::MmioTransport;
pub use queue::{ChainReader, ChainWriter, DescriptorChain, Queue};

use std::sync::{Arc, Mutex, Weak};

use crate::Result;
use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};

/// Device type IDs, from the virtio specification.
pub mod device_type {
    /// virtio-net.
    pub const NET: u32 = 1;
    /// virtio-blk.
    pub const BLOCK: u32 = 2;
    /// virtio-console.
    pub const CONSOLE: u32 = 3;
    /// virtio-rng (entropy source).
    pub const RNG: u32 = 4;
    /// virtio-balloon (the traditional memory balloon).
    pub const BALLOON: u32 = 5;
    /// virtio-gpu.
    pub const GPU: u32 = 16;
    /// virtio-input.
    pub const INPUT: u32 = 18;
    /// virtio-snd.
    pub const SOUND: u32 = 25;
    /// virtio-fs.
    pub const FS: u32 = 26;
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

    /// The host changed something the device reports in its config space (through a
    /// [`DeviceWaker`]). Update it; the transport then tells the driver.
    fn config_changed(&mut self) {}

    /// Save the device's own state, for suspend.
    fn save(&self, _w: &mut StateWriter) {}

    /// Put back what [`VirtioDevice::save`] wrote.
    fn restore(&mut self, _r: &mut StateReader, _mem: &GuestMemory) -> Result<()> {
        Ok(())
    }
}

/// Work a [`DeviceWaker`] asks of a transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Queue(u32),
    ConfigChanged,
}

impl Work {
    fn run(self, transport: &Mutex<MmioTransport>) {
        let mut t = transport.lock().expect("virtio transport lock poisoned");
        match self {
            Work::Queue(index) => t.process_queue(index),
            Work::ConfigChanged => t.config_changed(),
        }
    }
}

/// Holds back the work threads outside the vCPUs ask of devices (through
/// [`DeviceWaker`]s) while the VM isn't running: before it starts, which after a restore is
/// before its RAM is back, and while it's paused, so a save sees devices and RAM hold
/// still. The work is done when the gate opens. One per machine; it starts closed.
#[derive(Default)]
pub(crate) struct WorkGate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    open: bool,
    deferred: Vec<(Weak<Mutex<MmioTransport>>, Work)>,
    /// Other device work held back, such as the USB controller looking at new input.
    jobs: Vec<GateJob>,
}

/// Device work that isn't a virtio queue's, run through a [`WorkGate`] with
/// [`WorkGate::run_job`].
pub(crate) type GateJob = Arc<dyn Fn() + Send + Sync>;

impl WorkGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().expect("work gate lock poisoned")
    }

    /// Let work through, starting with what was held back.
    pub(crate) fn open(&self) {
        let mut s = self.lock();
        s.open = true;
        for (transport, work) in std::mem::take(&mut s.deferred) {
            if let Some(t) = transport.upgrade() {
                work.run(&t);
            }
        }
        for job in std::mem::take(&mut s.jobs) {
            job();
        }
    }

    /// Run `job` now, or when the gate opens (once, however often it was asked for). The
    /// gate's lock is held while it runs, as for queue work.
    pub(crate) fn run_job(&self, job: &GateJob) {
        let mut s = self.lock();
        if s.open {
            job();
        } else if !s.jobs.iter().any(|j| Arc::ptr_eq(j, job)) {
            s.jobs.push(job.clone());
        }
    }

    /// Hold work back. Returns once any work in progress is done.
    pub(crate) fn close(&self) {
        self.lock().open = false;
    }

    /// Do `work` on `transport` now, or when the gate opens. The gate's lock is held
    /// throughout, so closing it waits for work in progress.
    fn run(&self, transport: &Arc<Mutex<MmioTransport>>, work: Work) {
        let mut s = self.lock();
        if s.open {
            work.run(transport);
        } else if !s.deferred.iter().any(|(t, w)| *w == work && t.ptr_eq(&Arc::downgrade(transport))) {
            s.deferred.push((Arc::downgrade(transport), work));
        }
    }
}

/// Lets something outside a device, on another thread, make its transport act: process a
/// queue (such as received frames or input events that are waiting) or report a config
/// change. Attached to the transport when the VM is built; does nothing before that or
/// after the VM is gone, and can be attached again to the next VM's transport. While the VM
/// isn't running, the work waits (see [`WorkGate`]).
#[derive(Clone, Default)]
pub struct DeviceWaker {
    #[allow(clippy::type_complexity)]
    target: Arc<Mutex<Option<(Weak<Mutex<MmioTransport>>, Arc<WorkGate>)>>>,
}

impl DeviceWaker {
    pub(crate) fn attach(&self, transport: &Arc<Mutex<MmioTransport>>, gate: Arc<WorkGate>) {
        *self.target.lock().expect("device waker lock poisoned") = Some((Arc::downgrade(transport), gate));
    }

    fn run(&self, work: Work) {
        let target = self.target.lock().expect("device waker lock poisoned").clone();
        if let Some((transport, gate)) = target
            && let Some(t) = transport.upgrade()
        {
            gate.run(&t, work);
        }
    }

    /// Process queue `index` now.
    pub fn process_queue(&self, index: u32) {
        self.run(Work::Queue(index));
    }

    /// Tell the device and its driver that its config changed.
    pub fn config_changed(&self) {
        self.run(Work::ConfigChanged);
    }
}

/// A device's own thread for processing some of its queues outside the vCPU that touched
/// it: when work arrives on a backend's thread that mustn't wait on the device (Core Audio's
/// callbacks), or when handling one queue makes work for another (a request on a control
/// queue whose reply goes on another queue). [`QueueWorker::poke`] only flags the work;
/// the thread processes the queues through the device's [`DeviceWaker`].
pub(crate) struct QueueWorker {
    /// (work flagged, device gone).
    state: Mutex<(bool, bool)>,
    cv: std::sync::Condvar,
    waker: DeviceWaker,
    queues: Vec<u32>,
}

impl QueueWorker {
    /// Start a thread called `name` that processes `queues` whenever poked. It stops on
    /// [`QueueWorker::close`], which the device calls when it's dropped.
    pub(crate) fn spawn(name: &str, queues: Vec<u32>) -> Result<Arc<QueueWorker>> {
        let worker = Arc::new(QueueWorker {
            state: Mutex::new((false, false)),
            cv: std::sync::Condvar::new(),
            waker: DeviceWaker::default(),
            queues,
        });
        let w = worker.clone();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || w.run())
            .map_err(|source| crate::Error::Os { context: "starting a device's thread", source })?;
        Ok(worker)
    }

    /// What to attach to the device's transport.
    pub(crate) fn waker(&self) -> DeviceWaker {
        self.waker.clone()
    }

    /// Have the thread process the queues soon. Never blocks on the device.
    pub(crate) fn poke(&self) {
        self.state.lock().expect("queue worker lock poisoned").0 = true;
        self.cv.notify_one();
    }

    /// Stop the thread.
    pub(crate) fn close(&self) {
        self.state.lock().expect("queue worker lock poisoned").1 = true;
        self.cv.notify_one();
    }

    fn run(&self) {
        loop {
            {
                let mut s = self.state.lock().expect("queue worker lock poisoned");
                while !s.0 && !s.1 {
                    s = self.cv.wait(s).expect("queue worker lock poisoned");
                }
                if s.1 {
                    return;
                }
                s.0 = false;
            }
            for &index in &self.queues {
                self.waker.process_queue(index);
            }
        }
    }
}

/// Serve a config space read from `config`'s bytes; reads past its end return zeros.
pub(crate) fn read_config_bytes(config: &[u8], offset: u64, data: &mut [u8]) {
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = usize::try_from(offset).ok().and_then(|o| config.get(o + i)).copied().unwrap_or(0);
    }
}

#[cfg(test)]
pub(crate) mod tests;
