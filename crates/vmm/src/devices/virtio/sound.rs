//! virtio-snd: a sound card with a playback stream and, optionally, a recording stream,
//! played and recorded through an [`AudioBackend`].
//!
//! The driver sets a stream's format, prepares and starts it over the control queue, then
//! sends playback periods on the TX queue and empty buffers for recorded periods on the RX
//! queue. Each transfer is held until the host has played (or captured) it and only then
//! returned, so the guest's position in the stream follows the host's audio clock: that's
//! what keeps ALSA's timing, and a player's progress, real.
//!
//! Progress happens on the backend's thread, which must not wait on the device. It only
//! flags the device's worker thread, which processes the TX and RX queues through the
//! transport (as the network card's receive path does), returning finished transfers.
//!
//! There are no jacks or controls; the guest's mixer does volume.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

use super::queue::{Descriptor, DescriptorChain, Queue};
use super::{DeviceWaker, VirtioDevice, device_type};
use crate::audio::{AudioBackend, Direction, HostStream, Notify, PcmParams, SampleFormat, SoundSpec};
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};
use crate::{Error, Result};

/// The control queue's index.
pub const CONTROL: usize = 0;
/// The event queue's index (jack and stream events for the driver; none are sent).
pub const EVENTS: usize = 1;
/// The playback transfer queue's index.
pub const TX: usize = 2;
/// The recording transfer queue's index.
pub const RX: usize = 3;

const QUEUE_SIZES: [u16; 4] = [64, 64, 256, 256];

/// Request codes and statuses (`virtio_snd.h`).
mod code {
    pub const JACK_INFO: u32 = 1;
    pub const PCM_INFO: u32 = 0x0100;
    pub const PCM_SET_PARAMS: u32 = 0x0101;
    pub const PCM_PREPARE: u32 = 0x0102;
    pub const PCM_RELEASE: u32 = 0x0103;
    pub const PCM_START: u32 = 0x0104;
    pub const PCM_STOP: u32 = 0x0105;
    pub const CHMAP_INFO: u32 = 0x0200;

    pub const OK: u32 = 0x8000;
    pub const BAD_MSG: u32 = 0x8001;
    pub const NOT_SUPP: u32 = 0x8002;
    pub const IO_ERR: u32 = 0x8003;
}

/// The spec's format numbers for the formats offered.
const FORMATS: [(u8, SampleFormat); 3] = [(5, SampleFormat::S16), (17, SampleFormat::S32), (19, SampleFormat::F32)];
/// The spec's rate numbers for the rates offered. The host converts to its device's rate.
const RATES: [(u8, u32); 9] =
    [(1, 8000), (2, 11025), (3, 16000), (4, 22050), (5, 32000), (6, 44100), (7, 48000), (9, 88200), (10, 96000)];
const MAX_CHANNELS: u8 = 2;
/// Channel positions: front left and front right.
const CHANNEL_POSITIONS: [u8; 2] = [3, 4];
/// The spec's direction numbers.
const DIR_OUTPUT: u8 = 0;
const DIR_INPUT: u8 = 1;

/// Sizes of the info structures the device reports.
const PCM_INFO_SIZE: usize = 32;
const CHMAP_INFO_SIZE: usize = 24;
/// `virtio_snd_pcm_status`: status and latency, at the end of every transfer.
const STATUS_SIZE: usize = 8;
/// The largest buffer a stream may have: a second of 96 kHz stereo 32-bit audio, and then
/// some.
const MAX_BUFFER_BYTES: u32 = 1 << 20;

/// Where a stream is in its life, as the spec's state machine has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// No parameters yet.
    Idle,
    /// Parameters set; no host stream.
    Params,
    /// A host stream is open, stopped.
    Prepared,
    /// The host stream is playing or recording.
    Running,
}

struct Stream {
    direction: Direction,
    state: State,
    params: Option<PcmParams>,
    host: Option<Box<dyn HostStream>>,
    /// Bytes written to the host stream since it was opened (playback).
    written: u64,
}

