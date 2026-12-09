//! virtio-input: a keyboard and an absolute pointing device (a "tablet"), fed by the host's
//! window.
//!
//! The device describes itself through its config space the way Linux's evdev does: a
//! name, IDs, and bitmaps of the event types and codes it can send. Events go to the guest
//! as 8-byte `virtio_input_event`s in buffers it posts to the event queue, each group ended
//! by a `SYN_REPORT`. Events the host sends while the guest has no buffers posted wait in
//! [`InputEvents`].
//!
//! The tablet reports absolute positions, so the guest's pointer is always where the host's
//! is and the window never has to capture the mouse.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::queue::Queue;
use super::{DeviceWaker, VirtioDevice, device_type};
use crate::Result;
use crate::display::POINTER_MAX;
use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};

/// The event queue's index.
pub const EVENTS: usize = 0;
/// The status queue's index (LEDs and such, from the guest).
pub const STATUS: usize = 1;

const QUEUE_SIZE: u16 = 64;
/// Events held while the guest isn't taking them. Older ones are dropped beyond this.
const MAX_PENDING: usize = 4096;

/// Linux input event types and codes (`linux/input-event-codes.h`).
pub mod code {
    /// Event types.
    pub const EV_SYN: u16 = 0x00;
    /// Keys and buttons.
    pub const EV_KEY: u16 = 0x01;
    /// Relative axes.
    pub const EV_REL: u16 = 0x02;
    /// Absolute axes.
    pub const EV_ABS: u16 = 0x03;
    /// Autorepeat.
    pub const EV_REP: u16 = 0x14;
    /// End of a group of events.
    pub const SYN_REPORT: u16 = 0;
    /// The vertical wheel.
    pub const REL_WHEEL: u16 = 0x08;
    /// The horizontal wheel.
    pub const REL_HWHEEL: u16 = 0x06;
    /// Absolute X.
    pub const ABS_X: u16 = 0x00;
    /// Absolute Y.
    pub const ABS_Y: u16 = 0x01;
    /// Mouse buttons.
    pub const BTN_LEFT: u16 = 0x110;
    /// The right button.
    pub const BTN_RIGHT: u16 = 0x111;
    /// The middle button.
    pub const BTN_MIDDLE: u16 = 0x112;
    /// The highest keyboard key code the keyboard offers.
    pub const KEY_MAX_OFFERED: u16 = 0x2ff;
}

/// Config space `select` values.
mod cfg {
    pub const ID_NAME: u8 = 0x01;
    pub const ID_SERIAL: u8 = 0x02;
    pub const ID_DEVIDS: u8 = 0x03;
    pub const PROP_BITS: u8 = 0x10;
    pub const EV_BITS: u8 = 0x11;
    pub const ABS_INFO: u8 = 0x12;
}

/// `BUS_VIRTUAL`.
const BUS_VIRTUAL: u16 = 0x06;
/// Vendor ID in `ID_DEVIDS`: "Fe".
const VENDOR: u16 = 0x4665;

/// One `virtio_input_event`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    /// Event type (`EV_*`).
    pub kind: u16,
    /// Code within the type.
    pub code: u16,
    /// Value: 1 pressed and 0 released for keys, the position for absolute axes.
    pub value: u32,
}

impl InputEvent {
    fn bytes(&self) -> [u8; 8] {
        let mut b = [0; 8];
        b[0..2].copy_from_slice(&self.kind.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..8].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

/// Events waiting for the guest. The host's window pushes them; the event queue takes them.
#[derive(Default)]
pub struct InputEvents {
    events: Mutex<VecDeque<InputEvent>>,
    pub(crate) waker: DeviceWaker,
}

impl InputEvents {
    /// Send a group of events, followed by a `SYN_REPORT`.
    pub fn send(&self, events: &[InputEvent]) {
        {
            let mut queue = self.events.lock().expect("input lock poisoned");
            queue.extend(events.iter().copied());
            queue.push_back(InputEvent { kind: code::EV_SYN, code: code::SYN_REPORT, value: 0 });
            while queue.len() > MAX_PENDING {
                queue.pop_front();
            }
        }
        self.waker.process_queue(EVENTS as u32);
    }

    fn pop(&self) -> Option<InputEvent> {
        self.events.lock().expect("input lock poisoned").pop_front()
    }

    fn unpop(&self, event: InputEvent) {
        self.events.lock().expect("input lock poisoned").push_front(event);
    }

    fn clear(&self) {
        self.events.lock().expect("input lock poisoned").clear();
    }
}

/// Which input device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A keyboard with every key Linux knows below `KEY_MAX_OFFERED`.
    Keyboard,
    /// An absolute pointer with three buttons and a wheel.
    Tablet,
}

/// A virtio input device.
pub struct Input {
    kind: Kind,
    events: Arc<InputEvents>,
    select: u8,
    subsel: u8,
}

impl Input {
    /// A device of `kind` that sends what's pushed to `events`.
    pub fn new(kind: Kind, events: Arc<InputEvents>) -> Input {
        Input { kind, events, select: 0, subsel: 0 }
    }

