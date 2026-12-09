//! An Arm PL011 UART: the guest's serial console (`ttyAMA0`).
//!
//! Output goes straight to a host writer, so the transmit FIFO is always empty and the
//! transmit interrupt fires after every character, which keeps Linux's driver sending.
//! Input arrives through [`Pl011::queue_input`] and raises the receive interrupt.

use std::collections::VecDeque;
use std::io::Write;

use super::bus::MmioDevice;
use super::irq::IrqLine;
use super::{read_le, write_le};
use crate::Result;
use crate::snapshot::{StateReader, StateWriter};

mod reg {
    pub const DR: u64 = 0x000;
    pub const RSR: u64 = 0x004;
    pub const FR: u64 = 0x018;
    pub const ILPR: u64 = 0x020;
    pub const IBRD: u64 = 0x024;
    pub const FBRD: u64 = 0x028;
    pub const LCR_H: u64 = 0x02c;
    pub const CR: u64 = 0x030;
    pub const IFLS: u64 = 0x034;
    pub const IMSC: u64 = 0x038;
    pub const RIS: u64 = 0x03c;
    pub const MIS: u64 = 0x040;
    pub const ICR: u64 = 0x044;
    pub const DMACR: u64 = 0x048;
    pub const ID: u64 = 0xfe0;
}

/// Flag register bits.
mod flag {
    pub const RXFE: u32 = 1 << 4;
    pub const TXFE: u32 = 1 << 7;
}

/// Interrupt bits, shared by IMSC, RIS, MIS and ICR.
mod int {
    pub const RX: u32 = 1 << 4;
    pub const TX: u32 = 1 << 5;
    pub const RX_TIMEOUT: u32 = 1 << 6;
}

/// `UARTPeriphID0`–`3` and `UARTPCellID0`–`3`, which Linux's AMBA bus reads to match the
/// driver: a PL011 revision r1p5.
const ID_REGS: [u8; 8] = [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// The serial port.
pub struct Pl011 {
    output: Box<dyn Write + Send>,
    input: VecDeque<u8>,
    irq: IrqLine,
    /// Raw interrupt status (RIS).
    raised: u32,
    /// Interrupt mask (IMSC): which raised interrupts reach the line.
    mask: u32,
    /// Registers the driver configures and reads back, which change nothing here.
    ilpr: u32,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    dmacr: u32,
}

impl Pl011 {
    /// A serial port writing guest output to `output` and interrupting through `irq`.
    pub fn new(output: Box<dyn Write + Send>, irq: IrqLine) -> Pl011 {
        Pl011 {
            output,
            input: VecDeque::new(),
            irq,
            raised: 0,
            mask: 0,
            ilpr: 0,
            ibrd: 0,
            fbrd: 0,
            lcr_h: 0,
            // Transmit and receive enabled, as firmware would leave it.
            cr: 0x300,
            ifls: 0x12,
            dmacr: 0,
        }
    }

    /// Characters typed on the host, for the guest to read.
    pub fn queue_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.input.extend(bytes);
        self.raised |= int::RX;
        self.update_irq();
    }

    fn update_irq(&self) {
        self.irq.set(self.raised & self.mask != 0);
    }

    fn read_reg(&mut self, offset: u64) -> u32 {
        match offset {
            reg::DR => {
                let byte = self.input.pop_front().unwrap_or(0);
                if self.input.is_empty() {
                    self.raised &= !(int::RX | int::RX_TIMEOUT);
                    self.update_irq();
                }
                byte as u32
            }
            reg::RSR => 0,
            reg::FR => flag::TXFE | if self.input.is_empty() { flag::RXFE } else { 0 },
            reg::ILPR => self.ilpr,
            reg::IBRD => self.ibrd,
            reg::FBRD => self.fbrd,
            reg::LCR_H => self.lcr_h,
            reg::CR => self.cr,
            reg::IFLS => self.ifls,
            reg::IMSC => self.mask,
            reg::RIS => self.raised,
            reg::MIS => self.raised & self.mask,
            reg::DMACR => self.dmacr,
            reg::ID.. => ID_REGS.get(((offset - reg::ID) / 4) as usize).copied().unwrap_or(0) as u32,
            _ => 0,
        }
    }

    fn write_reg(&mut self, offset: u64, value: u32) {
        match offset {
            reg::DR => {
                // A console that can't be written to mustn't stop the guest.
                let _ = self.output.write_all(&[value as u8]).and_then(|()| self.output.flush());
                self.raised |= int::TX;
            }
            reg::ILPR => self.ilpr = value,
            reg::IBRD => self.ibrd = value,
            reg::FBRD => self.fbrd = value,
            reg::LCR_H => self.lcr_h = value,
            reg::CR => self.cr = value,
            reg::IFLS => self.ifls = value,
            reg::IMSC => self.mask = value & 0x7ff,
            reg::ICR => self.raised &= !value,
            reg::DMACR => self.dmacr = value,
            _ => return,
        }
        self.update_irq();
    }
}

