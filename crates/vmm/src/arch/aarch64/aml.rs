//! Just enough of an ACPI Machine Language (AML) encoder to write a DSDT: scopes, devices,
//! names, integers, strings, buffers, packages, a few methods, and resource templates.
//!
//! Each function returns the encoded bytes of one term; terms are concatenated to build
//! the body of a scope or device.

/// `PkgLength`: the length of what follows, including the encoding itself.
fn pkg_length(body_len: usize) -> Vec<u8> {
    // One byte holds lengths up to 63, including itself.
    if body_len + 1 < 64 {
        return vec![(body_len + 1) as u8];
    }
    for extra in 1..=3usize {
        let total = body_len + 1 + extra;
        if total < 1 << (4 + 8 * extra) {
            let mut out = vec![((extra as u8) << 6) | (total & 0xf) as u8];
            for i in 0..extra {
                out.push((total >> (4 + 8 * i)) as u8);
            }
            return out;
        }
    }
    panic!("AML package of {body_len} bytes is too large");
}

/// `op PkgLength body`.
fn package(op: &[u8], body: Vec<u8>) -> Vec<u8> {
    let mut out = op.to_vec();
    out.extend(pkg_length(body.len()));
    out.extend(body);
    out
}

/// A `NameSeg`: four characters, padded with `_`.
fn seg(name: &str) -> [u8; 4] {
    assert!(!name.is_empty() && name.len() <= 4, "bad AML name segment {name:?}");
    let mut s = [b'_'; 4];
    s[..name.len()].copy_from_slice(name.as_bytes());
    s
}

/// A `NameString`: `\` for the root, then dot-separated segments (`\_SB.PCI0`).
pub fn name(path: &str) -> Vec<u8> {
    let (root, rest) = match path.strip_prefix('\\') {
        Some(rest) => (true, rest),
        None => (false, path),
    };
    let mut out = Vec::new();
    if root {
        out.push(b'\\');
    }
    let segs: Vec<&str> = if rest.is_empty() { Vec::new() } else { rest.split('.').collect() };
    match segs.len() {
        0 => out.push(0), // NullName
        1 => {}
        2 => out.push(0x2e), // DualNamePrefix
        n => {
            out.push(0x2f); // MultiNamePrefix
            out.push(n as u8);
        }
    }
    for s in segs {
        out.extend(seg(s));
    }
    out
}

/// An integer, in the shortest encoding.
pub fn int(v: u64) -> Vec<u8> {
    match v {
        0 => vec![0x00],
        1 => vec![0x01],
        v if v <= 0xff => vec![0x0a, v as u8],
        v if v <= 0xffff => [&[0x0b][..], &(v as u16).to_le_bytes()].concat(),
        v if v <= 0xffff_ffff => [&[0x0c][..], &(v as u32).to_le_bytes()].concat(),
        v => [&[0x0e][..], &v.to_le_bytes()].concat(),
    }
}

/// A string.
pub fn string(s: &str) -> Vec<u8> {
    let mut out = vec![0x0d];
    out.extend(s.as_bytes());
    out.push(0);
    out
}

/// A compressed EISA ID, such as `PNP0A08`, as an integer.
pub fn eisa_id(id: &str) -> Vec<u8> {
    let b = id.as_bytes();
    assert_eq!(b.len(), 7, "EISA IDs are seven characters");
    let c = |i: usize| (b[i] - b'@') as u32 & 0x1f;
    let h = |i: usize| (b[i] as char).to_digit(16).expect("hex digit");
    let v = (c(0) << 26) | (c(1) << 21) | (c(2) << 16) | (h(3) << 12) | (h(4) << 8) | (h(5) << 4) | h(6);
    // Stored big-endian, as a DWord.
    let mut out = vec![0x0c];
    out.extend(v.swap_bytes().to_le_bytes());
    out
}

/// `Name(name, value)`.
pub fn name_def(n: &str, value: Vec<u8>) -> Vec<u8> {
    let mut out = vec![0x08];
    out.extend(name(n));
    out.extend(value);
    out
}

/// `Scope(name) { body }`.
pub fn scope(n: &str, body: Vec<u8>) -> Vec<u8> {
    package(&[0x10], [name(n), body].concat())
}

/// `Device(name) { body }`.
pub fn device(n: &str, body: Vec<u8>) -> Vec<u8> {
    package(&[0x5b, 0x82], [name(n), body].concat())
}