impl Stream {
    fn new(direction: Direction) -> Stream {
        Stream { direction, state: State::Idle, params: None, host: None, written: 0 }
    }

    fn release(&mut self) {
        self.host = None;
        self.written = 0;
        if self.state != State::Idle {
            self.state = State::Params;
        }
    }
}

/// A transfer the device holds until the host is done with it.
struct Transfer {
    stream: u32,
    chain: DescriptorChain,
    /// Bytes of samples in it (playback) or room for them (recording).
    data: u32,
    /// Playback: where it ends in the host stream, in bytes written.
    end: u64,
    /// Return it now with this status, played or not: it was refused, or its stream was
    /// released.
    finished: Option<u32>,
    /// Restored from a saved state: its samples haven't been given to this host stream yet
    /// (playback).
    restored: bool,
}

/// The device's worker thread, which processes the transfer queues when a host stream
/// makes progress.
struct Worker {
    state: Mutex<(bool, bool)>, // (work flagged, device gone)
    cv: Condvar,
    waker: DeviceWaker,
}

impl Worker {
    fn poke(&self) {
        self.state.lock().expect("sound worker lock poisoned").0 = true;
        self.cv.notify_one();
    }

    fn close(&self) {
        self.state.lock().expect("sound worker lock poisoned").1 = true;
        self.cv.notify_one();
    }

    fn run(&self) {
        loop {
            {
                let mut s = self.state.lock().expect("sound worker lock poisoned");
                while !s.0 && !s.1 {
                    s = self.cv.wait(s).expect("sound worker lock poisoned");
                }
                if s.1 {
                    return;
                }
                s.0 = false;
            }
            self.waker.process_queue(TX as u32);
            self.waker.process_queue(RX as u32);
        }
    }
}

/// A virtio sound card.
pub struct Sound {
    streams: Vec<Stream>,
    backend: Arc<dyn AudioBackend>,
    tx: VecDeque<Transfer>,
    rx: VecDeque<Transfer>,
    worker: Arc<Worker>,
}

impl Sound {
    /// A card playing to (and, with `spec.input`, recording from) `spec.backend`. Its
    /// worker thread starts now and stops when the card is dropped.
    pub fn new(spec: &SoundSpec) -> Result<Sound> {
        let worker =
            Arc::new(Worker { state: Mutex::new((false, false)), cv: Condvar::new(), waker: DeviceWaker::default() });
        let w = worker.clone();
        std::thread::Builder::new()
            .name("virtio-snd".into())
            .spawn(move || w.run())
            .map_err(|source| Error::Os { context: "starting the sound card's thread", source })?;
        let mut streams = vec![Stream::new(Direction::Output)];
        if spec.input {
            streams.push(Stream::new(Direction::Input));
        }
        Ok(Sound { streams, backend: spec.backend.clone(), tx: VecDeque::new(), rx: VecDeque::new(), worker })
    }

    /// What to attach to the card's transport, so host progress reaches the queues.
    pub fn waker(&self) -> DeviceWaker {
        self.worker.waker.clone()
    }

    fn notify(&self) -> Notify {
        let worker = self.worker.clone();
        Arc::new(move || worker.poke())
    }

    fn pcm_info(&self, stream: &Stream) -> [u8; PCM_INFO_SIZE] {
        let mut info = [0; PCM_INFO_SIZE];
        let formats = FORMATS.iter().fold(0u64, |acc, &(bit, _)| acc | 1 << bit);
        let rates = RATES.iter().fold(0u64, |acc, &(bit, _)| acc | 1 << bit);
        info[8..16].copy_from_slice(&formats.to_le_bytes());
        info[16..24].copy_from_slice(&rates.to_le_bytes());
        info[24] = dir_number(stream.direction);
        info[25] = 1;
        info[26] = MAX_CHANNELS;
        info
    }

