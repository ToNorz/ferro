//! ramfb: a framebuffer in guest RAM that the firmware draws into, as on QEMU's `virt`
//! board. EDK2's `QemuRamfbDxe` allocates it, writes where it is and its format to the
//! `fw_cfg` file `etc/ramfb`, and draws its console and GRUB's menu into it.
//!
//! Firmware and Linux's text console draw here without notifying us. Poll less often
//! while the desktop uses virtio-gpu, watching for a switch back to the console.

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
    /// Last GPU generation and firmware pixels sampled while the desktop was visible.
    probe: Mutex<Option<(u64, Vec<u8>)>>,
    /// The firmware's logo, as it first drew it, while the screen still shows it.
    logo: Mutex<Option<Logo>>,
}

/// Where the firmware's logo is and what it looks like: a small, centred picture, drawn
/// first. While it's still there (with only boot progress below it), the guest has shown
/// nothing of its own.
struct Logo {
    width: u32,
    height: u32,
    /// Its bounds: left, top, right, bottom (exclusive).
    rect: (usize, usize, usize, usize),
    pixels: Vec<u8>,
}

/// The bottom fifth of the screen is left out of the logo area: firmware shows boot
/// progress there.
fn logo_area_height(height: u32) -> usize {
    height as usize * 4 / 5
}

/// The bounds of the lit pixels in the top `rows` rows of a `width`-pixel-wide frame.
fn lit_bounds(pixels: &[u8], width: u32, rows: usize) -> Option<(usize, usize, usize, usize)> {
    let row_len = width as usize * 4;
    let mut bounds: Option<(usize, usize, usize, usize)> = None;
    for (y, row) in pixels.chunks_exact(row_len).take(rows).enumerate() {
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            if crate::display::lit(px) {
                let b = bounds.get_or_insert((x, y, x + 1, y + 1));
                *b = (b.0.min(x), b.1.min(y), b.2.max(x + 1), b.3.max(y + 1));
            }
        }
    }
    bounds
}

fn region(pixels: &[u8], width: u32, (x0, y0, x1, y1): (usize, usize, usize, usize)) -> Vec<u8> {
    let row_len = width as usize * 4;
    (y0..y1).flat_map(|y| pixels[y * row_len + x0 * 4..y * row_len + x1 * 4].iter().copied()).collect()
}

impl Ramfb {
    /// The firmware wrote `etc/ramfb`.
    pub fn configure(&self, data: &[u8]) {
        let config = Config::parse(data);
        if let Some(c) = config {
            log::debug!("ramfb: {}x{} at {:#x}", c.width, c.height, c.addr);
        }
        *self.config.lock().expect("ramfb lock poisoned") = config;
        *self.probe.lock().expect("ramfb lock poisoned") = None;
    }

    /// Whether `pixels` still show the firmware's logo (or nothing at all). The first small
    /// drawing is taken to be the logo; text the firmware prints around it ("loading the boot
    /// option") doesn't count, but once the logo's area changes (a boot menu clears the
    /// screen), or the first drawing is something big, it's the guest's own picture.
    fn only_logo(&self, pixels: &[u8], width: u32, height: u32) -> bool {
        let rows = logo_area_height(height);
        let mut logo = self.logo.lock().expect("ramfb lock poisoned");
        match &*logo {
            None => {
                let Some(rect) = lit_bounds(pixels, width, rows) else { return true };
                if rect.2 - rect.0 > width as usize / 2 || rect.3 - rect.1 > rows / 2 {
                    return false;
                }
                *logo = Some(Logo { width, height, rect, pixels: region(pixels, width, rect) });
                true
            }
            Some(l) => (l.width, l.height) == (width, height) && region(pixels, width, l.rect) == l.pixels,
        }
    }