impl MmioDevice for Pl011 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = self.read_reg(offset);
        write_le(data, value as u64);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        self.write_reg(offset, read_le(data) as u32);
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("pl011");
        for v in [self.raised, self.mask, self.ilpr, self.ibrd, self.fbrd, self.lcr_h, self.cr, self.ifls, self.dmacr] {
            w.u32(v);
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("pl011")?;
        for v in [
            &mut self.raised,
            &mut self.mask,
            &mut self.ilpr,
            &mut self.ibrd,
            &mut self.fbrd,
            &mut self.lcr_h,
            &mut self.cr,
            &mut self.ifls,
            &mut self.dmacr,
        ] {
            *v = r.u32()?;
        }
        self.update_irq();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::devices::irq::tests::line;

    /// A writer whose output tests can read.
    #[derive(Clone, Default)]
    pub(crate) struct SharedBuf(pub Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn uart() -> (Pl011, SharedBuf, Arc<crate::devices::irq::tests::RecordingSink>) {
        let out = SharedBuf::default();
        let (irq, sink) = line(33);
        (Pl011::new(Box::new(out.clone()), irq), out, sink)
    }

    fn w(u: &mut Pl011, offset: u64, value: u32) {
        u.write(offset, &value.to_le_bytes());
    }

    fn r(u: &mut Pl011, offset: u64) -> u32 {
        let mut b = [0; 4];
        u.read(offset, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn transmits_and_raises_tx() {
        let (mut u, out, sink) = uart();
        for b in b"hi\n" {
            w(&mut u, reg::DR, *b as u32);
        }
        assert_eq!(&*out.0.lock().unwrap(), b"hi\n");
        assert!(!sink.level(33), "TX is masked");
        w(&mut u, reg::IMSC, int::TX);
        assert!(sink.level(33));
        w(&mut u, reg::ICR, int::TX);
        assert!(!sink.level(33));
        assert_eq!(r(&mut u, reg::FR) & flag::TXFE, flag::TXFE);
    }

    #[test]
    fn receives_input() {
        let (mut u, _, sink) = uart();
        w(&mut u, reg::IMSC, int::RX | int::RX_TIMEOUT);
        assert_eq!(r(&mut u, reg::FR) & flag::RXFE, flag::RXFE);
        u.queue_input(b"ok");
        assert!(sink.level(33));
        assert_eq!(r(&mut u, reg::FR) & flag::RXFE, 0);
        assert_eq!(r(&mut u, reg::DR), b'o' as u32);
        assert!(sink.level(33), "still a byte left");
        assert_eq!(r(&mut u, reg::DR), b'k' as u32);
        assert!(!sink.level(33));
        assert_eq!(r(&mut u, reg::MIS), 0);
    }

    #[test]
    fn identifies_as_pl011() {
        let (mut u, _, _) = uart();
        let ids: Vec<u32> = (0..8).map(|i| r(&mut u, 0xfe0 + 4 * i)).collect();
        assert_eq!(ids, [0x11, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1]);
        w(&mut u, reg::IBRD, 13);
        assert_eq!(r(&mut u, reg::IBRD), 13);
    }
}
