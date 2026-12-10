//! Core Audio: streams on the Mac's default output and input devices, through AudioToolbox's
//! audio queues.
//!
//! An audio queue suits virtio-snd's model: playback is a queue of buffers the host plays in
//! order and hands back once played, and recording hands over buffers as they fill. Each
//! stream's queue runs its callbacks on its own internal thread (no run loop is given). The
//! callbacks touch only the stream's shared counters and the card's [`Notify`], never the
//! device, so stopping or disposing of a queue from a vCPU thread can't deadlock with them.
//! Audio queues convert the guest's rate and format to the device's themselves.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{AudioBackend, Direction, HostStream, Notify, PcmParams, SampleFormat};
use crate::{Error, Result};

#[allow(non_upper_case_globals)]
mod ffi {
    use std::ffi::c_void;

    pub type OSStatus = i32;
    pub type AudioQueueRef = *mut c_void;
    pub type AudioQueueBufferRef = *mut AudioQueueBuffer;

    #[repr(C)]
    pub struct AudioStreamBasicDescription {
        pub sample_rate: f64,
        pub format_id: u32,
        pub format_flags: u32,
        pub bytes_per_packet: u32,
        pub frames_per_packet: u32,
        pub bytes_per_frame: u32,
        pub channels_per_frame: u32,
        pub bits_per_channel: u32,
        pub reserved: u32,
    }

    #[repr(C)]
    pub struct AudioQueueBuffer {
        pub capacity: u32,
        pub data: *mut c_void,
        pub size: u32,
        pub user_data: *mut c_void,
        pub packet_description_capacity: u32,
        pub packet_descriptions: *mut c_void,
        pub packet_description_count: u32,
    }

    /// `'lpcm'`.
    pub const kAudioFormatLinearPCM: u32 = u32::from_be_bytes(*b"lpcm");
    pub const kAudioFormatFlagIsFloat: u32 = 1 << 0;
    pub const kAudioFormatFlagIsSignedInteger: u32 = 1 << 2;
    pub const kAudioFormatFlagIsPacked: u32 = 1 << 3;

    pub type OutputCallback = extern "C" fn(*mut c_void, AudioQueueRef, AudioQueueBufferRef);
    pub type InputCallback =
        extern "C" fn(*mut c_void, AudioQueueRef, AudioQueueBufferRef, *const c_void, u32, *const c_void);

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        pub fn AudioQueueNewOutput(
            format: *const AudioStreamBasicDescription,
            callback: OutputCallback,
            user_data: *mut c_void,
            run_loop: *const c_void,
            run_loop_mode: *const c_void,
            flags: u32,
            out_queue: *mut AudioQueueRef,
        ) -> OSStatus;
        pub fn AudioQueueNewInput(
            format: *const AudioStreamBasicDescription,
            callback: InputCallback,
            user_data: *mut c_void,
            run_loop: *const c_void,
            run_loop_mode: *const c_void,
            flags: u32,
            out_queue: *mut AudioQueueRef,
        ) -> OSStatus;
        pub fn AudioQueueAllocateBuffer(queue: AudioQueueRef, size: u32, out: *mut AudioQueueBufferRef) -> OSStatus;
        pub fn AudioQueueEnqueueBuffer(
            queue: AudioQueueRef,
            buffer: AudioQueueBufferRef,
            packet_descriptions: u32,
            descriptions: *const c_void,
        ) -> OSStatus;
        pub fn AudioQueueStart(queue: AudioQueueRef, start_time: *const c_void) -> OSStatus;
        pub fn AudioQueuePause(queue: AudioQueueRef) -> OSStatus;
        pub fn AudioQueueDispose(queue: AudioQueueRef, immediate: u8) -> OSStatus;
    }
}

use ffi::*;

/// Recording buffers kept queued on the input device.
const INPUT_BUFFERS: usize = 4;

/// The Mac's default output and input devices.
#[derive(Clone, Copy, Debug, Default)]
pub struct CoreAudio;

impl AudioBackend for CoreAudio {
    fn open(&self, params: &PcmParams, notify: Notify) -> Result<Box<dyn HostStream>> {
        Ok(Box::new(QueueStream::open(params, notify)?))
    }
}

/// An audio queue buffer, which only its queue's callbacks and the stream use.
struct Buffer(AudioQueueBufferRef);

// SAFETY: a buffer is owned by one queue and handed between the stream and the queue's
// callback thread under a mutex; AudioToolbox allows its use from any thread.
unsafe impl Send for Buffer {}

