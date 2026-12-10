//! Audio backends: where the guest's sound card plays to and records from.
//!
//! The card is virtio-snd (`devices::virtio::sound`). For each stream the guest sets up, the
//! card opens a [`HostStream`] on the [`AudioBackend`] with the stream's format. Playback
//! samples are written to it as the guest sends them, and the card returns each buffer to
//! the guest once the host has played it, so the guest's sense of time follows the host's
//! audio clock. Recording works the other way: the host stream collects captured samples and
//! the card hands them to the guest as it asks.
//!
//! Host streams report progress (samples played, or samples captured) through a [`Notify`],
//! called on the backend's own thread. It must not block: the card only flags work for its
//! worker thread there.
//!
//! [`CoreAudio`] plays through and records from the Mac's default devices.

use std::sync::Arc;

use crate::Result;

#[cfg(target_os = "macos")]
mod coreaudio;
#[cfg(target_os = "macos")]
pub use coreaudio::CoreAudio;

/// Which way a stream's samples go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// From the guest to the host's speakers.
    Output,
    /// From the host's microphone to the guest.
    Input,
}

/// Sample formats a stream can use, all little-endian and interleaved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    /// Signed 16-bit integers.
    S16,
    /// Signed 32-bit integers.
    S32,
    /// 32-bit floats.
    F32,
}

impl SampleFormat {
    /// Bytes per sample.
    pub fn bytes(self) -> u32 {
        match self {
            SampleFormat::S16 => 2,
            SampleFormat::S32 | SampleFormat::F32 => 4,
        }
    }
}

/// What a stream carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmParams {
    /// Playback or recording.
    pub direction: Direction,
    /// Sample format.
    pub format: SampleFormat,
    /// Frames per second.
    pub rate: u32,
    /// Channels per frame.
    pub channels: u8,
    /// The guest's period: how many bytes it sends or takes at a time.
    pub period_bytes: u32,
    /// The guest's whole buffer, in bytes: at most this much is in flight.
    pub buffer_bytes: u32,
}

impl PcmParams {
    /// Bytes per frame.
    pub fn frame_bytes(&self) -> u32 {
        self.format.bytes() * self.channels as u32
    }
}

/// Called on a backend thread when a stream has made progress. Must return quickly.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// A place to play or record audio.
pub trait AudioBackend: Send + Sync {
    /// Open a stream with `params`, stopped. It calls `notify` whenever it has played or
    /// captured more.
    fn open(&self, params: &PcmParams, notify: Notify) -> Result<Box<dyn HostStream>>;
}

/// One open stream. Dropping it discards whatever it hasn't played.
pub trait HostStream: Send {
    /// Start, or resume after [`HostStream::stop`].
    fn start(&mut self) -> Result<()>;

    /// Pause, keeping samples not yet played to play on the next start.
    fn stop(&mut self);

    /// Output streams: queue `data`, whole frames, to play.
    fn write(&mut self, data: &[u8]);

    /// Output streams: how many of the bytes written so far have been played.
    fn played(&self) -> u64;

    /// Input streams: fill `buf` with the oldest captured bytes, if that many are waiting.
    /// Returns whether it did.
    fn read(&mut self, buf: &mut [u8]) -> bool;
}

/// The guest's sound card.
#[derive(Clone)]
pub struct SoundSpec {
    /// Where it plays and records.
    pub backend: Arc<dyn AudioBackend>,
    /// Whether it has a recording stream (the host's microphone) as well as playback.
    pub input: bool,
}

impl std::fmt::Debug for SoundSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SoundSpec(input: {})", self.input)
    }
}
