//! ramfb: a framebuffer in guest RAM that the firmware draws into, as on QEMU's `virt`
//! board. EDK2's `QemuRamfbDxe` allocates it, writes where it is and its format to the
//! `fw_cfg` file `etc/ramfb`, and draws its console and GRUB's menu into it.
//!
//! The firmware never says when it has drawn, so a VMM thread copies the framebuffer onto
//! the [`Screen`] a few dozen times a second, but only until the guest's virtio-gpu driver
//! shows something of its own: from then on the GPU owns the screen.

use std::sync::Mutex;

use crate::display::{MAX_SIZE, Screen};
use crate::memory::GuestMemory;

/// The size of the `etc/ramfb` file: `struct RAMFBCfg`, big-endian.
pub const CONFIG_LEN: usize = 28;
/// DRM fourcc `XR24`: 32-bit little-endian XRGB, the only format the firmware uses and the
/// screen's own.
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Config {
    addr: u64,
    width: u32,
    height: u32,
    stride: u32,
}

impl Config {
    fn parse(b: &[u8]) -> Option<Config> {
        let be32 = |o: usize| u32::from_be_bytes(b[o..o + 4].try_into().unwrap());
        if b.len() < CONFIG_LEN {
            return None;
        }
        let addr = u64::from_be_bytes(b[0..8].try_into().unwrap());
        let (fourcc, width, height, stride) = (be32(8), be32(16), be32(20), be32(24));
        let ok = fourcc == XRGB8888
            && (1..=MAX_SIZE.0).contains(&width)
            && (1..=MAX_SIZE.1).contains(&height)
            && stride >= width * 4;
        if !ok {
            log::warn!("ramfb: unsupported framebuffer {width}x{height}, stride {stride}, format {fourcc:#x}");
            return None;
        }
        Some(Config { addr, width, height, stride })
    }
}

/// The firmware's framebuffer, once it has said where it is.
#[derive(Default)]
pub struct Ramfb {
    config: Mutex<Option<Config>>,
}

impl Ramfb {
    /// The firmware wrote `etc/ramfb`.
    pub fn configure(&self, data: &[u8]) {
        let config = Config::parse(data);
        if let Some(c) = config {
            log::debug!("ramfb: {}x{} at {:#x}", c.width, c.height, c.addr);
        }
        *self.config.lock().expect("ramfb lock poisoned") = config;
    }

    /// Copy the framebuffer onto `screen`, unless the guest's GPU has taken it over or the
    /// picture hasn't changed.
    pub fn refresh(&self, mem: &GuestMemory, screen: &Screen) {
        if screen.gpu_active() {
            return;
        }
        let Some(c) = *self.config.lock().expect("ramfb lock poisoned") else { return };
        let row = c.width as usize * 4;
        let mut pixels = vec![0u8; row * c.height as usize];
        for (y, line) in pixels.chunks_exact_mut(row).enumerate() {
            if mem.read(c.addr + y as u64 * c.stride as u64, line).is_err() {
                return;
            }
        }
        let mut frame = screen.frame();
        if (frame.width, frame.height) == (c.width, c.height) && frame.pixels == pixels {
            return;
        }
        frame.width = c.width;
        frame.height = c.height;
        frame.pixels = pixels;
        drop(frame);
        screen.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::RAM_BASE;

    fn config(addr: u64, w: u32, h: u32, stride: u32, fourcc: u32) -> Vec<u8> {
        let mut b = addr.to_be_bytes().to_vec();
        for v in [fourcc, 0, w, h, stride] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b
    }

    #[test]
    fn shows_the_framebuffer_until_the_gpu_takes_over() {
        let mem = GuestMemory::new(RAM_BASE, 1 << 20).unwrap();
        let screen = Screen::new(640, 480);
        let fb = Ramfb::default();
        fb.refresh(&mem, &screen);
        assert_eq!(screen.with_frame(|f| f.width), 0, "nothing until configured");

        // 2x2 pixels with an 12-byte stride: rows of 8 bytes of picture and 4 of padding.
        let addr = RAM_BASE + 0x1000;
        mem.write(addr, &[1, 1, 1, 0, 2, 2, 2, 0, 9, 9, 9, 9]).unwrap();
        mem.write(addr + 12, &[3, 3, 3, 0, 4, 4, 4, 0]).unwrap();
        fb.configure(&config(addr, 2, 2, 12, XRGB8888));
        fb.refresh(&mem, &screen);
        let g = screen.generation();
        screen.with_frame(|f| {
            assert_eq!((f.width, f.height), (2, 2));
            assert_eq!(f.pixels, [1, 1, 1, 0, 2, 2, 2, 0, 3, 3, 3, 0, 4, 4, 4, 0]);
        });
        fb.refresh(&mem, &screen);
        assert_eq!(screen.generation(), g, "unchanged pictures aren't redrawn");

        screen.set_gpu_active(true);
        mem.write(addr, &[7; 4]).unwrap();
        fb.refresh(&mem, &screen);
        assert_eq!(screen.with_frame(|f| f.pixels[0]), 1, "the GPU owns the screen now");
    }

    #[test]
    fn refuses_formats_it_cant_show() {
        let fb = Ramfb::default();
        fb.configure(&config(RAM_BASE, 2, 2, 8, u32::from_le_bytes(*b"RG16")));
        assert!(fb.config.lock().unwrap().is_none());
        fb.configure(&config(RAM_BASE, 2, 2, 4, XRGB8888));
        assert!(fb.config.lock().unwrap().is_none(), "stride too small");
    }
}
