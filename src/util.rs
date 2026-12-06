//! Small helpers for bridging Rust and Foundation.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use anyhow::{Result, anyhow};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSImage};
use objc2_foundation::{MainThreadMarker, NSData, NSDate, NSDefaultRunLoopMode, NSError, NSRunLoop, NSString, NSURL};

pub fn file_url(path: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
}

pub fn ns_str(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// Convert an `NSError` into an `anyhow::Error` with as much detail as Foundation gives us.
pub fn ns_error(err: &NSError) -> anyhow::Error {
    let mut msg = err.localizedDescription().to_string();
    if let Some(reason) = err.localizedFailureReason() {
        let reason = reason.to_string();
        if !msg.contains(&reason) {
            msg.push_str(": ");
            msg.push_str(&reason);
        }
    }
    anyhow!("{msg} [{} {}]", err.domain(), err.code())
}

/// Convert the `*mut NSError` handed to completion blocks into a `Result`.
pub fn completion_result(err: *mut NSError) -> Result<()> {
    match unsafe { err.as_ref() } {
        None => Ok(()),
        Some(err) => Err(ns_error(err)),
    }
}

/// Spin the main run loop until `start`'s callback fires, calling `tick` periodically.
///
/// Virtualization.framework invokes completion handlers on the main queue, which is
/// serviced by the main run loop, so this lets CLI code be written synchronously.
pub fn wait_main<T: 'static>(start: impl FnOnce(Rc<dyn Fn(T)>), mut tick: impl FnMut()) -> T {
    let slot: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));
    let setter = {
        let slot = slot.clone();
        Rc::new(move |v: T| {
            slot.borrow_mut().get_or_insert(v);
        }) as Rc<dyn Fn(T)>
    };
    start(setter);
    let run_loop = NSRunLoop::currentRunLoop();
    loop {
        if let Some(v) = slot.borrow_mut().take() {
            return v;
        }
        tick();
        let until = NSDate::dateWithTimeIntervalSinceNow(0.25);
        unsafe { run_loop.runMode_beforeDate(NSDefaultRunLoopMode, &until) };
    }
}

/// Show the Ferro icon in the Dock. A bundled Ferro.app gets it from its Info.plist, but
/// `cargo run` and the per-VM processes would otherwise show a generic executable icon.
pub fn set_dock_icon(mtm: MainThreadMarker) {
    const ICON: &[u8] = include_bytes!("../assets/icon/ferro-icon-512.png");
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(ICON)) {
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
    }
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

/// A Unix timestamp as local time, e.g. "6 Dec 2026, 17:40".
pub fn format_time(secs: u64) -> String {
    let t = secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let mut buf = [0u8; 64];
    let n = unsafe {
        libc::localtime_r(&t, &mut tm);
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), c"%e %b %Y, %H:%M".as_ptr(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(format_size(64 << 30), "64.0 GiB");
        assert_eq!(format_size(12), "12 B");
    }
}