/// `Method(name, args) { body }`, not serialized.
pub fn method(n: &str, args: u8, body: Vec<u8>) -> Vec<u8> {
    package(&[0x14], [name(n), vec![args & 7], body].concat())
}

/// `Return(Arg<n>)`.
pub fn return_arg(n: u8) -> Vec<u8> {
    vec![0xa4, 0x68 + n]
}

/// `Buffer() { bytes }`.
pub fn buffer(bytes: &[u8]) -> Vec<u8> {
    package(&[0x11], [int(bytes.len() as u64), bytes.to_vec()].concat())
}

/// `Package() { elements }`.
pub fn pkg(elements: Vec<Vec<u8>>) -> Vec<u8> {
    let mut body = vec![elements.len() as u8];
    for e in elements {
        body.extend(e);
    }
    package(&[0x12], body)
}

/// Resource descriptors for `_CRS`, ended with an end tag and wrapped in a buffer.
pub fn resources(descriptors: Vec<Vec<u8>>) -> Vec<u8> {
    let mut bytes: Vec<u8> = descriptors.concat();
    bytes.extend([0x79, 0x00]);
    buffer(&bytes)
}

/// `Memory32Fixed(ReadWrite, base, length)`.
pub fn memory32_fixed(base: u32, length: u32) -> Vec<u8> {
    let mut d = vec![0x86, 9, 0, 1];
    d.extend(base.to_le_bytes());
    d.extend(length.to_le_bytes());
    d
}

/// `Interrupt(ResourceConsumer, Level, ActiveHigh, Exclusive) { gsiv }`.
pub fn interrupt(gsiv: u32) -> Vec<u8> {
    let mut d = vec![0x89, 6, 0, 0b0001, 1];
    d.extend(gsiv.to_le_bytes());
    d
}

/// `WordBusNumber(ResourceProducer, MinFixed, MaxFixed, PosDecode, …, first..=last)`.
pub fn word_bus_number(first: u16, last: u16) -> Vec<u8> {
    let mut d = vec![0x88, 13, 0, 2, 0b1100, 0];
    for v in [0, first, last, 0, last - first + 1] {
        d.extend(v.to_le_bytes());
    }
    d
}

/// `QWordMemory(ResourceProducer, PosDecode, MinFixed, MaxFixed, NonCacheable, ReadWrite,
/// …, base..base+length, translation 0)`.
pub fn qword_memory(base: u64, length: u64) -> Vec<u8> {
    let mut d = vec![0x8a, 43, 0, 0, 0b1100, 0b0001];
    for v in [0, base, base + length - 1, 0, length] {
        d.extend(v.to_le_bytes());
    }
    d
}

/// `QWordIO(ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange, 0..length,
/// TypeTranslation at cpu_base)`: I/O ports the CPU reaches as memory at `cpu_base`.
pub fn qword_io_translated(length: u64, cpu_base: u64) -> Vec<u8> {
    let mut d = vec![0x8a, 43, 0, 1, 0b1100, 0b0011_0000 | 0b11];
    for v in [0, 0, length - 1, cpu_base, length] {
        d.extend(v.to_le_bytes());
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_names_numbers_and_lengths() {
        assert_eq!(name("\\_SB"), b"\\_SB_");
        assert_eq!(name("\\_SB.PCI0"), b"\\\x2e_SB_PCI0");
        assert_eq!(name("COM0"), b"COM0");
        assert_eq!(int(0), [0]);
        assert_eq!(int(0x1234), [0x0b, 0x34, 0x12]);
        assert_eq!(int(0x1_0000_0000), [0x0e, 0, 0, 0, 0, 1, 0, 0, 0]);
        // PNP0A08 compresses to 0x080AD041, stored as 41 D0 0A 08.
        assert_eq!(eisa_id("PNP0A08"), [0x0c, 0x41, 0xd0, 0x0a, 0x08]);
        assert_eq!(pkg_length(10), [11]);
        // 100 bytes of body: two-byte encoding, total 102 = 0x66.
        assert_eq!(pkg_length(100), [0x40 | 0x6, 0x6]);
        assert_eq!(string("ab"), [0x0d, b'a', b'b', 0]);
        assert_eq!(method("_OSC", 4, return_arg(3)), [0x14, 0x08, b'_', b'O', b'S', b'C', 4, 0xa4, 0x6b]);
        assert_eq!(memory32_fixed(0x0900_0000, 0x1000).len(), 12);
        assert_eq!(qword_memory(0x1000_0000, 0x1000).len(), 46);
        assert_eq!(word_bus_number(0, 15).len(), 16);
    }
}