    /// Copy new console output onto `screen` unless the GPU is drawing.
    pub fn refresh(&self, mem: &GuestMemory, screen: &Screen) {
        let generation = screen.generation();
        let Some(c) = *self.config.lock().expect("ramfb lock poisoned") else { return };
        // Skip the memory copy while the desktop is updating.
        let mut probe = self.probe.lock().expect("ramfb lock poisoned");
        if screen.gpu_active() && probe.as_ref().is_none_or(|(g, _)| *g != generation) {
            *probe = Some((generation, Vec::new()));
            return;
        }
        let row = c.width as usize * 4;
        let mut pixels = vec![0u8; row * c.height as usize];
        for (y, line) in pixels.chunks_exact_mut(row).enumerate() {
            if mem.read(c.addr + y as u64 * c.stride as u64, line).is_err() {
                return;
            }
        }
        // A VT switch can leave the last desktop image on the GPU indefinitely.
        // Only follow fresh console output while that image is stationary. A
        // stale boot menu or clearing the console on entry to X mustn't win.
        if screen.gpu_active() {
            let changed = probe.as_ref().is_some_and(|(_, old)| !old.is_empty() && *old != pixels);
            if !changed || !pixels.as_chunks::<4>().0.iter().any(|p| crate::display::lit(p)) {
                *probe = Some((generation, pixels));
                return;
            }
        }
        *probe = None;
        drop(probe);
        let mut frame = screen.frame();
        // The GPU may have drawn while we were copying guest RAM.
        if screen.generation() != generation {
            return;
        }
        screen.set_gpu_active(false);
        if (frame.width, frame.height) == (c.width, c.height) && frame.pixels == pixels {
            return;
        }
        if screen.splash() && !self.only_logo(&pixels, c.width, c.height) {
            screen.set_splash(false);
        }
        frame.width = c.width;
        frame.height = c.height;
        frame.pixels = pixels;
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
    fn only_fresh_console_output_replaces_an_idle_desktop() {
        let mem = GuestMemory::new(RAM_BASE, 1 << 20).unwrap();
        let screen = Screen::new(640, 480);
        let fb = Ramfb::default();
        fb.configure(&config(RAM_BASE, 2, 2, 8, XRGB8888));
        mem.write(RAM_BASE, &[255; 16]).unwrap();
        screen.set_gpu_active(true);
        for _ in 0..3 {
            fb.refresh(&mem, &screen);
        }
        assert!(screen.gpu_active(), "stale firmware image");
        mem.write(RAM_BASE, &[0; 16]).unwrap();
        fb.refresh(&mem, &screen);
        assert!(screen.gpu_active(), "clearing the console");
        mem.write(RAM_BASE, &[100; 4]).unwrap();
        screen.changed();
        fb.refresh(&mem, &screen);
        fb.refresh(&mem, &screen);
        assert!(screen.gpu_active(), "desktop was still drawing");
        mem.write(RAM_BASE + 4, &[200; 4]).unwrap();
        fb.refresh(&mem, &screen);
        assert!(!screen.gpu_active());
        screen.with_frame(|f| assert_eq!(&f.pixels[4..8], &[200; 4]));
    }

    #[test]
    fn refuses_formats_it_cant_show() {
        let fb = Ramfb::default();
        fb.configure(&config(RAM_BASE, 2, 2, 8, u32::from_le_bytes(*b"RG16")));
        assert!(fb.config.lock().unwrap().is_none());
        fb.configure(&config(RAM_BASE, 2, 2, 4, XRGB8888));
        assert!(fb.config.lock().unwrap().is_none(), "stride too small");
    }

    /// A 100x50 XRGB frame, black but for the given lit rectangles.
    fn picture(rects: &[(usize, usize, usize, usize)], shade: u8) -> Vec<u8> {
        let mut p = vec![0u8; 100 * 50 * 4];
        for &(x0, y0, x1, y1) in rects {
            for y in y0..y1 {
                for x in x0..x1 {
                    p[(y * 100 + x) * 4..(y * 100 + x) * 4 + 3].fill(shade);
                }
            }
        }
        p
    }

    #[test]
    fn tells_the_firmware_logo_from_the_guests_own_pictures() {
        let fb = Ramfb::default();
        assert!(fb.only_logo(&picture(&[], 0), 100, 50), "black");
        let logo = (40, 15, 60, 25);
        assert!(fb.only_logo(&picture(&[logo], 200), 100, 50), "the first small picture is the logo");
        assert!(fb.only_logo(&picture(&[logo, (10, 45, 90, 48)], 200), 100, 50), "boot progress below it");
        assert!(fb.only_logo(&picture(&[logo, (2, 2, 30, 4)], 200), 100, 50), "firmware text beside it");
        assert!(!fb.only_logo(&picture(&[logo], 100), 100, 50), "the logo area changed");
        assert!(!fb.only_logo(&picture(&[], 0), 100, 60), "another resolution");

        let fb = Ramfb::default();
        assert!(!fb.only_logo(&picture(&[(5, 5, 95, 35)], 200), 100, 50), "a boot menu first: no logo");
    }

    #[test]
    fn the_splash_ends_when_the_guest_shows_its_own_picture() {
        let mem = GuestMemory::new(RAM_BASE, 1 << 20).unwrap();
        let screen = Screen::new(640, 480);
        let fb = Ramfb::default();
        let addr = RAM_BASE + 0x1000;
        fb.configure(&config(addr, 100, 50, 400, XRGB8888));
        mem.write(addr, &picture(&[(40, 15, 60, 25)], 200)).unwrap();
        fb.refresh(&mem, &screen);
        assert!(screen.splash(), "the firmware's logo");
        mem.write(addr, &picture(&[(5, 5, 95, 35)], 120)).unwrap();
        fb.refresh(&mem, &screen);
        assert!(!screen.splash(), "a boot menu");
        mem.write(addr, &picture(&[], 0)).unwrap();
        fb.refresh(&mem, &screen);
        assert!(!screen.splash(), "and it doesn't come back");
    }
}
