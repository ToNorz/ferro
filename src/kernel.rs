//! Virtualization.framework's Linux boot loader needs a raw ARM64 `Image`. Many distros
//! ship gzip-compressed kernels or EFI "zboot" images instead, so unwrap those first.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;

const ARM64_MAGIC: &[u8; 4] = b"ARMd";

/// Return a path to a bootable raw kernel, unpacking `kernel` into `cache` if needed.
pub fn prepare(kernel: &Path, cache: &Path) -> Result<PathBuf> {
    let data = fs::read(kernel).with_context(|| format!("reading kernel {}", kernel.display()))?;
    let image = unpack(&data).with_context(|| format!("unpacking kernel {}", kernel.display()))?;
    match image {
        None => Ok(kernel.to_owned()),
        Some(image) => {
            fs::write(cache, image)?;
            Ok(cache.to_owned())
        }
    }
}

/// `Ok(None)` if `data` is already a raw ARM64 Image.
fn unpack(data: &[u8]) -> Result<Option<Vec<u8>>> {
    if data.get(0x38..0x3c) == Some(ARM64_MAGIC) && data.get(4..8) != Some(b"zimg") {
        return Ok(None);
    }
    let payload = if data.starts_with(b"MZ") && data.get(4..8) == Some(b"zimg") {
        // EFI zboot header: u32 payload offset @8, u32 payload size @12, compression name @24.
        let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap()) as usize;
        let (off, size) = (u32_at(8), u32_at(12));
        let comp = String::from_utf8_lossy(&data[24..32]).trim_end_matches('\0').to_string();
        if comp != "gzip" {
            bail!("EFI zboot kernel uses {comp:?} compression; only gzip is supported (use EFI boot instead)");
        }
        data.get(off..off + size).context("truncated zboot image")?
    } else if data.starts_with(&[0x1f, 0x8b]) {
        data
    } else {
        bail!("not a recognized ARM64 kernel (expected a raw Image, gzip, or EFI zboot)");
    };
    let mut out = Vec::new();
    GzDecoder::new(payload).read_to_end(&mut out)?;
    if out.get(0x38..0x3c) != Some(ARM64_MAGIC) {
        bail!("decompressed kernel is not an ARM64 Image");
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    fn fake_image() -> Vec<u8> {
        let mut img = vec![0u8; 0x100];
        img[0x38..0x3c].copy_from_slice(ARM64_MAGIC);
        img
    }

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn raw_image_passes_through() {
        assert!(unpack(&fake_image()).unwrap().is_none());
    }

    #[test]
    fn gzip_image() {
        assert_eq!(unpack(&gz(&fake_image())).unwrap().unwrap(), fake_image());
    }

    #[test]
    fn zboot_image() {
        let payload = gz(&fake_image());
        let mut z = vec![0u8; 0x80];
        z[0..2].copy_from_slice(b"MZ");
        z[4..8].copy_from_slice(b"zimg");
        z[8..12].copy_from_slice(&0x80u32.to_le_bytes());
        z[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        z[24..28].copy_from_slice(b"gzip");
        z.extend_from_slice(&payload);
        assert_eq!(unpack(&z).unwrap().unwrap(), fake_image());
    }

    #[test]
    fn garbage_rejected() {
        assert!(unpack(b"hello world").is_err());
    }
}
