//! The guest's screen, as the host sees it, and the input events it can send back.
//!
//! A [`Screen`] is created by the caller and given to the VM in its spec. The guest's
//! virtio-gpu draws into it; the caller's window reads [`Frame`]s from it whenever its
//! [`generation`](Screen::generation) changes, and asks for a new resolution with
//! [`Screen::set_size`] when the window is resized. A Screen outlives any one VM, so a
//! window keeps working across guest reboots.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::devices::virtio::DeviceWaker;

/// The smallest resolution a guest is offered.
pub const MIN_SIZE: (u32, u32) = (640, 480);
/// The largest: 8K, which keeps a frame under 128 MiB.
pub const MAX_SIZE: (u32, u32) = (7680, 4320);

/// A picture of the guest's screen: `width` × `height` pixels, each four bytes in
/// little-endian 32-bit XRGB order (B, G, R, unused), rows packed with no padding. Core
/// Graphics calls this `kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// Width in pixels; 0 while the guest shows nothing.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

impl Frame {
    /// Bytes per row.
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }
}

struct ScreenState {
    frame: Mutex<Frame>,
    /// Bumped whenever the frame changes.
    generation: AtomicU64,
    /// The resolution the host would like the guest to use.
    preferred: Mutex<(u32, u32)>,
    /// Reaches the virtio-gpu of whichever VM is running.
    waker: DeviceWaker,
    /// Whether the guest's virtio-gpu is showing something; until then the firmware's
    /// framebuffer may be.
    gpu_active: std::sync::atomic::AtomicBool,
    /// Whether the guest has shown nothing of its own yet (see [`Screen::splash`]).
    splash: std::sync::atomic::AtomicBool,
}

/// The guest's screen. Cheap to clone; every clone is the same screen.
#[derive(Clone)]
pub struct Screen {
    state: Arc<ScreenState>,
}

impl Screen {
    /// A blank screen whose guest is offered `width` × `height` pixels.
    pub fn new(width: u32, height: u32) -> Screen {
        Screen {
            state: Arc::new(ScreenState {
                frame: Mutex::new(Frame::default()),
                generation: AtomicU64::new(0),
                preferred: Mutex::new(clamp_size(width, height)),
                waker: DeviceWaker::default(),
                gpu_active: std::sync::atomic::AtomicBool::new(false),
                splash: std::sync::atomic::AtomicBool::new(true),
            }),
        }
    }

    /// A number that changes whenever the frame does. Poll it to know when to redraw.
    pub fn generation(&self) -> u64 {
        self.state.generation.load(Ordering::Acquire)
    }

    /// Look at the current frame.
    pub fn with_frame<R>(&self, f: impl FnOnce(&Frame) -> R) -> R {
        f(&self.frame())
    }

    /// The resolution the guest is offered.
    pub fn preferred_size(&self) -> (u32, u32) {
        *self.state.preferred.lock().expect("screen size lock poisoned")
    }

    /// Ask the guest to switch to `width` × `height` (clamped to [`MIN_SIZE`] and
    /// [`MAX_SIZE`]), as a monitor hot-plug would. Desktop environments follow it; a text
    /// console keeps its size.
    pub fn set_size(&self, width: u32, height: u32) {
        let size = clamp_size(width, height);
        {
            let mut preferred = self.state.preferred.lock().expect("screen size lock poisoned");
            if *preferred == size {
                return;
            }
            *preferred = size;
        }
        self.state.waker.config_changed();
    }

    pub(crate) fn frame(&self) -> MutexGuard<'_, Frame> {
        self.state.frame.lock().expect("screen frame lock poisoned")
    }

    /// Say the frame changed.
    pub(crate) fn changed(&self) {
        self.state.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn gpu_active(&self) -> bool {
        self.state.gpu_active.load(Ordering::Acquire)
    }

    pub(crate) fn set_gpu_active(&self, active: bool) {
        self.state.gpu_active.store(active, Ordering::Release);
    }

    /// Whether the guest has shown nothing of its own yet in this boot: the screen is black,
    /// or shows only the firmware's logo (and its boot progress). A window can show its own
    /// splash meanwhile. It turns off for good once a boot menu, the OS's own splash or any
    /// text appears, and stays off after a VM is resumed.
    pub fn splash(&self) -> bool {
        self.state.splash.load(Ordering::Acquire)
    }

    pub(crate) fn set_splash(&self, on: bool) {
        self.state.splash.store(on, Ordering::Release);
    }

    pub(crate) fn waker(&self) -> &DeviceWaker {
        &self.state.waker
    }
}

impl std::fmt::Debug for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (w, h) = self.preferred_size();
        write!(f, "Screen({w}x{h})")
    }
}

fn clamp_size(width: u32, height: u32) -> (u32, u32) {
    (width.clamp(MIN_SIZE.0, MAX_SIZE.0), height.clamp(MIN_SIZE.1, MAX_SIZE.1))
}

/// Whether an XRGB pixel (B, G, R, X) is more than near-black.
pub(crate) fn lit(pixel: &[u8]) -> bool {
    pixel[..3].iter().any(|&c| c > 24)
}

/// A mouse button, for [`crate::VmHandle::mouse_button`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    /// The primary button.
    Left,
    /// The secondary button.
    Right,
    /// The middle button (or wheel click).
    Middle,
}

/// The pointer's range on each axis: [`crate::VmHandle::mouse_move`] takes positions from 0
/// (left or top) to this (right or bottom).
pub const POINTER_MAX: u32 = 0x7fff;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_clamped_and_changes_counted() {
        let screen = Screen::new(10, 100_000);
        assert_eq!(screen.preferred_size(), (MIN_SIZE.0, MAX_SIZE.1));
        screen.set_size(1280, 800);
        assert_eq!(screen.preferred_size(), (1280, 800));
        let g = screen.generation();
        screen.changed();
        assert_eq!(screen.generation(), g + 1);
        assert_eq!(screen.with_frame(|f| f.width), 0);
    }
}
