use std::collections::VecDeque;
use std::sync::Mutex;

use super::*;
use crate::devices::virtio::tests::{Driver, QUEUE};

/// What the scripted host has seen, and what it has played or captured.
#[derive(Default)]
struct Host {
    opened: Vec<PcmParams>,
    open_fails: bool,
    running: bool,
    written: Vec<u8>,
    played: u64,
    captured: VecDeque<u8>,
}

struct TestBackend(Arc<Mutex<Host>>);

impl AudioBackend for TestBackend {
    fn open(&self, params: &PcmParams, _notify: Notify) -> Result<Box<dyn HostStream>> {
        let mut h = self.0.lock().unwrap();
        if h.open_fails {
            return Err(Error::Config("no audio device".into()));
        }
        h.opened.push(*params);
        h.written.clear();
        h.played = 0;
        Ok(Box::new(TestStream(self.0.clone())))
    }
}

struct TestStream(Arc<Mutex<Host>>);

impl HostStream for TestStream {
    fn start(&mut self) -> Result<()> {
        self.0.lock().unwrap().running = true;
        Ok(())
    }
    fn stop(&mut self) {
        self.0.lock().unwrap().running = false;
    }
    fn write(&mut self, data: &[u8]) {
        self.0.lock().unwrap().written.extend_from_slice(data);
    }
    fn played(&self) -> u64 {
        self.0.lock().unwrap().played
    }
    fn read(&mut self, buf: &mut [u8]) -> bool {
        let mut h = self.0.lock().unwrap();
        if h.captured.len() < buf.len() {
            return false;
        }
        for b in buf.iter_mut() {
            *b = h.captured.pop_front().unwrap();
        }
        true
    }
}

const REQ: u64 = QUEUE + 0x10000;
const RESP: u64 = QUEUE + 0x11000;
const DATA: u64 = QUEUE + 0x20000;

/// A card, its scripted host, and a driver for each queue it uses.
struct Rig {
    snd: Sound,
    host: Arc<Mutex<Host>>,
    ctl: Driver,
    tx: Driver,
    rx: Driver,
}

fn rig(input: bool) -> Rig {
    let host = Arc::new(Mutex::new(Host::default()));
    let snd = Sound::new(&SoundSpec { backend: Arc::new(TestBackend(host.clone())), input }).unwrap();
    let ctl = Driver::new(&snd);
    let tx = ctl.sharing(QUEUE_SIZES[TX], QUEUE + 0x4000);
    let rx = ctl.sharing(QUEUE_SIZES[RX], QUEUE + 0x8000);
    Rig { snd, host, ctl, tx, rx }
}

impl Rig {
    /// Send a control request; returns the reply.
    fn request(&mut self, req: &[u8], reply_room: u32) -> Vec<u8> {
        self.ctl.mem.write(REQ, req).unwrap();
        self.ctl.push(&[(REQ, req.len() as u32, false), (RESP, reply_room, true)]);
        assert!(self.snd.process_queue(CONTROL, &mut self.ctl.queue, &self.ctl.mem).unwrap());
        let used = self.ctl.used();
        assert_eq!(used.len(), 1);
        let mut reply = vec![0; used[0].1 as usize];
        self.ctl.mem.read(RESP, &mut reply).unwrap();
        reply
    }

    /// Send a request whose reply is just a status; returns it.
    fn command(&mut self, req: &[u8]) -> u32 {
        let reply = self.request(req, 4);
        u32::from_le_bytes(reply[..4].try_into().unwrap())
    }

    fn process(&mut self, index: usize) -> Vec<(u16, u32)> {
        let d = if index == TX { &mut self.tx } else { &mut self.rx };
        self.snd.process_queue(index, &mut d.queue, &d.mem).unwrap();
        d.used()
    }

    /// Queue a playback transfer of `samples` for `stream` at `at`; returns its head.
    fn play(&mut self, stream: u32, samples: &[u8], at: u64) -> u16 {
        let mem = &self.tx.mem;
        mem.write(at, &stream.to_le_bytes()).unwrap();
        mem.write(at + 0x10, samples).unwrap();
        self.tx.push(&[(at, 4, false), (at + 0x10, samples.len() as u32, false), (at + 0x8000, 8, true)])
    }

    fn status_at(&self, addr: u64) -> u32 {
        self.ctl.mem.read_u32(addr).unwrap()
    }

    /// Set stream `id` to 48 kHz stereo 16-bit with 4 KiB buffers, prepare and start it.
    fn start(&mut self, id: u32) {
        assert_eq!(self.command(&set_params(id, 4096, 1024, 2, 5, 7)), code::OK);
        assert_eq!(self.command(&pcm(code::PCM_PREPARE, id)), code::OK);
        assert_eq!(self.command(&pcm(code::PCM_START, id)), code::OK);
    }
}

