//! An Arm PL031 real-time clock: gives the guest the wall-clock time at boot.
//!
//! The data register counts seconds since the Unix epoch, from the host's clock plus
//! whatever offset the guest sets by writing the load register. The alarm isn't
//! implemented; Linux doesn't need it to keep time.

use std::time::{SystemTime, UNIX_EPOCH};

use super::bus::MmioDevice;
use super::{read_le, write_le};
use crate::Result;
use crate::snapshot::{StateReader, StateWriter};

mod reg {
    pub const DR: u64 = 0x000;
    pub const MR: u64 = 0x004;
    pub const LR: u64 = 0x008;
    pub const CR: u64 = 0x00c;
    pub const IMSC: u64 = 0x010;
    pub const RIS: u64 = 0x014;
    pub const MIS: u64 = 0x018;
    pub const ID: u64 = 0xfe0;
}

/// `RTCPeriphID0`–`3` and `RTCPCellID0`–`3`.
const ID_REGS: [u8; 8] = [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];

/// The clock.
pub struct Pl031 {
    /// Added to the host's time: what the guest set minus the host time when it did.
    offset: i64,
    match_value: u32,
    mask: u32,
    now: fn() -> i64,
}

fn host_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl Pl031 {
    /// A clock that reads the host's time.
    pub fn new() -> Pl031 {
        Pl031 { offset: 0, match_value: 0, mask: 0, now: host_now }
    }

    fn seconds(&self) -> u32 {
        ((self.now)() + self.offset) as u32
    }
}

impl Default for Pl031 {
    fn default() -> Self {
        Pl031::new()
    }
}

impl MmioDevice for Pl031 {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        let value = match offset {
            reg::DR => self.seconds(),
            reg::MR => self.match_value,
            reg::LR => self.seconds(),
            reg::CR => 1, // Always running.
            reg::IMSC => self.mask,
            reg::RIS | reg::MIS => 0,
            reg::ID.. => ID_REGS.get(((offset - reg::ID) / 4) as usize).copied().unwrap_or(0) as u32,
            _ => 0,
        };
        write_le(data, value as u64);
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let value = read_le(data) as u32;
        match offset {
            reg::LR => self.offset = value as i64 - (self.now)(),
            reg::MR => self.match_value = value,
            reg::IMSC => self.mask = value & 1,
            _ => {}
        }
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("pl031");
        w.i64(self.offset);
        w.u32(self.match_value);
        w.u32(self.mask);
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("pl031")?;
        // The offset is from the host's clock, so the guest's time keeps going while it's
        // suspended, as a real machine's clock would.
        self.offset = r.i64()?;
        self.match_value = r.u32()?;
        self.mask = r.u32()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(rtc: &mut Pl031, offset: u64) -> u32 {
        let mut b = [0; 4];
        rtc.read(offset, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn reads_host_time_and_keeps_guest_offset() {
        let mut rtc = Pl031 { now: || 1_000_000, ..Pl031::new() };
        assert_eq!(read(&mut rtc, reg::DR), 1_000_000);
        rtc.write(reg::LR, &500u32.to_le_bytes());
        assert_eq!(read(&mut rtc, reg::DR), 500);
        assert_eq!(read(&mut rtc, reg::CR), 1);
        assert_eq!(read(&mut rtc, 0xfe0), 0x31);
    }

    #[test]
    fn real_clock_is_recent() {
        let mut rtc = Pl031::new();
        assert!(read(&mut rtc, reg::DR) > 1_700_000_000);
    }
}