/// What a stream shares with its queue's callbacks.
struct Shared {
    /// Playback: bytes the device has played.
    played: AtomicU64,
    /// Playback: buffers the device has finished with.
    free: Mutex<Vec<Buffer>>,
    /// Recording: captured bytes the guest hasn't taken.
    captured: Mutex<VecDeque<u8>>,
    /// Recording: the most captured bytes kept; older ones are dropped.
    captured_max: usize,
    frame_bytes: usize,
    notify: Notify,
}

struct QueueStream {
    queue: AudioQueueRef,
    /// The callbacks' `user_data`: an `Arc<Shared>` turned into a pointer, given back when
    /// the queue is gone.
    shared: *const Shared,
    /// Each playback buffer's size: a period, in whole frames.
    buffer_bytes: u32,
}

// SAFETY: AudioToolbox allows a queue to be used from any thread, and `Shared` is `Sync`.
unsafe impl Send for QueueStream {}

fn check(call: &str, status: OSStatus) -> Result<()> {
    if status == 0 {
        return Ok(());
    }
    let code = status.to_be_bytes();
    let detail = if code.iter().all(|b| b.is_ascii_graphic()) {
        format!("'{}'", String::from_utf8_lossy(&code))
    } else {
        status.to_string()
    };
    Err(Error::Audio(format!("{call} failed: {detail}")))
}

fn description(p: &PcmParams) -> AudioStreamBasicDescription {
    let flags = match p.format {
        SampleFormat::S16 | SampleFormat::S32 => kAudioFormatFlagIsSignedInteger,
        SampleFormat::F32 => kAudioFormatFlagIsFloat,
    } | kAudioFormatFlagIsPacked;
    AudioStreamBasicDescription {
        sample_rate: p.rate as f64,
        format_id: kAudioFormatLinearPCM,
        format_flags: flags,
        bytes_per_packet: p.frame_bytes(),
        frames_per_packet: 1,
        bytes_per_frame: p.frame_bytes(),
        channels_per_frame: p.channels as u32,
        bits_per_channel: p.format.bytes() * 8,
        reserved: 0,
    }
}

/// Run a callback body, never letting a panic unwind into AudioToolbox.
fn guarded(f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        log::error!("Core Audio: a stream callback panicked");
    }
}

extern "C" fn played(user_data: *mut c_void, _queue: AudioQueueRef, buffer: AudioQueueBufferRef) {
    guarded(|| {
        // SAFETY: `user_data` is the stream's `Shared`, alive until the queue is disposed of,
        // and `buffer` is one of the queue's buffers, which it has finished with.
        let (shared, bytes) = unsafe { (&*(user_data as *const Shared), (*buffer).user_data as u64) };
        shared.played.fetch_add(bytes, Ordering::Release);
        shared.free.lock().expect("Core Audio lock poisoned").push(Buffer(buffer));
        (shared.notify)();
    });
}

extern "C" fn captured(
    user_data: *mut c_void,
    queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
    _start: *const c_void,
    _packets: u32,
    _descriptions: *const c_void,
) {
    guarded(|| {
        // SAFETY: as in `played`; the buffer holds `size` captured bytes.
        let (shared, data) = unsafe {
            let b = &*buffer;
            (&*(user_data as *const Shared), std::slice::from_raw_parts(b.data as *const u8, b.size as usize))
        };
        {
            let mut c = shared.captured.lock().expect("Core Audio lock poisoned");
            c.extend(data);
            if c.len() > shared.captured_max {
                // Drop the oldest whole frames: the guest isn't keeping up.
                let excess = (c.len() - shared.captured_max).next_multiple_of(shared.frame_bytes).min(c.len());
                c.drain(..excess);
            }
        }
        // SAFETY: the buffer goes back to the queue that gave it; failure (the queue is being
        // disposed of) is harmless.
        unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) };
        (shared.notify)();
    });
}

