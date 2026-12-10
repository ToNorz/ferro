use std::sync::Mutex;

use super::*;
use crate::devices::virtio::tests::{Driver, QUEUE};

/// A backend that echoes what the guest writes, upper-cased, and records what happens.
#[derive(Default)]
struct Upper {
    out: Mutex<Vec<u8>>,
    opens: Mutex<Vec<bool>>,
    attached: Mutex<usize>,
}

impl PortBackend for Upper {
    fn name(&self) -> &str {
        "org.test.upper"
    }
    fn attach(&self, _wake: Box<dyn Fn() + Send + Sync>) {
        *self.attached.lock().unwrap() += 1;
    }
    fn opened(&self, open: bool) {
        self.opens.lock().unwrap().push(open);
    }
    fn received(&self, data: &[u8]) {
        self.out.lock().unwrap().extend(data.to_ascii_uppercase());
    }
    fn pending(&self) -> bool {
        !self.out.lock().unwrap().is_empty()
    }
    fn take(&self, max: usize) -> Vec<u8> {
        let mut out = self.out.lock().unwrap();
        let n = max.min(out.len());
        out.drain(..n).collect()
    }
    fn save(&self, w: &mut StateWriter) {
        w.bytes(&self.out.lock().unwrap());
    }
    fn restore(&self, r: &mut StateReader) -> Result<()> {
        *self.out.lock().unwrap() = r.bytes()?.to_vec();
        Ok(())
    }
}

const BUF: u64 = QUEUE + 0x20000;

struct Rig {
    con: Console,
    backend: Arc<Upper>,
    port_rx: Driver,
    port_tx: Driver,
    ctl_rx: Driver,
    ctl_tx: Driver,
    ctl_pushes: usize,
    ctl_posted: bool,
}

fn rig() -> Rig {
    let backend = Arc::new(Upper::default());
    let con = Console::new(backend.clone()).unwrap();
    let port_rx = Driver::new(&con);
    let port_tx = port_rx.sharing(QUEUE_SIZES[PORT_TX], QUEUE + 0x4000);
    let ctl_rx = port_rx.sharing(QUEUE_SIZES[CONTROL_RX], QUEUE + 0x8000);
    let ctl_tx = port_rx.sharing(QUEUE_SIZES[CONTROL_TX], QUEUE + 0xc000);
    Rig { con, backend, port_rx, port_tx, ctl_rx, ctl_tx, ctl_pushes: 0, ctl_posted: false }
}

impl Rig {
    fn driver(&mut self, index: usize) -> &mut Driver {
        match index {
            PORT_RX => &mut self.port_rx,
            PORT_TX => &mut self.port_tx,
            CONTROL_RX => &mut self.ctl_rx,
            _ => &mut self.ctl_tx,
        }
    }

    fn process(&mut self, index: usize) -> Vec<(u16, u32)> {
        let (con, d) = match index {
            PORT_RX => (&mut self.con, &mut self.port_rx),
            PORT_TX => (&mut self.con, &mut self.port_tx),
            CONTROL_RX => (&mut self.con, &mut self.ctl_rx),
            _ => (&mut self.con, &mut self.ctl_tx),
        };
        con.process_queue(index, &mut d.queue, &d.mem).unwrap();
        d.used()
    }

    /// The driver sends a control message.
    fn control(&mut self, event: u16, value: u16) {
        let mut msg = PORT.to_le_bytes().to_vec();
        msg.extend_from_slice(&event.to_le_bytes());
        msg.extend_from_slice(&value.to_le_bytes());
        let d = self.driver(CONTROL_TX);
        d.mem.write(BUF, &msg).unwrap();
        d.push(&[(BUF, 8, false)]);
        assert_eq!(self.process(CONTROL_TX).len(), 1);
    }

