//! USB devices behind the XHCI controller (`xhci`): the [`UsbDevice`] interface it drives,
//! and HID devices (a boot keyboard and an absolute tablet) fed from the host's window,
//! which every OS and EDK2 have drivers for.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// A control request's 8-byte setup packet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    /// bmRequestType: direction (bit 7: device to host), type and recipient.
    pub request_type: u8,
    /// bRequest.
    pub request: u8,
    /// wValue.
    pub value: u16,
    /// wIndex.
    pub index: u16,
    /// wLength.
    pub length: u16,
}

impl Setup {
    /// Decode the packet as it sits in a Setup Stage TRB.
    pub fn parse(raw: u64) -> Setup {
        let b = raw.to_le_bytes();
        Setup {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    /// Whether data flows from the device to the host.
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

/// A device's answer to a transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transfer {
    /// Done; for IN transfers, the data.
    Data(Vec<u8>),
    /// Nothing to send yet: the transfer waits (an interrupt endpoint with no new report).
    Nak,
    /// The request isn't supported, or the endpoint is halted.
    Stall,
}

/// USB speeds, as XHCI's port speed IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    /// 12 Mb/s.
    Full = 1,
    /// 480 Mb/s.
    High = 3,
}

/// A USB device.
pub trait UsbDevice: Send {
    /// Its speed.
    fn speed(&self) -> Speed;
    /// A control request on endpoint 0. `data` is what the host sent, for OUT requests.
    fn control(&mut self, setup: &Setup, data: &[u8]) -> Transfer;
    /// An IN transfer of up to `max` bytes on endpoint `ep` (1 to 15).
    fn transfer_in(&mut self, ep: u8, max: usize) -> Transfer;
    /// An OUT transfer on endpoint `ep`.
    fn transfer_out(&mut self, ep: u8, data: &[u8]) -> Transfer;
    /// The device was reset (port reset, or SET_CONFIGURATION 0).
    fn reset(&mut self) {}
    /// Save the device's state, for suspend.
    fn save(&self, _w: &mut crate::snapshot::StateWriter) {}
    /// Put back what [`UsbDevice::save`] wrote.
    fn restore(&mut self, _r: &mut crate::snapshot::StateReader) -> crate::Result<()> {
        Ok(())
    }
}

/// Standard requests and descriptor types, named as in the USB and HID specifications.
#[allow(missing_docs)]
pub mod req {
    pub const GET_STATUS: u8 = 0x00;
    pub const CLEAR_FEATURE: u8 = 0x01;
    pub const SET_FEATURE: u8 = 0x03;
    pub const SET_ADDRESS: u8 = 0x05;
    pub const GET_DESCRIPTOR: u8 = 0x06;
    pub const GET_CONFIGURATION: u8 = 0x08;
    pub const SET_CONFIGURATION: u8 = 0x09;
    pub const GET_INTERFACE: u8 = 0x0a;
    pub const SET_INTERFACE: u8 = 0x0b;

    pub const DEVICE: u8 = 1;
    pub const CONFIGURATION: u8 = 2;
    pub const STRING: u8 = 3;
    pub const HID_REPORT: u8 = 0x22;