impl QueueStream {
    fn open(p: &PcmParams, notify: Notify) -> Result<QueueStream> {
        let frame = p.frame_bytes().max(1);
        let buffer_bytes = p.period_bytes.next_multiple_of(frame).max(frame);
        let shared = Arc::new(Shared {
            played: AtomicU64::new(0),
            free: Mutex::new(Vec::new()),
            captured: Mutex::new(VecDeque::new()),
            captured_max: (p.buffer_bytes as usize * 2).max(64 << 10).next_multiple_of(frame as usize),
            frame_bytes: frame as usize,
            notify,
        });
        let user_data = Arc::into_raw(shared) as *mut c_void;
        let asbd = description(p);
        let mut queue = ptr::null_mut();
        // SAFETY: the description and out pointer are valid for the call; the callbacks get
        // `user_data`, which stays alive until after the queue is disposed of (or is
        // reclaimed below if no queue was made).
        let status = unsafe {
            match p.direction {
                Direction::Output => {
                    AudioQueueNewOutput(&asbd, played, user_data, ptr::null(), ptr::null(), 0, &mut queue)
                }
                Direction::Input => {
                    AudioQueueNewInput(&asbd, captured, user_data, ptr::null(), ptr::null(), 0, &mut queue)
                }
            }
        };
        if let Err(e) = check("AudioQueueNew", status) {
            // SAFETY: no queue holds `user_data`; this takes back the `Arc` made above.
            drop(unsafe { Arc::from_raw(user_data as *const Shared) });
            return Err(e);
        }
        let stream = QueueStream { queue, shared: user_data as *const Shared, buffer_bytes };
        if p.direction == Direction::Input {
            for _ in 0..INPUT_BUFFERS {
                let buffer = stream.allocate()?;
                // SAFETY: a fresh buffer of this queue.
                check("AudioQueueEnqueueBuffer", unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) })?;
            }
        }
        Ok(stream)
    }

    fn shared(&self) -> &Shared {
        // SAFETY: `shared` stays alive as long as the stream.
        unsafe { &*self.shared }
    }

    fn allocate(&self) -> Result<AudioQueueBufferRef> {
        let mut buffer = ptr::null_mut();
        // SAFETY: a live queue and a valid out pointer.
        check("AudioQueueAllocateBuffer", unsafe {
            AudioQueueAllocateBuffer(self.queue, self.buffer_bytes, &mut buffer)
        })?;
        Ok(buffer)
    }
}

impl HostStream for QueueStream {
    fn start(&mut self) -> Result<()> {
        // SAFETY: a live queue.
        check("AudioQueueStart", unsafe { AudioQueueStart(self.queue, ptr::null()) })
    }

    fn stop(&mut self) {
        // SAFETY: a live queue. Pausing keeps the buffers queued for the next start.
        if let Err(e) = check("AudioQueuePause", unsafe { AudioQueuePause(self.queue) }) {
            log::warn!("Core Audio: {e}");
        }
    }

    fn write(&mut self, data: &[u8]) {
        let frame = self.shared().frame_bytes;
        for chunk in data.chunks(self.buffer_bytes as usize) {
            let reused = self.shared().free.lock().expect("Core Audio lock poisoned").pop();
            let buffer = match reused.map(|b| Ok(b.0)).unwrap_or_else(|| self.allocate()) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!("Core Audio: {e}; dropping {} bytes", chunk.len());
                    self.shared().played.fetch_add(chunk.len() as u64, Ordering::Release);
                    continue;
                }
            };
            // A partial frame at the end is padded with silence; only the guest's bytes
            // count as played.
            let padded = chunk.len().next_multiple_of(frame);
            // SAFETY: the buffer is ours until enqueued, and holds `buffer_bytes`, a whole
            // number of frames no smaller than `padded`.
            let status = unsafe {
                let b = &mut *buffer;
                let dst = std::slice::from_raw_parts_mut(b.data as *mut u8, padded);
                dst[..chunk.len()].copy_from_slice(chunk);
                dst[chunk.len()..].fill(0);
                b.size = padded as u32;
                b.user_data = chunk.len() as *mut c_void;
                AudioQueueEnqueueBuffer(self.queue, buffer, 0, ptr::null())
            };
            if let Err(e) = check("AudioQueueEnqueueBuffer", status) {
                log::warn!("Core Audio: {e}; dropping {} bytes", chunk.len());
                let shared = self.shared();
                shared.played.fetch_add(chunk.len() as u64, Ordering::Release);
                shared.free.lock().expect("Core Audio lock poisoned").push(Buffer(buffer));
            }
        }
    }

    fn played(&self) -> u64 {
        self.shared().played.load(Ordering::Acquire)
    }

    fn read(&mut self, buf: &mut [u8]) -> bool {
        let mut c = self.shared().captured.lock().expect("Core Audio lock poisoned");
        let n = buf.len();
        if c.len() < n {
            return false;
        }
        for (dst, src) in buf.iter_mut().zip(c.drain(..n)) {
            *dst = src;
        }
        true
    }
}

impl Drop for QueueStream {
    fn drop(&mut self) {
        // SAFETY: disposing of the queue immediately waits out any callback in progress and
        // frees its buffers; after that nothing refers to `shared`, whose `Arc` this takes back.
        unsafe {
            AudioQueueDispose(self.queue, 1);
            drop(Arc::from_raw(self.shared));
        }
    }
}