    fn chmap_info(&self, stream: &Stream) -> [u8; CHMAP_INFO_SIZE] {
        let mut info = [0; CHMAP_INFO_SIZE];
        info[4] = dir_number(stream.direction);
        info[5] = CHANNEL_POSITIONS.len() as u8;
        info[6..6 + CHANNEL_POSITIONS.len()].copy_from_slice(&CHANNEL_POSITIONS);
        info
    }

    /// Handle a control request. Returns the reply: a status, then any info structures.
    fn control(&mut self, req: &[u8]) -> Vec<u8> {
        let field = |at: usize| req.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        let Some(request) = field(0) else { return status(code::BAD_MSG) };
        match request {
            code::JACK_INFO | code::PCM_INFO | code::CHMAP_INFO => {
                let (Some(start), Some(count), Some(size)) = (field(4), field(8), field(12)) else {
                    return status(code::BAD_MSG);
                };
                let items: Vec<Vec<u8>> = match request {
                    code::PCM_INFO => self.streams.iter().map(|s| self.pcm_info(s).to_vec()).collect(),
                    code::CHMAP_INFO => self.streams.iter().map(|s| self.chmap_info(s).to_vec()).collect(),
                    _ => Vec::new(),
                };
                let item_size = items.first().map_or(0, Vec::len);
                let (start, count, size) = (start as usize, count as usize, size as usize);
                if start.checked_add(count).is_none_or(|end| end > items.len()) || size < item_size {
                    return status(code::BAD_MSG);
                }
                let mut reply = status(code::OK);
                for item in &items[start..start + count] {
                    reply.extend_from_slice(item);
                    reply.resize(reply.len() + size - item.len(), 0);
                }
                reply
            }
            code::PCM_SET_PARAMS => {
                let (Some(id), Some(buffer_bytes), Some(period_bytes), Some(features)) =
                    (field(4), field(8), field(12), field(16))
                else {
                    return status(code::BAD_MSG);
                };
                let Some(&[channels, format, rate]) = req.get(20..23).map(|b| <&[u8; 3]>::try_from(b).unwrap()) else {
                    return status(code::BAD_MSG);
                };
                status(self.set_params(id, buffer_bytes, period_bytes, features, channels, format, rate))
            }
            code::PCM_PREPARE | code::PCM_RELEASE | code::PCM_START | code::PCM_STOP => {
                let Some(id) = field(4) else { return status(code::BAD_MSG) };
                status(self.pcm_command(request, id))
            }
            _ => status(code::NOT_SUPP),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn set_params(
        &mut self,
        id: u32,
        buffer_bytes: u32,
        period_bytes: u32,
        features: u32,
        channels: u8,
        format: u8,
        rate: u8,
    ) -> u32 {
        let Some(stream) = self.streams.get(id as usize) else { return code::BAD_MSG };
        if stream.state == State::Running {
            return code::BAD_MSG;
        }
        let format = FORMATS.iter().find(|&&(n, _)| n == format).map(|&(_, f)| f);
        let rate = RATES.iter().find(|&&(n, _)| n == rate).map(|&(_, r)| r);
        let (Some(format), Some(rate)) = (format, rate) else { return code::NOT_SUPP };
        if features != 0 || !(1..=MAX_CHANNELS).contains(&channels) {
            return code::NOT_SUPP;
        }
        if period_bytes == 0 || buffer_bytes < period_bytes || buffer_bytes > MAX_BUFFER_BYTES {
            return code::BAD_MSG;
        }
        let direction = stream.direction;
        self.release(id);
        let stream = &mut self.streams[id as usize];
        stream.params = Some(PcmParams { direction, format, rate, channels, period_bytes, buffer_bytes });
        stream.state = State::Params;
        code::OK
    }

    fn pcm_command(&mut self, request: u32, id: u32) -> u32 {
        let notify = self.notify();
        let Some(stream) = self.streams.get_mut(id as usize) else { return code::BAD_MSG };
        match (request, stream.state) {
            (code::PCM_PREPARE, State::Params | State::Prepared) => {
                self.release(id);
                let stream = &mut self.streams[id as usize];
                let params = stream.params.expect("a stream with parameters");
                match self.backend.open(&params, notify) {
                    Ok(host) => {
                        stream.host = Some(host);
                        stream.state = State::Prepared;
                        code::OK
                    }
                    Err(e) => {
                        log::warn!("virtio-snd: can't open a host stream for {params:?}: {e}");
                        code::IO_ERR
                    }
                }
            }
            (code::PCM_START, State::Prepared) => {
                let host = stream.host.as_mut().expect("a prepared stream has a host stream");
                if let Err(e) = host.start() {
                    log::warn!("virtio-snd: can't start a host stream: {e}");
                    return code::IO_ERR;
                }
                stream.state = State::Running;
                // Recording: buffers may be waiting for what it captures.
                self.worker.poke();
                code::OK
            }
            (code::PCM_STOP, State::Running) => {
                stream.host.as_mut().expect("a running stream has a host stream").stop();
                stream.state = State::Prepared;
                code::OK
            }
            (code::PCM_RELEASE, State::Prepared | State::Running) => {
                self.release(id);
                code::OK
            }
            _ => code::BAD_MSG,
        }
    }

    /// Close stream `id`'s host stream, returning its transfers unplayed.
    fn release(&mut self, id: u32) {
        let Some(stream) = self.streams.get_mut(id as usize) else { return };
        if stream.host.is_none() {
            return;
        }
        stream.release();
        let mut any = false;
        for t in self.tx.iter_mut().chain(self.rx.iter_mut()).filter(|t| t.stream == id && t.finished.is_none()) {
            t.finished = Some(code::OK);
            any = true;
        }
        if any {
            // They're returned on the transfer queues, which the worker processes.
            self.worker.poke();
        }
    }

    /// Take new transfers from the TX or RX queue.
    fn take_transfers(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<()> {
        let direction = if index == TX { Direction::Output } else { Direction::Input };
        while let Some(chain) = queue.pop(mem)? {
            let mut reader = chain.reader(mem);
            let mut header = [0; 4];
            reader.read_exact(&mut header)?;
            let id = u32::from_le_bytes(header);
            let room = chain.writer(mem).remaining();
            if room < STATUS_SIZE {
                return Err(Error::Guest("virtio-snd: a transfer has no room for its status".into()));
            }
            let data = if direction == Direction::Output { reader.remaining() } else { room - STATUS_SIZE };
            let mut t = Transfer { stream: id, chain, data: data as u32, end: 0, finished: None, restored: false };
            match self.streams.get_mut(id as usize) {
                Some(s)
                    if s.direction == direction
                        && s.host.is_some()
                        && s.params.is_some_and(|p| data as u64 <= p.buffer_bytes as u64) =>
                {
                    if direction == Direction::Output {
                        let mut samples = vec![0; data];
                        reader.read_exact(&mut samples)?;
                        s.host.as_mut().expect("checked above").write(&samples);
                        s.written += data as u64;
                        t.end = s.written;
                    }
                }
                _ => t.finished = Some(code::BAD_MSG),
            }
            if direction == Direction::Output { &mut self.tx } else { &mut self.rx }.push_back(t);
        }
        Ok(())
    }

    /// Give the host the samples of playback transfers that were in flight when the VM was
    /// saved, ahead of any new ones, so they play out (and are returned) at the stream's
    /// pace. Returning them all at once instead would move the guest's position by a whole
    /// buffer in no time, which ALSA can't tell from no movement at all.
    fn resubmit_restored(&mut self, mem: &GuestMemory) -> Result<()> {
        for t in self.tx.iter_mut().filter(|t| t.restored) {
            t.restored = false;
            let Some(s) = self.streams.get_mut(t.stream as usize).filter(|s| s.host.is_some()) else {
                t.finished = Some(code::OK);
                continue;
            };
            let mut reader = t.chain.reader(mem);
            let mut header = [0; 4];
            reader.read_exact(&mut header)?;
            let mut samples = vec![0; (t.data as usize).min(reader.remaining())];
            reader.read_exact(&mut samples)?;
            s.host.as_mut().expect("checked above").write(&samples);
            s.written += samples.len() as u64;
            t.end = s.written;
        }
        Ok(())
    }

    /// Return the transfers at the front of the TX or RX queue that are done. Returns
    /// whether it returned any.
    fn return_transfers(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut returned = false;
        let pending = if index == TX { &mut self.tx } else { &mut self.rx };
        while let Some(t) = pending.front() {
            let stream = self.streams.get_mut(t.stream as usize);
            let mut writer = t.chain.writer(mem);
            let (status_code, data_written, latency) = match (t.finished, stream) {
                (Some(status_code), _) => (status_code, 0, 0),
                // Its stream has no host stream (it couldn't be reopened after a restore).
                (None, Some(s)) if s.host.is_none() => (code::OK, 0, 0),
                (None, Some(s)) if index == TX => {
                    let played = s.host.as_ref().map_or(0, |h| h.played());
                    if played < t.end {
                        break;
                    }
                    (code::OK, 0, s.written.saturating_sub(played))
                }
                (None, Some(s)) => {
                    let mut samples = vec![0; t.data as usize];
                    if !s.host.as_mut().is_some_and(|h| h.read(&mut samples)) {
                        break;
                    }
                    writer.write_all(&samples)?;
                    (code::OK, t.data as usize, 0)
                }
                (None, None) => (code::BAD_MSG, 0, 0),
            };
            // The status is the last thing in the transfer's writable buffers.
            writer.skip(writer.remaining() - STATUS_SIZE);
            let mut reply = [0; STATUS_SIZE];
            reply[..4].copy_from_slice(&status_code.to_le_bytes());
            reply[4..].copy_from_slice(&(latency.min(u32::MAX as u64) as u32).to_le_bytes());
            writer.write_all(&reply)?;
            queue.add_used(mem, t.chain.head, (data_written + STATUS_SIZE) as u32)?;
            pending.pop_front();
            returned = true;
        }
        Ok(returned)
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.worker.close();
    }
}

fn dir_number(direction: Direction) -> u8 {
    match direction {
        Direction::Output => DIR_OUTPUT,
        Direction::Input => DIR_INPUT,
    }
}

fn status(code: u32) -> Vec<u8> {
    code.to_le_bytes().to_vec()
}

impl VirtioDevice for Sound {
    fn device_type(&self) -> u32 {
        device_type::SOUND
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // Jacks, streams, channel maps.
        let n = self.streams.len() as u32;
        let config: Vec<u8> = [0, n, n].iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
        super::read_config_bytes(&config, offset, data);
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        match index {
            CONTROL => {
                let mut used = false;
                while let Some(chain) = queue.pop(mem)? {
                    let mut reader = chain.reader(mem);
                    // Requests are at most 24 bytes; anything after is ignored.
                    let mut req = vec![0; reader.remaining().min(64)];
                    reader.read_exact(&mut req)?;
                    let reply = self.control(&req);
                    log::debug!("virtio-snd: request {:x?} -> {:x?}", &req[..req.len().min(24)], &reply[..4]);
                    let mut writer = chain.writer(mem);
                    let reply = if reply.len() > writer.remaining() { status(code::BAD_MSG) } else { reply };
                    writer.write_all(&reply)?;
                    queue.add_used(mem, chain.head, reply.len() as u32)?;
                    used = true;
                }
                Ok(used)
            }
            TX | RX => {
                if index == TX {
                    self.resubmit_restored(mem)?;
                }
                self.take_transfers(index, queue, mem)?;
                self.return_transfers(index, queue, mem)
            }
            // Event buffers stay with the device: it has no events to send.
            _ => Ok(false),
        }
    }

    fn reset(&mut self) {
        for s in &mut self.streams {
            *s = Stream::new(s.direction);
        }
        self.tx.clear();
        self.rx.clear();
    }

    fn save(&self, w: &mut StateWriter) {
        w.u64(self.streams.len() as u64);
        for s in &self.streams {
            w.u8(match s.state {
                State::Idle => 0,
                State::Params => 1,
                State::Prepared => 2,
                State::Running => 3,
            });
            let p = s.params.unwrap_or(PcmParams {
                direction: s.direction,
                format: SampleFormat::S16,
                rate: 0,
                channels: 0,
                period_bytes: 0,
                buffer_bytes: 0,
            });
            w.u8(FORMATS.iter().find(|&&(_, f)| f == p.format).map_or(0, |&(n, _)| n));
            w.u32(p.rate);
            w.u8(p.channels);
            w.u32(p.period_bytes);
            w.u32(p.buffer_bytes);
        }
        for pending in [&self.tx, &self.rx] {
            w.u64(pending.len() as u64);
            for t in pending {
                w.u32(t.stream);
                w.u32(t.data);
                w.u16(t.chain.head);
                w.u64(t.chain.descriptors.len() as u64);
                for d in &t.chain.descriptors {
                    w.u64(d.addr);
                    w.u32(d.len);
                    w.bool(d.writable);
                }
            }
        }
    }

    /// Streams come back as they were, with fresh host streams. Playback transfers in flight
    /// are played again from the guest's buffers once the VM runs (RAM isn't back yet);
    /// recording transfers wait for what the host captures next.
    fn restore(&mut self, r: &mut StateReader, mem: &GuestMemory) -> Result<()> {
        if r.u64()? as usize != self.streams.len() {
            return Err(snapshot::bad("the saved sound card has a different number of streams"));
        }
        let notify = self.notify();
        for s in &mut self.streams {
            let state = r.u8()?;
            let format = r.u8()?;
            let (rate, channels, period_bytes, buffer_bytes) = (r.u32()?, r.u8()?, r.u32()?, r.u32()?);
            *s = Stream::new(s.direction);
            if state == 0 {
                continue;
            }
            let format = FORMATS
                .iter()
                .find(|&&(n, _)| n == format)
                .map(|&(_, f)| f)
                .ok_or_else(|| snapshot::bad("a saved sound stream has an unknown format"))?;
            let params = PcmParams { direction: s.direction, format, rate, channels, period_bytes, buffer_bytes };
            s.params = Some(params);
            s.state = State::Params;
            if state >= 2 {
                match self.backend.open(&params, notify.clone()) {
                    Ok(host) => {
                        s.host = Some(host);
                        s.state = State::Prepared;
                    }
                    Err(e) => log::warn!("virtio-snd: can't reopen a host stream after restoring: {e}"),
                }
            }
            if state == 3
                && let Some(host) = &mut s.host
            {
                match host.start() {
                    Ok(()) => s.state = State::Running,
                    Err(e) => log::warn!("virtio-snd: can't restart a host stream after restoring: {e}"),
                }
            }
        }
        for playback in [true, false] {
            let pending = if playback { &mut self.tx } else { &mut self.rx };
            pending.clear();
            for _ in 0..r.count(18)? {
                let (stream, data, head) = (r.u32()?, r.u32()?, r.u16()?);
                let mut descriptors = Vec::new();
                for _ in 0..r.count(13)? {
                    let d = Descriptor { addr: r.u64()?, len: r.u32()?, writable: r.bool()? };
                    if !mem.contains(d.addr, d.len as u64) {
                        return Err(snapshot::bad("a saved sound transfer is outside guest RAM"));
                    }
                    descriptors.push(d);
                }
                let room: u64 = descriptors.iter().filter(|d| d.writable).map(|d| d.len as u64).sum();
                if room < STATUS_SIZE as u64 {
                    return Err(snapshot::bad("a saved sound transfer has no room for its status"));
                }
                let chain = DescriptorChain { head, descriptors };
                pending.push_back(Transfer { stream, chain, data, end: 0, finished: None, restored: playback });
            }
        }
        self.worker.poke();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