    /// HID class requests.
    pub const HID_GET_REPORT: u8 = 0x01;
    pub const HID_GET_IDLE: u8 = 0x02;
    pub const HID_GET_PROTOCOL: u8 = 0x03;
    pub const HID_SET_REPORT: u8 = 0x09;
    pub const HID_SET_IDLE: u8 = 0x0a;
    pub const HID_SET_PROTOCOL: u8 = 0x0b;
}

/// The vendor ID in device descriptors: "Fe".
pub const VENDOR: u16 = 0x4665;

/// A device descriptor.
pub fn device_descriptor(class: u8, max_packet0: u8, product: u16, usb: u16) -> Vec<u8> {
    let mut d = vec![18, req::DEVICE];
    d.extend(usb.to_le_bytes());
    d.extend([class, 0, 0, max_packet0]);
    d.extend(VENDOR.to_le_bytes());
    d.extend(product.to_le_bytes());
    d.extend(0x0100u16.to_le_bytes()); // device release 1.0
    d.extend([1, 2, 3, 1]); // manufacturer, product, serial strings; one configuration
    d
}

/// A string descriptor: index 0 is the language list.
pub fn string_descriptor(index: u8, strings: &[&str]) -> Option<Vec<u8>> {
    if index == 0 {
        return Some(vec![4, req::STRING, 0x09, 0x04]); // US English
    }
    let s = strings.get(index as usize - 1)?;
    let mut d = vec![0, req::STRING];
    for c in s.encode_utf16() {
        d.extend(c.to_le_bytes());
    }
    d[0] = d.len() as u8;
    Some(d)
}

/// Answer the standard requests every device has the same way: addresses, configuration
/// and interface selection, status and features. `descriptor` answers GET_DESCRIPTOR.
/// Returns `None` for anything else.
pub fn standard_request(
    setup: &Setup,
    configuration: &mut u8,
    descriptor: impl FnOnce(u8, u8) -> Option<Vec<u8>>,
) -> Option<Transfer> {
    if setup.request_type & 0x60 != 0 {
        return None; // class or vendor request
    }
    let reply = |mut d: Vec<u8>| {
        d.truncate(setup.length as usize);
        Transfer::Data(d)
    };
    Some(match setup.request {
        req::GET_DESCRIPTOR => match descriptor((setup.value >> 8) as u8, setup.value as u8) {
            Some(d) => reply(d),
            None => Transfer::Stall,
        },
        req::SET_ADDRESS | req::CLEAR_FEATURE | req::SET_FEATURE | req::SET_INTERFACE => Transfer::Data(Vec::new()),
        req::SET_CONFIGURATION => {
            *configuration = setup.value as u8;
            Transfer::Data(Vec::new())
        }
        req::GET_CONFIGURATION => reply(vec![*configuration]),
        req::GET_INTERFACE => reply(vec![0]),
        req::GET_STATUS => reply(vec![0, 0]),
        _ => Transfer::Stall,
    })
}

/// The standard boot keyboard report descriptor: modifiers, a reserved byte, five LEDs,
/// and six key slots.
const KEYBOARD_REPORT: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95,
    0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05,
    0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19,
    0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

/// An absolute pointer: three buttons, X and Y from 0 to 32767, and a wheel.
const TABLET_REPORT: &[u8] = &[
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25,
    0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31,
    0x15, 0x00, 0x26, 0xff, 0x7f, 0x35, 0x00, 0x46, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09,
    0x38, 0x15, 0x81, 0x25, 0x7f, 0x35, 0x00, 0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0xc0,
];

/// Which HID device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidKind {
    /// A boot-protocol keyboard.
    Keyboard,
    /// An absolute pointer.
    Tablet,
}

/// The state the host's window changes and the device reports.
#[derive(Default)]
struct HidState {
    /// Keys held, as HID usages (not modifiers).
    keys: Vec<u8>,
    /// Modifier bits.
    modifiers: u8,
    buttons: u8,
    x: u16,
    y: u16,
    /// Wheel notches not yet reported.
    wheel: i32,
    /// Reports waiting for the guest to poll.
    reports: VecDeque<Vec<u8>>,
}

/// Asks the controller to look at waiting transfers again.
pub(crate) type Wake = Box<dyn Fn() + Send>;

/// The host's side of a HID device: what the window calls.
#[derive(Clone, Default)]
pub struct HidInput {
    state: Arc<Mutex<HidState>>,
    /// Asks the controller to retry transfers that were waiting for a report.
    pub(crate) wake: Arc<Mutex<Option<Wake>>>,
}

/// The most reports held while the guest isn't polling.
const MAX_REPORTS: usize = 256;

impl HidInput {
    fn push(&self, report: Vec<u8>) {
        {
            let mut s = self.state.lock().expect("HID lock poisoned");
            if s.reports.len() >= MAX_REPORTS {
                s.reports.pop_front();
            }
            s.reports.push_back(report);
        }
        if let Some(wake) = &*self.wake.lock().expect("HID wake lock poisoned") {
            wake();
        }
    }

    fn keyboard_report(s: &HidState) -> Vec<u8> {
        let mut r = vec![s.modifiers, 0, 0, 0, 0, 0, 0, 0];
        for (i, &k) in s.keys.iter().take(6).enumerate() {
            r[2 + i] = k;
        }
        r
    }