    /// The bytes of the config field `select`/`subsel` selects, or nothing if unsupported.
    fn config_field(&self) -> Vec<u8> {
        match (self.select, self.kind) {
            (cfg::ID_NAME, Kind::Keyboard) => b"Ferro Keyboard".to_vec(),
            (cfg::ID_NAME, Kind::Tablet) => b"Ferro Tablet".to_vec(),
            (cfg::ID_SERIAL, _) => b"ferro-0".to_vec(),
            (cfg::ID_DEVIDS, kind) => {
                let product: u16 = if kind == Kind::Keyboard { 1 } else { 2 };
                [BUS_VIRTUAL, VENDOR, product, 1].iter().flat_map(|v| v.to_le_bytes()).collect()
            }
            (cfg::PROP_BITS, _) => Vec::new(),
            (cfg::EV_BITS, kind) => self.event_bits(kind, self.subsel as u16),
            (cfg::ABS_INFO, Kind::Tablet) if matches!(self.subsel as u16, code::ABS_X | code::ABS_Y) => {
                // min, max, fuzz, flat, res
                [0, POINTER_MAX, 0, 0, 0].iter().flat_map(|v: &u32| v.to_le_bytes()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The bitmap of codes of event type `ev` the device sends.
    fn event_bits(&self, kind: Kind, ev: u16) -> Vec<u8> {
        let codes: Vec<u16> = match (kind, ev) {
            (Kind::Keyboard, code::EV_KEY) => {
                (1..=code::KEY_MAX_OFFERED).filter(|c| !(0x100..0x160).contains(c)).collect()
            }
            (Kind::Keyboard, code::EV_REP) => vec![0],
            (Kind::Tablet, code::EV_KEY) => vec![code::BTN_LEFT, code::BTN_RIGHT, code::BTN_MIDDLE],
            (Kind::Tablet, code::EV_ABS) => vec![code::ABS_X, code::ABS_Y],
            (Kind::Tablet, code::EV_REL) => vec![code::REL_HWHEEL, code::REL_WHEEL],
            _ => return Vec::new(),
        };
        let mut bits = vec![0u8; codes.iter().max().map_or(0, |&m| m as usize / 8 + 1)];
        for c in codes {
            bits[c as usize / 8] |= 1 << (c % 8);
        }
        bits
    }

    fn deliver(&mut self, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(event) = self.events.pop() {
            let Some(chain) = queue.pop(mem)? else {
                self.events.unpop(event);
                break;
            };
            let mut writer = chain.writer(mem);
            let n = if writer.remaining() >= 8 {
                writer.write_all(&event.bytes())?;
                8
            } else {
                0
            };
            queue.add_used(mem, chain.head, n)?;
            used = true;
        }
        Ok(used)
    }
}

impl VirtioDevice for Input {
    fn device_type(&self) -> u32 {
        device_type::INPUT
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // select, subsel, size, reserved[5], then the field (up to 128 bytes).
        let field = self.config_field();
        let mut config = vec![0; 8 + 128];
        config[0] = self.select;
        config[1] = self.subsel;
        config[2] = field.len().min(128) as u8;
        let n = field.len().min(128);
        config[8..8 + n].copy_from_slice(&field[..n]);
        super::read_config_bytes(&config, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            match offset + i as u64 {
                0 => self.select = byte,
                1 => self.subsel = byte,
                _ => {}
            }
        }
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        match index {
            EVENTS => self.deliver(queue, mem),
            STATUS => {
                // LED and sound events from the guest; there's nothing to show them on.
                let mut used = false;
                while let Some(chain) = queue.pop(mem)? {
                    queue.add_used(mem, chain.head, 0)?;
                    used = true;
                }
                Ok(used)
            }
            _ => Ok(false),
        }
    }

    fn reset(&mut self) {
        self.select = 0;
        self.subsel = 0;
        self.events.clear();
    }

    fn save(&self, w: &mut StateWriter) {
        w.str(match self.kind {
            Kind::Keyboard => "virtio-keyboard",
            Kind::Tablet => "virtio-tablet",
        });
        w.u8(self.select);
        w.u8(self.subsel);
    }

    fn restore(&mut self, r: &mut StateReader, _mem: &GuestMemory) -> Result<()> {
        r.expect_tag(match self.kind {
            Kind::Keyboard => "virtio-keyboard",
            Kind::Tablet => "virtio-tablet",
        })?;
        self.select = r.u8()?;
        self.subsel = r.u8()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};

    fn field(dev: &mut Input, select: u8, subsel: u8) -> Vec<u8> {
        dev.write_config(0, &[select, subsel]);
        let mut size = [0];
        dev.read_config(2, &mut size);
        let mut data = vec![0; size[0] as usize];
        dev.read_config(8, &mut data);
        data
    }

    #[test]
    fn describes_itself_like_evdev() {
        let mut kbd = Input::new(Kind::Keyboard, Arc::default());
        assert_eq!(field(&mut kbd, cfg::ID_NAME, 0), b"Ferro Keyboard");
        let keys = field(&mut kbd, cfg::EV_BITS, code::EV_KEY as u8);
        assert!(keys[0] & 0b10 != 0, "KEY_ESC (1)");
        assert!(keys[0x1e / 8] & (1 << (0x1e % 8)) != 0, "KEY_A (30)");
        assert!(!field(&mut kbd, cfg::EV_BITS, code::EV_REP as u8).is_empty(), "autorepeat");
        assert!(field(&mut kbd, cfg::EV_BITS, code::EV_ABS as u8).is_empty());
        assert_eq!(field(&mut kbd, cfg::ID_DEVIDS, 0).len(), 8);

        let mut tablet = Input::new(Kind::Tablet, Arc::default());
        let abs = field(&mut tablet, cfg::ABS_INFO, code::ABS_Y as u8);
        assert_eq!(u32::from_le_bytes(abs[4..8].try_into().unwrap()), POINTER_MAX);
        let buttons = field(&mut tablet, cfg::EV_BITS, code::EV_KEY as u8);
        assert!(buttons[code::BTN_LEFT as usize / 8] & 1 != 0);
        assert!(field(&mut tablet, cfg::ABS_INFO, 5).is_empty(), "only X and Y");
        assert!(field(&mut tablet, 0x7f, 0).is_empty());
    }

    #[test]
    fn events_wait_for_buffers_and_end_with_a_report() {
        let events = Arc::new(InputEvents::default());
        let mut kbd = Input::new(Kind::Keyboard, events.clone());
        let mut d = Driver::new(&kbd);
        events.send(&[InputEvent { kind: code::EV_KEY, code: 30, value: 1 }]);
        assert!(!kbd.process_queue(EVENTS, &mut d.queue, &d.mem).unwrap());

        let buf = QUEUE + 0x10000;
        d.push(&[(buf, 8, true)]);
        d.push(&[(buf + 8, 8, true)]);
        d.push(&[(buf + 16, 8, true)]);
        assert!(kbd.process_queue(EVENTS, &mut d.queue, &d.mem).unwrap());
        assert_eq!(d.used(), vec![(0, 8), (1, 8)], "the key and its SYN_REPORT; one buffer left");
        let mut got = [0; 16];
        d.mem.read(buf, &mut got).unwrap();
        assert_eq!(got[..8], [1, 0, 30, 0, 1, 0, 0, 0]);
        assert_eq!(got[8..], [0; 8]);
        kbd.reset();
        assert!(events.pop().is_none());
    }
}