    /// Control messages from the device: (event, value, extra bytes). Posts one buffer at
    /// a time, so a buffer the device didn't use stays posted for the next call.
    fn device_control(&mut self) -> Vec<(u16, u16, Vec<u8>)> {
        let mut got = Vec::new();
        loop {
            if !self.ctl_posted {
                // One descriptor per chain, so the head is the push count modulo the size.
                let addr = BUF + 0x1000 + (self.ctl_pushes % 16) as u64 * 0x100;
                self.ctl_pushes += 1;
                self.ctl_rx.push(&[(addr, 0x100, true)]);
                self.ctl_posted = true;
            }
            let used = self.process(CONTROL_RX);
            let Some(&(head, len)) = used.first() else { break };
            self.ctl_posted = false;
            let mut msg = vec![0; len as usize];
            self.ctl_rx.mem.read(BUF + 0x1000 + head as u64 * 0x100, &mut msg).unwrap();
            assert_eq!(u32::from_le_bytes(msg[0..4].try_into().unwrap()), PORT);
            got.push((
                u16::from_le_bytes(msg[4..6].try_into().unwrap()),
                u16::from_le_bytes(msg[6..8].try_into().unwrap()),
                msg[8..].to_vec(),
            ));
        }
        got
    }
}

#[test]
fn sets_up_a_named_port() {
    let mut r = rig();
    assert_eq!(*r.backend.attached.lock().unwrap(), 1);
    assert_eq!(r.con.features(), F_MULTIPORT);
    let mut config = [0; 12];
    r.con.read_config(0, &mut config);
    assert_eq!(&config[4..8], &[1, 0, 0, 0], "one port");

    r.control(event::DEVICE_READY, 1);
    assert_eq!(r.device_control(), vec![(event::DEVICE_ADD, 0, vec![])]);
    r.control(event::PORT_READY, 1);
    assert_eq!(
        r.device_control(),
        vec![(event::PORT_NAME, 1, b"org.test.upper".to_vec()), (event::PORT_OPEN, 1, vec![])]
    );
    assert!(r.device_control().is_empty());
}

#[test]
fn carries_data_while_the_guest_has_the_port_open() {
    let mut r = rig();
    r.control(event::DEVICE_READY, 1);
    r.control(event::PORT_READY, 1);
    r.device_control();

    // Written before the guest opened the port: kept until it does.
    r.port_tx.mem.write(BUF, b"early").unwrap();
    r.port_tx.push(&[(BUF, 5, false)]);
    assert_eq!(r.process(PORT_TX), vec![(0, 0)]);
    r.port_rx.push(&[(BUF + 0x1000, 3, true)]);
    assert!(r.process(PORT_RX).is_empty(), "not open yet");

    r.control(event::PORT_OPEN, 1);
    assert_eq!(*r.backend.opens.lock().unwrap(), vec![true]);
    assert_eq!(r.process(PORT_RX), vec![(0, 3)], "as much as the buffer holds");
    r.port_rx.push(&[(BUF + 0x2000, 64, true)]);
    assert_eq!(r.process(PORT_RX), vec![(1, 2)]);
    let mut got = [0; 5];
    r.port_rx.mem.read(BUF + 0x1000, &mut got[..3]).unwrap();
    r.port_rx.mem.read(BUF + 0x2000, &mut got[3..]).unwrap();
    assert_eq!(&got, b"EARLY");

    r.control(event::PORT_OPEN, 0);
    assert_eq!(*r.backend.opens.lock().unwrap(), vec![true, false]);
    r.con.reset();
    assert_eq!(*r.backend.opens.lock().unwrap(), vec![true, false], "already closed");
}

#[test]
fn restores_its_state() {
    let mut r = rig();
    r.control(event::DEVICE_READY, 1);
    r.control(event::PORT_OPEN, 1);
    r.backend.out.lock().unwrap().extend_from_slice(b"pending");
    let mut w = StateWriter::new();
    r.con.save(&mut w);
    let bytes = w.into_bytes();

    let mut back = rig();
    back.con.restore(&mut StateReader::new(&bytes), &back.port_rx.mem).unwrap();
    assert_eq!(back.device_control(), vec![(event::DEVICE_ADD, 0, vec![])], "the reply still owed");
    back.port_rx.push(&[(BUF + 0x1000, 64, true)]);
    assert_eq!(back.process(PORT_RX), vec![(0, 7)], "open, with the backend's bytes back");
}