    /// A key, as a HID usage (`0x04` is A; `0xe0`–`0xe7` are the modifiers).
    pub fn key(&self, usage: u8, pressed: bool) {
        let report = {
            let mut s = self.state.lock().expect("HID lock poisoned");
            if (0xe0..=0xe7).contains(&usage) {
                let bit = 1 << (usage - 0xe0);
                if pressed { s.modifiers |= bit } else { s.modifiers &= !bit }
            } else if pressed {
                if !s.keys.contains(&usage) {
                    s.keys.push(usage);
                }
            } else {
                s.keys.retain(|&k| k != usage);
            }
            Self::keyboard_report(&s)
        };
        self.push(report);
    }

    fn tablet_report(s: &mut HidState) -> Vec<u8> {
        let wheel = s.wheel.clamp(-127, 127);
        s.wheel -= wheel;
        let mut r = vec![s.buttons];
        r.extend(s.x.to_le_bytes());
        r.extend(s.y.to_le_bytes());
        r.push(wheel as i8 as u8);
        r
    }

    /// Move the pointer to (`x`, `y`), each 0 to 32767.
    pub fn move_to(&self, x: u16, y: u16) {
        let report = {
            let mut s = self.state.lock().expect("HID lock poisoned");
            s.x = x.min(0x7fff);
            s.y = y.min(0x7fff);
            Self::tablet_report(&mut s)
        };
        self.push(report);
    }

    /// Press or release button `n` (0 left, 1 right, 2 middle).
    pub fn button(&self, n: u8, pressed: bool) {
        let report = {
            let mut s = self.state.lock().expect("HID lock poisoned");
            if pressed {
                s.buttons |= 1 << n
            } else {
                s.buttons &= !(1 << n)
            }
            Self::tablet_report(&mut s)
        };
        self.push(report);
    }

    /// Turn the wheel `notches` up (positive) or down.
    pub fn wheel(&self, notches: i32) {
        let report = {
            let mut s = self.state.lock().expect("HID lock poisoned");
            s.wheel += notches;
            Self::tablet_report(&mut s)
        };
        self.push(report);
    }
}

/// A HID keyboard or tablet.
pub struct Hid {
    kind: HidKind,
    input: HidInput,
    configuration: u8,
    protocol: u8,
    idle: u8,
}

impl Hid {
    /// A device of `kind` reporting what `input` is given.
    pub fn new(kind: HidKind, input: HidInput) -> Hid {
        Hid { kind, input, configuration: 0, protocol: 1, idle: 0 }
    }

    fn report_descriptor(&self) -> &'static [u8] {
        match self.kind {
            HidKind::Keyboard => KEYBOARD_REPORT,
            HidKind::Tablet => TABLET_REPORT,
        }
    }

    fn config_descriptor(&self) -> Vec<u8> {
        let (subclass, protocol, packet) = match self.kind {
            HidKind::Keyboard => (1, 1, 8u16),
            HidKind::Tablet => (0, 0, 8u16),
        };
        let mut d = vec![9, req::CONFIGURATION, 34, 0, 1, 1, 0, 0xa0, 50]; // remote wakeup, 100 mA
        d.extend([9, 4, 0, 0, 1, 3, subclass, protocol, 0]); // interface: HID, one endpoint
        let report_len = self.report_descriptor().len() as u16;
        d.extend([9, 0x21, 0x11, 0x01, 0, 1, req::HID_REPORT]);
        d.extend(report_len.to_le_bytes());
        d.extend([7, 5, 0x81, 3]); // endpoint 1 IN, interrupt
        d.extend(packet.to_le_bytes());
        d.push(10); // every 10 ms
        d
    }
}

impl UsbDevice for Hid {
    fn speed(&self) -> Speed {
        Speed::Full
    }

