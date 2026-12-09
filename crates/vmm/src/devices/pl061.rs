//! Arm PL061 GPIO controller: eight pins with edge or level interrupts.
//!
//! The machine uses one pin, wired to a `gpio-keys` power button in the device tree. The
//! VMM "presses" it by driving the pin high and releasing it shortly after, and Linux
//! answers with an orderly shutdown.

use super::bus::MmioDevice;
use super::irq::IrqLine;
use super::{read_le, write_le};
use crate::Result;
use crate::snapshot::{StateReader, StateWriter};

/// Register offsets.
mod reg {
    /// 0x000–0x3fc: address bits 9:2 mask which pins an access touches.
    pub const DATA_END: u64 = 0x400;
    pub const DIR: u64 = 0x400;
    pub const IS: u64 = 0x404;
    pub const IBE: u64 = 0x408;
    pub const IEV: u64 = 0x40c;
    pub const IE: u64 = 0x410;
    pub const RIS: u64 = 0x414;
    pub const MIS: u64 = 0x418;
    pub const IC: u64 = 0x41c;
    pub const AFSEL: u64 = 0x420;
    pub const ID: u64 = 0xfe0;
}

/// The pin the power button is on.
pub const POWER_BUTTON_PIN: u8 = 3;

/// PeriphID0–3 and PCellID0–3.
const ID: [u8; 8] = [0x61, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// A PL061.
pub struct Pl061 {
    irq: IrqLine,
    /// Levels driven onto input pins from outside.
    input: u8,
    /// Levels the guest drives onto output pins.
    output: u8,
    /// 1 = output.
    dir: u8,
    /// Interrupt sense: 1 = level, 0 = edge.
    is: u8,
    /// Interrupt on both edges.
    ibe: u8,
    /// Interrupt event: 1 = rising edge or high level, 0 = falling edge or low level.
    iev: u8,
    /// Interrupt enable.
    ie: u8,
    /// Raw interrupt status.
    ris: u8,
    afsel: u8,
}

impl Pl061 {
    /// A controller interrupting through `irq`.
    pub fn new(irq: IrqLine) -> Pl061 {
        Pl061 { irq, input: 0, output: 0, dir: 0, is: 0, ibe: 0, iev: 0, ie: 0, ris: 0, afsel: 0 }
    }

    /// The level of every pin: outputs as the guest drives them, inputs as set from outside.
    fn pins(&self) -> u8 {
        (self.output & self.dir) | (self.input & !self.dir)
    }

    /// Drive input `pin` high or low, as the hardware it's wired to would.
    pub fn set_input(&mut self, pin: u8, level: bool) {
        let before = self.pins();
        let bit = 1 << pin;
        if level {
            self.input |= bit;
        } else {
            self.input &= !bit;
        }
        self.detect(before);
    }

    /// Latch interrupts for pins that changed (edge-sensitive) or sit at their active
    /// level (level-sensitive), then update the interrupt line.
    fn detect(&mut self, before: u8) {
        let now = self.pins();
        let changed = before ^ now;
        let rising = changed & now;
        let falling = changed & !now;
        let edge = !self.is & ((self.ibe & changed) | (!self.ibe & ((self.iev & rising) | (!self.iev & falling))));
        let level = self.is & !(self.iev ^ now);
        self.ris |= edge | level;
        self.update();
    }

    fn update(&mut self) {
        self.irq.set(self.ris & self.ie != 0);
    }
}

impl MmioDevice for Pl061 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            0..reg::DATA_END => self.pins() & (offset >> 2) as u8,
            reg::DIR => self.dir,
            reg::IS => self.is,
            reg::IBE => self.ibe,
            reg::IEV => self.iev,
            reg::IE => self.ie,
            reg::RIS => self.ris,
            reg::MIS => self.ris & self.ie,
            reg::AFSEL => self.afsel,
            reg::ID..0x1000 => ID[((offset - reg::ID) / 4) as usize],
            _ => 0,
        };
        write_le(data, value as u64);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let value = read_le(data) as u8;
        let before = self.pins();
        match offset {
            0..reg::DATA_END => {
                let mask = (offset >> 2) as u8 & self.dir;
                self.output = (self.output & !mask) | (value & mask);
            }
            reg::DIR => self.dir = value,
            reg::IS => self.is = value,
            reg::IBE => self.ibe = value,
            reg::IEV => self.iev = value,
            reg::IE => self.ie = value,
            reg::IC => self.ris &= !value,
            reg::AFSEL => self.afsel = value,
            _ => return,
        }
        self.detect(before);
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("pl061");
        for v in [self.output, self.dir, self.is, self.ibe, self.iev, self.ie, self.ris, self.afsel] {
            w.u8(v);
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("pl061")?;
        for v in [
            &mut self.output,
            &mut self.dir,
            &mut self.is,
            &mut self.ibe,
            &mut self.iev,
            &mut self.ie,
            &mut self.ris,
            &mut self.afsel,
        ] {
            *v = r.u8()?;
        }
        self.update();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::irq::tests::line;

    fn w(g: &mut Pl061, offset: u64, value: u8) {
        g.write(offset, &[value, 0, 0, 0]);
    }

    fn r(g: &mut Pl061, offset: u64) -> u8 {
        let mut b = [0; 4];
        g.read(offset, &mut b);
        b[0]
    }

    #[test]
    fn identifies_as_pl061() {
        let (irq, _) = line(39);
        let mut g = Pl061::new(irq);
        let id: Vec<u8> = (0..8).map(|i| r(&mut g, 0xfe0 + 4 * i)).collect();
        assert_eq!(id, ID);
    }

    #[test]
    fn power_button_press_and_release_on_both_edges() {
        let (irq, sink) = line(39);
        let mut g = Pl061::new(irq);
        // What Linux's gpio-keys driver sets up: both edges, interrupt enabled.
        w(&mut g, reg::IBE, 1 << POWER_BUTTON_PIN);
        w(&mut g, reg::IE, 1 << POWER_BUTTON_PIN);

        g.set_input(POWER_BUTTON_PIN, true);
        assert!(sink.level(39), "press interrupts");
        assert_eq!(r(&mut g, 0x3fc), 1 << POWER_BUTTON_PIN, "and reads high");
        assert_eq!(r(&mut g, 0x004), 0, "pins outside the address mask read as 0");
        w(&mut g, reg::IC, 1 << POWER_BUTTON_PIN);
        assert!(!sink.level(39));

        g.set_input(POWER_BUTTON_PIN, false);
        assert!(sink.level(39), "release interrupts too");
        assert_eq!(r(&mut g, reg::MIS), 1 << POWER_BUTTON_PIN);
    }

    #[test]
    fn edge_level_and_masking() {
        let (irq, sink) = line(39);
        let mut g = Pl061::new(irq);
        // Pin 0: rising edge only. Pin 1: high level.
        w(&mut g, reg::IEV, 0b11);
        w(&mut g, reg::IS, 0b10);
        g.set_input(0, false);
        assert_eq!(r(&mut g, reg::RIS), 0);
        g.set_input(0, true);
        assert_eq!(r(&mut g, reg::RIS), 0b01);
        assert!(!sink.level(39), "masked until enabled");
        w(&mut g, reg::IE, 0b01);
        assert!(sink.level(39));
        w(&mut g, reg::IC, 0b01);
        g.set_input(0, false);
        assert_eq!(r(&mut g, reg::RIS), 0, "falling edge ignored");

        g.set_input(1, true);
        w(&mut g, reg::IC, 0b10);
        assert_eq!(r(&mut g, reg::RIS), 0b10, "a level interrupt re-latches while the level holds");
    }

    #[test]
    fn outputs_follow_the_guest() {
        let (irq, _) = line(39);
        let mut g = Pl061::new(irq);
        w(&mut g, reg::DIR, 0x0f);
        w(&mut g, 0x3fc, 0xff);
        assert_eq!(r(&mut g, 0x3fc), 0x0f, "only output pins take the write");
        w(&mut g, 0x004, 0x00); // mask = pin 0
        assert_eq!(r(&mut g, 0x3fc), 0x0e);
    }
}
