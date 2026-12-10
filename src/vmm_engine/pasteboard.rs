//! Keeps the guest's clipboard and the Mac's pasteboard in step, for the Ferro engine.
//!
//! The pasteboard has no change notifications, so it's polled a few times a second: a new
//! change count means something was copied on the Mac, and its text is offered to the guest.
//! Text the guest copied goes onto the pasteboard, and the change count that makes is
//! remembered so it isn't offered straight back.
//!
//! `FERRO_PASTEBOARD=<name>` uses a pasteboard of that name instead of the general one,
//! so tests can exercise the clipboard without touching the user's.

use std::sync::Arc;
use std::time::Duration;

use block2::RcBlock;
use ferro_vmm::clipboard::Clipboard;
use objc2::rc::Retained;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::NSTimer;

use crate::util::ns_str;

/// How often the pasteboard is checked.
const INTERVAL: Duration = Duration::from_millis(250);

struct PasteboardSync {
    clipboard: Arc<Clipboard>,
    pasteboard: Retained<NSPasteboard>,
    /// The change count last seen (or made by putting the guest's text there).
    seen: Option<isize>,
}

impl PasteboardSync {
    fn new(clipboard: Arc<Clipboard>) -> PasteboardSync {
        let pasteboard = match std::env::var("FERRO_PASTEBOARD") {
            Ok(name) if !name.is_empty() => NSPasteboard::pasteboardWithName(&ns_str(&name)),
            _ => NSPasteboard::generalPasteboard(),
        };
        PasteboardSync { clipboard, pasteboard, seen: None }
    }

    fn poll(&mut self) {
        // SAFETY: `NSPasteboardTypeString` is an immutable string constant AppKit defines.
        let string_type = unsafe { NSPasteboardTypeString };
        if let Some(text) = self.clipboard.take_guest_text() {
            self.pasteboard.clearContents();
            self.pasteboard.setString_forType(&ns_str(&text), string_type);
            self.seen = Some(self.pasteboard.changeCount());
        }
        let count = self.pasteboard.changeCount();
        if self.seen != Some(count) {
            self.seen = Some(count);
            if let Some(text) = self.pasteboard.stringForType(string_type) {
                self.clipboard.set_host_text(text.to_string());
            }
        }
    }
}

/// Sync on a timer of the current (main) thread's run loop, for the VM window.
pub fn start_timer(clipboard: Arc<Clipboard>) {
    let sync = std::cell::RefCell::new(PasteboardSync::new(clipboard));
    let block = RcBlock::new(move |_timer| sync.borrow_mut().poll());
    // SAFETY: the block is retained by the timer, which the run loop keeps.
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(INTERVAL.as_secs_f64(), true, &block) };
}

/// Sync on a thread of its own, for headless VMs (which have no run loop to put a timer on).
pub fn start_thread(clipboard: Arc<Clipboard>) -> std::io::Result<()> {
    std::thread::Builder::new().name("pasteboard".into()).spawn(move || {
        let mut sync = PasteboardSync::new(clipboard);
        loop {
            objc2::rc::autoreleasepool(|_| sync.poll());
            std::thread::sleep(INTERVAL);
        }
    })?;
    Ok(())
}