    fn control(&mut self, setup: &Setup, _data: &[u8]) -> Transfer {
        let product: u16 = if self.kind == HidKind::Keyboard { 1 } else { 2 };
        let name = if self.kind == HidKind::Keyboard { "Ferro Keyboard" } else { "Ferro Tablet" };
        let config = self.config_descriptor();
        let report = self.report_descriptor();
        // The HID report descriptor is fetched with an interface-recipient GET_DESCRIPTOR.
        if setup.request == req::GET_DESCRIPTOR
            && setup.request_type == 0x81
            && (setup.value >> 8) as u8 == req::HID_REPORT
        {
            let mut d = report.to_vec();
            d.truncate(setup.length as usize);
            return Transfer::Data(d);
        }
        if let Some(t) = standard_request(setup, &mut self.configuration, |kind, index| match kind {
            req::DEVICE => Some(device_descriptor(0, 64, product, 0x0200)),
            req::CONFIGURATION => Some(config.clone()),
            req::STRING => string_descriptor(index, &["Ferro", name, "ferro-hid-1"]),
            _ => None,
        }) {
            return t;
        }
        match (setup.request_type, setup.request) {
            (0x21, req::HID_SET_IDLE) => {
                self.idle = (setup.value >> 8) as u8;
                Transfer::Data(Vec::new())
            }
            (0x21, req::HID_SET_PROTOCOL) => {
                self.protocol = setup.value as u8;
                Transfer::Data(Vec::new())
            }
            // LEDs: nothing to light.
            (0x21, req::HID_SET_REPORT) => Transfer::Data(Vec::new()),
            (0xa1, req::HID_GET_IDLE) => Transfer::Data(vec![self.idle]),
            (0xa1, req::HID_GET_PROTOCOL) => Transfer::Data(vec![self.protocol]),
            (0xa1, req::HID_GET_REPORT) => {
                let mut s = self.input.state.lock().expect("HID lock poisoned");
                let mut r = match self.kind {
                    HidKind::Keyboard => HidInput::keyboard_report(&s),
                    HidKind::Tablet => HidInput::tablet_report(&mut s),
                };
                r.truncate(setup.length as usize);
                Transfer::Data(r)
            }
            _ => Transfer::Stall,
        }
    }

    fn transfer_in(&mut self, ep: u8, max: usize) -> Transfer {
        if ep != 1 {
            return Transfer::Stall;
        }
        match self.input.state.lock().expect("HID lock poisoned").reports.pop_front() {
            Some(mut r) => {
                r.truncate(max);
                Transfer::Data(r)
            }
            None => Transfer::Nak,
        }
    }

    fn transfer_out(&mut self, _ep: u8, _data: &[u8]) -> Transfer {
        Transfer::Stall
    }

    fn reset(&mut self) {
        self.configuration = 0;
        self.protocol = 1;
        self.input.state.lock().expect("HID lock poisoned").reports.clear();
    }

    fn save(&self, w: &mut crate::snapshot::StateWriter) {
        w.u8(self.configuration);
        w.u8(self.protocol);
        w.u8(self.idle);
    }

    fn restore(&mut self, r: &mut crate::snapshot::StateReader) -> crate::Result<()> {
        self.configuration = r.u8()?;
        self.protocol = r.u8()?;
        self.idle = r.u8()?;
        Ok(())
    }
}