fn set_params(id: u32, buffer: u32, period: u32, channels: u8, format: u8, rate: u8) -> Vec<u8> {
    let mut r = Vec::new();
    for v in [code::PCM_SET_PARAMS, id, buffer, period, 0] {
        r.extend_from_slice(&v.to_le_bytes());
    }
    r.extend_from_slice(&[channels, format, rate, 0]);
    r
}

fn pcm(request: u32, id: u32) -> Vec<u8> {
    [request, id].iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn query(request: u32, start: u32, count: u32, size: u32) -> Vec<u8> {
    [request, start, count, size].iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn describes_its_streams() {
    let mut r = rig(true);
    let mut config = [0; 12];
    r.snd.read_config(0, &mut config);
    assert_eq!(config, [0, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0], "no jacks, two streams, two channel maps");

    let reply = r.request(&query(code::PCM_INFO, 0, 2, 32), 4 + 64);
    assert_eq!(&reply[..4], &code::OK.to_le_bytes());
    let (out, inp) = (&reply[4..36], &reply[36..68]);
    let formats = u64::from_le_bytes(out[8..16].try_into().unwrap());
    let rates = u64::from_le_bytes(out[16..24].try_into().unwrap());
    assert!(formats & (1 << 5) != 0 && rates & (1 << 7) != 0, "S16 at 48 kHz");
    assert_eq!((out[24], out[25], out[26]), (0, 1, 2), "output, mono or stereo");
    assert_eq!(inp[24], 1, "input");

    let reply = r.request(&query(code::CHMAP_INFO, 1, 1, 24), 4 + 24);
    assert_eq!(&reply[4..12], &[0, 0, 0, 0, 1, 2, 3, 4], "input, stereo, FL FR");
    // A bigger item size than the structure is padded; a range past the end is refused.
    assert_eq!(r.request(&query(code::PCM_INFO, 1, 1, 40), 4 + 40).len(), 44);
    assert_eq!(r.request(&query(code::PCM_INFO, 1, 2, 32), 4 + 64), code::BAD_MSG.to_le_bytes());
    assert_eq!(r.request(&query(code::JACK_INFO, 0, 1, 24), 28), code::BAD_MSG.to_le_bytes(), "no jacks");
    assert_eq!(r.command(&[0xff, 0xff, 0, 0]), code::NOT_SUPP);
}

#[test]
fn returns_playback_only_once_played() {
    let mut r = rig(false);
    r.start(0);
    {
        let h = r.host.lock().unwrap();
        assert!(h.running);
        assert_eq!(h.opened[0].format, SampleFormat::S16);
        assert_eq!((h.opened[0].rate, h.opened[0].channels, h.opened[0].period_bytes), (48000, 2, 1024));
    }
    let samples: Vec<u8> = (0..1024).map(|i| i as u8).collect();
    let head = r.play(0, &samples, DATA);
    assert!(r.process(TX).is_empty(), "not played yet");
    assert_eq!(r.host.lock().unwrap().written, samples, "sent to the host straight away");

    r.host.lock().unwrap().played = 512;
    assert!(r.process(TX).is_empty(), "half played");
    r.host.lock().unwrap().played = 1024;
    assert_eq!(r.process(TX), vec![(head, 8)]);
    assert_eq!(r.status_at(DATA + 0x8000), code::OK);

    assert_eq!(r.command(&pcm(code::PCM_STOP, 0)), code::OK);
    assert!(!r.host.lock().unwrap().running);
    assert_eq!(r.command(&pcm(code::PCM_STOP, 0)), code::BAD_MSG, "already stopped");
    assert_eq!(r.command(&pcm(code::PCM_START, 0)), code::OK, "resumes");
}

#[test]
fn release_returns_what_was_not_played() {
    let mut r = rig(false);
    r.start(0);
    let a = r.play(0, &[1; 256], DATA);
    let b = r.play(0, &[2; 256], DATA + 0x1000);
    assert!(r.process(TX).is_empty());
    assert_eq!(r.command(&pcm(code::PCM_STOP, 0)), code::OK);
    assert_eq!(r.command(&pcm(code::PCM_RELEASE, 0)), code::OK);
    assert_eq!(r.process(TX), vec![(a, 8), (b, 8)]);
    // Released, it can be prepared again with the same parameters.
    assert_eq!(r.command(&pcm(code::PCM_PREPARE, 0)), code::OK);
    assert_eq!(r.host.lock().unwrap().opened.len(), 2);
}

#[test]
fn records_what_the_host_captures() {
    let mut r = rig(true);
    r.start(1);
    r.rx.mem.write(DATA, &1u32.to_le_bytes()).unwrap();
    let head = r.rx.push(&[(DATA, 4, false), (DATA + 0x100, 256 + 8, true)]);
    assert!(r.process(RX).is_empty(), "nothing captured yet");
    r.host.lock().unwrap().captured.extend((0..200).map(|i| i as u8));
    assert!(r.process(RX).is_empty(), "not a whole period yet");
    r.host.lock().unwrap().captured.extend((200..300).map(|i| i as u8));
    assert_eq!(r.process(RX), vec![(head, 256 + 8)]);
    let mut got = vec![0; 256];
    r.rx.mem.read(DATA + 0x100, &mut got).unwrap();
    assert_eq!(got, (0..256).map(|i| i as u8).collect::<Vec<_>>());
    assert_eq!(r.status_at(DATA + 0x100 + 256), code::OK);
    assert_eq!(r.host.lock().unwrap().captured.len(), 300 - 256, "the rest waits for the next buffer");
}

#[test]
fn refuses_what_it_cannot_do() {
    let mut r = rig(false);
    assert_eq!(r.command(&pcm(code::PCM_PREPARE, 0)), code::BAD_MSG, "no parameters yet");
    assert_eq!(r.command(&pcm(code::PCM_START, 0)), code::BAD_MSG);
    assert_eq!(r.command(&pcm(code::PCM_PREPARE, 1)), code::BAD_MSG, "no input stream");
    assert_eq!(r.command(&set_params(0, 4096, 1024, 2, 5, 0)), code::NOT_SUPP, "5512 Hz isn't offered");
    assert_eq!(r.command(&set_params(0, 4096, 1024, 2, 2, 7)), code::NOT_SUPP, "A-law isn't offered");
    assert_eq!(r.command(&set_params(0, 4096, 1024, 6, 5, 7)), code::NOT_SUPP, "six channels");
    assert_eq!(r.command(&set_params(0, 512, 1024, 2, 5, 7)), code::BAD_MSG, "buffer smaller than a period");
    assert_eq!(r.command(&set_params(0, 4096, 1024, 2, 5, 7)[..20]), code::BAD_MSG, "short request");

    // Samples for a stream that isn't prepared come straight back, refused.
    let head = r.play(0, &[0; 64], DATA);
    assert_eq!(r.process(TX), vec![(head, 8)]);
    assert_eq!(r.status_at(DATA + 0x8000), code::BAD_MSG);

    // The host has no audio device.
    r.host.lock().unwrap().open_fails = true;
    assert_eq!(r.command(&set_params(0, 4096, 1024, 2, 5, 7)), code::OK);
    assert_eq!(r.command(&pcm(code::PCM_PREPARE, 0)), code::IO_ERR);
    assert_eq!(r.command(&pcm(code::PCM_START, 0)), code::BAD_MSG);
}

#[test]
fn reset_forgets_streams() {
    let mut r = rig(false);
    r.start(0);
    r.snd.reset();
    assert_eq!(r.command(&pcm(code::PCM_START, 0)), code::BAD_MSG);
}

#[test]
fn restores_streams_and_replays_transfers_in_flight() {
    let mut r = rig(false);
    r.start(0);
    let head = r.play(0, &[7; 512], DATA);
    assert!(r.process(TX).is_empty());
    let mut w = StateWriter::new();
    r.snd.save(&mut w);
    let bytes = w.into_bytes();

    let mut back = rig(false);
    back.snd.restore(&mut StateReader::new(&bytes), &back.ctl.mem).unwrap();
    {
        let h = back.host.lock().unwrap();
        assert_eq!(h.opened.len(), 1, "a fresh host stream");
        assert_eq!(h.opened[0].buffer_bytes, 4096);
        assert!(h.running);
        assert!(h.written.is_empty(), "RAM isn't back yet, so nothing is replayed during restore");
    }
    // RAM comes back (the same transfer, where it was), then the VM runs.
    back.play(0, &[7; 512], DATA);
    back.tx
        .queue
        .restore(&mut StateReader::new(&{
            let mut q = StateWriter::new();
            r.tx.queue.save(&mut q);
            q.into_bytes()
        }))
        .unwrap();
    back.tx.used();
    assert!(back.process(TX).is_empty(), "replayed, not returned unplayed");
    assert_eq!(back.host.lock().unwrap().written, vec![7; 512]);
    back.host.lock().unwrap().played = 512;
    assert_eq!(back.process(TX), vec![(head, 8)]);
    assert_eq!(back.command(&pcm(code::PCM_STOP, 0)), code::OK, "it was running");

    let mut two = rig(true);
    assert!(two.snd.restore(&mut StateReader::new(&bytes), &two.ctl.mem).is_err(), "different streams");
}
