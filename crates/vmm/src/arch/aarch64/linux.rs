//! Loading an ARM64 Linux kernel `Image`, following the kernel's boot protocol
//! (`Documentation/arch/arm64/booting.rst`).
//!
//! The image has a 64-byte header giving the offset it must sit at from a 2 MiB aligned
//! base, and how much memory it occupies once running (including its BSS). The device tree
//! goes at the top of RAM, and the initrd just below it.

use crate::memory::GuestMemory;
use crate::{Error, Result};

/// `ARM\x64`, at offset 56 of every ARM64 Image.
const MAGIC: &[u8; 4] = b"ARMd";
/// The size of the Image header.
const HEADER_SIZE: usize = 64;
/// Images from before Linux 3.17 have no size in their header and assume this offset.
const LEGACY_TEXT_OFFSET: u64 = 0x8_0000;
/// The kernel's base must be 2 MiB aligned, and the device tree must not cross a 2 MiB
/// boundary, so it gets a 2 MiB slot of its own.
const ALIGN_2M: u64 = 2 << 20;
/// The most space the device tree may use.
pub const DTB_MAX_SIZE: u64 = ALIGN_2M;
/// The initrd's alignment: the largest page size an ARM64 kernel can use.
const INITRD_ALIGN: u64 = 64 << 10;

/// The fields of an Image header the loader needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    /// Where the image goes, relative to a 2 MiB aligned base.
    pub text_offset: u64,
    /// How much memory the running kernel occupies from its load address.
    pub image_size: u64,
}

impl ImageHeader {
    /// Parse and check the header of `image`.
    pub fn parse(image: &[u8]) -> Result<ImageHeader> {
        if image.len() < HEADER_SIZE || &image[56..60] != MAGIC {
            return Err(Error::Kernel(
                "not an ARM64 Linux Image (gzip and EFI zboot kernels must be unpacked first)".into(),
            ));
        }
        let u64_at = |o: usize| u64::from_le_bytes(image[o..o + 8].try_into().expect("8 bytes"));
        let (text_offset, image_size) = match u64_at(16) {
            0 => (LEGACY_TEXT_OFFSET, image.len() as u64),
            size => (u64_at(8), size.max(image.len() as u64)),
        };
        if text_offset >= ALIGN_2M {
            return Err(Error::Kernel(format!("unexpected text_offset {text_offset:#x} in the Image header")));
        }
        Ok(ImageHeader { text_offset, image_size })
    }
}

/// Where everything ended up in guest memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootLayout {
    /// The kernel's entry point: its load address.
    pub entry: u64,
    /// One past the last byte the running kernel uses.
    pub kernel_end: u64,
    /// Where the device tree goes; its slot is [`DTB_MAX_SIZE`] bytes.
    pub dtb: u64,
    /// The initrd's guest address range, if there is one.
    pub initrd: Option<(u64, u64)>,
}

/// Copy `image` and `initrd` into guest RAM and decide where the device tree goes.
pub fn load(mem: &GuestMemory, image: &[u8], initrd: Option<&[u8]>) -> Result<BootLayout> {
    let header = ImageHeader::parse(image)?;
    // RAM starts 1 GiB aligned (see layout.rs), so it's a valid 2 MiB aligned base.
    debug_assert_eq!(mem.base() % ALIGN_2M, 0);
    let entry = mem.base() + header.text_offset;
    let kernel_end = entry + header.image_size;

    let dtb = mem.end().checked_sub(DTB_MAX_SIZE).map(|a| a & !(ALIGN_2M - 1)).unwrap_or(0);
    if dtb < kernel_end {
        return Err(Error::Kernel(format!(
            "a {} MiB kernel doesn't fit in {} MiB of RAM",
            header.image_size >> 20,
            mem.size() >> 20
        )));
    }

    let initrd = match initrd {
        None => None,
        Some(data) => {
            let len = data.len() as u64;
            let start = dtb.checked_sub(len).map(|a| a & !(INITRD_ALIGN - 1)).filter(|&a| a >= kernel_end);
            let start = start.ok_or_else(|| {
                Error::Kernel(format!(
                    "the kernel and a {} MiB initrd don't fit in {} MiB of RAM",
                    len >> 20,
                    mem.size() >> 20
                ))
            })?;
            mem.write(start, data)?;
            Some((start, start + len))
        }
    };

    mem.write(entry, image)?;
    Ok(BootLayout { entry, kernel_end, dtb, initrd })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::RAM_BASE;

    /// A minimal Image: a header and some "code".
    pub(crate) fn fake_image(text_offset: u64, image_size: u64, len: usize) -> Vec<u8> {
        let mut img = vec![0xaa; len.max(HEADER_SIZE)];
        img[8..16].copy_from_slice(&text_offset.to_le_bytes());
        img[16..24].copy_from_slice(&image_size.to_le_bytes());
        img[56..60].copy_from_slice(MAGIC);
        img
    }

    fn ram(mib: u64) -> GuestMemory {
        GuestMemory::new(RAM_BASE, mib << 20).unwrap()
    }

    #[test]
    fn header_fields() {
        let h = ImageHeader::parse(&fake_image(0, 0x200_0000, 4096)).unwrap();
        assert_eq!(h, ImageHeader { text_offset: 0, image_size: 0x200_0000 });
        let legacy = ImageHeader::parse(&fake_image(0x1234, 0, 4096)).unwrap();
        assert_eq!(legacy, ImageHeader { text_offset: 0x8_0000, image_size: 4096 });
        assert!(ImageHeader::parse(b"not a kernel").is_err());
        assert!(ImageHeader::parse(&fake_image(4 << 20, 4096, 4096)).is_err());
    }

    #[test]
    fn places_kernel_initrd_and_dtb() {
        let mem = ram(256);
        let image = fake_image(0, 0x100_0000, 8192);
        let initrd = vec![0x55; 3 << 20];
        let l = load(&mem, &image, Some(&initrd)).unwrap();
        assert_eq!(l.entry, RAM_BASE);
        assert_eq!(l.kernel_end, RAM_BASE + 0x100_0000);
        assert_eq!(l.dtb, mem.end() - DTB_MAX_SIZE);
        let (start, end) = l.initrd.unwrap();
        assert!(start >= l.kernel_end && end <= l.dtb && start % INITRD_ALIGN == 0);
        assert_eq!(end - start, initrd.len() as u64);

        let mut buf = vec![0; image.len()];
        mem.read(l.entry, &mut buf).unwrap();
        assert_eq!(buf, image);
        assert_eq!(mem.read_u32(start).unwrap(), 0x5555_5555);
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let mem = ram(16);
        assert!(load(&mem, &fake_image(0, 15 << 20, 4096), None).is_err());
        let err = load(&mem, &fake_image(0, 4 << 20, 4096), Some(&vec![0; 12 << 20])).unwrap_err();
        assert!(err.to_string().contains("initrd"), "{err}");
    }
}
