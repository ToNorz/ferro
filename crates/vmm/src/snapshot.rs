//! Saving a paused VM to a file and restoring it, for suspend to disk.
//!
//! The file holds, in order: a header, every vCPU's state, the GIC, each device on the bus
//! (keyed by its address, and tagged with its kind so a VM whose devices changed since it
//! was saved is refused rather than misread), the guest's counter, and guest RAM with
//! all-zero chunks left out.
//!
//! Devices write their state with [`StateWriter`] and read it back with [`StateReader`]: a
//! plain little-endian encoding, every variable-length field prefixed with its length.

use crate::{Error, Result};

/// The file's first bytes.
pub const MAGIC: &[u8; 10] = b"FERROSTATE";
/// The format version. Bumped whenever anything saved changes shape.
pub const VERSION: u32 = 3;

/// Whether `header` (a file's first bytes) is a Ferro VMM state file.
pub fn is_state_file(header: &[u8]) -> bool {
    header.starts_with(MAGIC)
}

/// Builds a state blob.
#[derive(Default)]
pub struct StateWriter {
    buf: Vec<u8>,
}

impl StateWriter {
    /// An empty blob.
    pub fn new() -> StateWriter {
        StateWriter::default()
    }

    /// The bytes written.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// A byte.
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// A boolean, as a byte.
    pub fn bool(&mut self, v: bool) {
        self.buf.push(v as u8);
    }

    /// A 16-bit value.
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// A 32-bit value.
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// A 64-bit value.
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// A signed 64-bit value.
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// A 128-bit value.
    pub fn u128(&mut self, v: u128) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// A byte string, length first.
    pub fn bytes(&mut self, v: &[u8]) {
        self.u64(v.len() as u64);
        self.buf.extend_from_slice(v);
    }

    /// A string, length first.
    pub fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
}

/// Reads a state blob, failing cleanly on anything short or malformed.
pub struct StateReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

/// A state error: the file is damaged, or doesn't fit this machine.
pub fn bad(what: impl Into<String>) -> Error {
    Error::State(what.into())
}

impl<'a> StateReader<'a> {
    /// Read `buf` from the start.
    pub fn new(buf: &'a [u8]) -> StateReader<'a> {
        StateReader { buf, pos: 0 }
    }

    /// Bytes not yet read.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(bad("the saved state ends early"));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// A byte.
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// A boolean.
    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    /// A 16-bit value.
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2 bytes")))
    }

    /// A 32-bit value.
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")))
    }

    /// A 64-bit value.
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    /// A signed 64-bit value.
    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().expect("8 bytes")))
    }

    /// A 128-bit value.
    pub fn u128(&mut self) -> Result<u128> {
        Ok(u128::from_le_bytes(self.take(16)?.try_into().expect("16 bytes")))
    }

    /// A length-prefixed byte string.
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::try_from(self.u64()?).map_err(|_| bad("a saved length is too large"))?;
        self.take(len)
    }

    /// A length-prefixed string.
    pub fn str(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| bad("a saved name isn't UTF-8"))
    }

    /// A count of items, each at least `min_size` bytes, checked against what's left so a
    /// damaged file can't make the reader allocate wildly.
    pub fn count(&mut self, min_size: usize) -> Result<usize> {
        let n = self.u64()? as usize;
        if n.saturating_mul(min_size.max(1)) > self.remaining() {
            return Err(bad("a saved count is larger than the data"));
        }
        Ok(n)
    }

    /// Read the tag a device wrote first, and check it's `expected`.
    pub fn expect_tag(&mut self, expected: &str) -> Result<()> {
        let tag = self.str()?;
        if tag != expected {
            return Err(bad(format!(
                "the saved state has a {tag} where this VM has a {expected}; its devices changed since it was suspended"
            )));
        }
        Ok(())
    }

    /// Fail unless everything was read.
    pub fn finish(&self, what: &str) -> Result<()> {
        if self.remaining() != 0 {
            return Err(bad(format!("the saved {what} has {} bytes left over", self.remaining())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_damage() {
        let mut w = StateWriter::new();
        w.str("pl011");
        w.u8(7);
        w.bool(true);
        w.u16(0x1234);
        w.u32(0xdead_beef);
        w.u64(u64::MAX);
        w.i64(-5);
        w.u128(1 << 100);
        w.bytes(b"abc");
        let bytes = w.into_bytes();

        let mut r = StateReader::new(&bytes);
        r.expect_tag("pl011").unwrap();
        assert_eq!(r.u8().unwrap(), 7);
        assert!(r.bool().unwrap());
        assert_eq!(r.u16().unwrap(), 0x1234);
        assert_eq!(r.u32().unwrap(), 0xdead_beef);
        assert_eq!(r.u64().unwrap(), u64::MAX);
        assert_eq!(r.i64().unwrap(), -5);
        assert_eq!(r.u128().unwrap(), 1 << 100);
        assert_eq!(r.bytes().unwrap(), b"abc");
        r.finish("test").unwrap();

        let mut r = StateReader::new(&bytes);
        assert!(r.expect_tag("pl031").unwrap_err().to_string().contains("devices changed"));
        let mut r = StateReader::new(&bytes[..5]);
        assert!(r.str().is_err(), "short");
        let mut huge = StateWriter::new();
        huge.u64(u64::MAX / 2);
        assert!(StateReader::new(&huge.into_bytes()).count(8).is_err());
        assert!(is_state_file(b"FERROSTATE\x01") && !is_state_file(b"vzvmsave"));
    }
}