/// The HID usage of Linux key code `code` (`KEY_*`), for the USB keyboard.
pub fn hid_usage(code: u16) -> Option<u8> {
    // Linux key codes 1 to 88 cover the main block, function keys and keypad.
    const MAIN: [u8; 89] = [
        0, 0x29, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2d, 0x2e, 0x2a, 0x2b, // 0-15
        0x14, 0x1a, 0x08, 0x15, 0x17, 0x1c, 0x18, 0x0c, 0x12, 0x13, 0x2f, 0x30, 0x28, 0xe0, 0x04, 0x16, // 16-31
        0x07, 0x09, 0x0a, 0x0b, 0x0d, 0x0e, 0x0f, 0x33, 0x34, 0x35, 0xe1, 0x31, 0x1d, 0x1b, 0x06, 0x19, // 32-47
        0x05, 0x11, 0x10, 0x36, 0x37, 0x38, 0xe5, 0x55, 0xe2, 0x2c, 0x39, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e, // 48-63
        0x3f, 0x40, 0x41, 0x42, 0x43, 0x53, 0x47, 0x5f, 0x60, 0x61, 0x56, 0x5c, 0x5d, 0x5e, 0x57, 0x59, // 64-79
        0x5a, 0x5b, 0x62, 0x63, 0, 0, 0x64, 0x44, 0x45, // 80-88
    ];
    if let Some(&u) = MAIN.get(code as usize) {
        return (u != 0).then_some(u);
    }
    Some(match code {
        96 => 0x58,                             // keypad enter
        97 => 0xe4,                             // right control
        98 => 0x54,                             // keypad /
        100 => 0xe6,                            // right alt
        102 => 0x4a,                            // home
        103 => 0x52,                            // up
        104 => 0x4b,                            // page up
        105 => 0x50,                            // left
        106 => 0x4f,                            // right
        107 => 0x4d,                            // end
        108 => 0x51,                            // down
        109 => 0x4e,                            // page down
        110 => 0x49,                            // insert
        111 => 0x4c,                            // delete
        113 => 0x7f,                            // mute
        114 => 0x81,                            // volume down
        115 => 0x80,                            // volume up
        117 => 0x67,                            // keypad =
        119 => 0x48,                            // pause
        125 => 0xe3,                            // left meta
        126 => 0xe7,                            // right meta
        127 => 0x65,                            // compose (menu)
        183..=194 => 0x68 + (code - 183) as u8, // F13–F24
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(dev: &mut Hid, request_type: u8, request: u8, value: u16, length: u16) -> Transfer {
        dev.control(&Setup { request_type, request, value, index: 0, length }, &[])
    }

    #[test]
    fn describes_itself_and_reports_keys() {
        let input = HidInput::default();
        let mut kbd = Hid::new(HidKind::Keyboard, input.clone());
        let Transfer::Data(d) = get(&mut kbd, 0x80, req::GET_DESCRIPTOR, (req::DEVICE as u16) << 8, 18) else {
            panic!()
        };
        assert_eq!((d[0], d[1], d[7]), (18, 1, 64));
        let Transfer::Data(c) = get(&mut kbd, 0x80, req::GET_DESCRIPTOR, (req::CONFIGURATION as u16) << 8, 255) else {
            panic!()
        };
        assert_eq!(c.len(), 34);
        assert_eq!((c[9 + 5], c[9 + 6], c[9 + 7]), (3, 1, 1), "HID boot keyboard");
        let Transfer::Data(r) = get(&mut kbd, 0x81, req::GET_DESCRIPTOR, (req::HID_REPORT as u16) << 8, 255) else {
            panic!()
        };
        assert_eq!(r, KEYBOARD_REPORT);
        let Transfer::Data(s) = get(&mut kbd, 0x80, req::GET_DESCRIPTOR, (req::STRING as u16) << 8 | 2, 255) else {
            panic!()
        };
        assert_eq!(s[0] as usize, 2 + 2 * "Ferro Keyboard".len());
        assert_eq!(get(&mut kbd, 0x80, req::GET_DESCRIPTOR, 0x0f00, 8), Transfer::Stall);

        assert_eq!(kbd.transfer_in(1, 8), Transfer::Nak, "no key yet");
        input.key(hid_usage(42).unwrap(), true); // left shift
        input.key(hid_usage(30).unwrap(), true); // A
        input.key(hid_usage(30).unwrap(), false);
        assert_eq!(kbd.transfer_in(1, 8), Transfer::Data(vec![0x02, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(kbd.transfer_in(1, 8), Transfer::Data(vec![0x02, 0, 0x04, 0, 0, 0, 0, 0]));
        assert_eq!(kbd.transfer_in(1, 8), Transfer::Data(vec![0x02, 0, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn tablet_reports_positions_and_maps_keys() {
        let input = HidInput::default();
        let mut tablet = Hid::new(HidKind::Tablet, input.clone());
        input.move_to(0x4000, 0x7fff);
        input.button(0, true);
        input.wheel(-2);
        assert_eq!(tablet.transfer_in(1, 8), Transfer::Data(vec![0, 0x00, 0x40, 0xff, 0x7f, 0]));
        assert_eq!(tablet.transfer_in(1, 8), Transfer::Data(vec![1, 0x00, 0x40, 0xff, 0x7f, 0]));
        assert_eq!(tablet.transfer_in(1, 8), Transfer::Data(vec![1, 0x00, 0x40, 0xff, 0x7f, 0xfe]));
        assert_eq!(hid_usage(1), Some(0x29), "escape");
        assert_eq!(hid_usage(28), Some(0x28), "enter");
        assert_eq!(hid_usage(57), Some(0x2c), "space");
        assert_eq!(hid_usage(103), Some(0x52), "up");
        assert_eq!(hid_usage(84), None);
    }
}
