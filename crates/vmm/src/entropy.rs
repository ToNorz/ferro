//! Random bytes from the host, for the device tree's seeds and the virtio entropy device.

use crate::{Error, Result};

/// Fill `buf` with random bytes from the operating system.
pub fn fill(buf: &mut [u8]) -> Result<()> {
    // getentropy hands out at most 256 bytes per call.
    for chunk in buf.chunks_mut(256) {
        // SAFETY: `chunk` is valid for writes of its length, which is at most 256.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            return Err(Error::Os { context: "reading host entropy", source: std::io::Error::last_os_error() });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn fills_large_buffers() {
        let mut buf = vec![0u8; 1000];
        super::fill(&mut buf).unwrap();
        assert!(buf.iter().any(|&b| b != 0));
        assert!(buf[900..].iter().any(|&b| b != 0), "every chunk is filled");
    }
}
