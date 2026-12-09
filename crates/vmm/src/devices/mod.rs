//! Device models: what the guest finds on its bus.

pub mod bus;
pub mod fw_cfg;
pub mod gic;
pub mod irq;
pub mod nvme;
pub mod pci;
pub mod pflash;
pub mod pl011;
pub mod pl031;
pub mod pl061;
pub mod ramfb;
pub mod usb;
pub mod usb_storage;
pub mod virtio;
pub mod xhci;

/// The little-endian value of a 1 to 8 byte register access.
pub(crate) fn read_le(data: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    let n = data.len().min(8);
    bytes[..n].copy_from_slice(&data[..n]);
    u64::from_le_bytes(bytes)
}

/// Fill a 1 to 8 byte register access with the low bytes of `value`, little-endian.
pub(crate) fn write_le(data: &mut [u8], value: u64) {
    let n = data.len().min(8);
    data[..n].copy_from_slice(&value.to_le_bytes()[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_endian_access_helpers() {
        assert_eq!(read_le(&[0x78, 0x56, 0x34, 0x12]), 0x1234_5678);
        assert_eq!(read_le(&[0xff]), 0xff);
        let mut b = [0; 2];
        write_le(&mut b, 0xaabb_ccdd);
        assert_eq!(b, [0xdd, 0xcc]);
    }
}
