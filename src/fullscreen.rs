//! Full screen for VM windows, shared by the Apple engine's window (`runner`) and the Ferro
//! engine's (`vmm_engine::window`).
//!
//! A VM in full screen keeps the menu bar, title bar and Dock hidden the whole time, instead
//! of sliding them in when the pointer reaches the top of the screen, which a guest's
//! pointer does all the time. A hint says how to get out again, then fades away.

use std::cell::Cell;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::{AnyThread, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationPresentationOptions, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSColor, NSFont,
    NSTextField, NSTitlePosition, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSTimer, NSUserDefaults};

use crate::util::ns_str;

thread_local! {
    /// Bumped each time the hint is shown, so an older fade-out leaves a newer hint alone.
    static HINT_GENERATION: Cell<u32> = const { Cell::new(0) };
}

/// How many fingers swipe between full screen apps on the trackpad, if swiping does that.
/// It is three by default; macOS moves it to four when three-finger drag takes three.
fn space_swipe_fingers() -> Option<u32> {
    /// The trackpad setting's value for "swipe between full screen apps".
    const SWITCH_SPACES: isize = 2;
    let suite = ns_str("com.apple.AppleMultitouchTrackpad");
    let defaults = NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&suite))?;
    let gesture = |key: &str| defaults.integerForKey(&ns_str(key));
    if gesture("TrackpadThreeFingerHorizSwipeGesture") == SWITCH_SPACES {
        Some(3)
    } else if gesture("TrackpadFourFingerHorizSwipeGesture") == SWITCH_SPACES {
        Some(4)
    } else {
        None
    }
}

/// How to leave full screen. While system keys are captured the guest gets the keyboard,
/// so suggest the trackpad swipe, or else the menu bar, which can slide in then.
pub fn hint_text(capturing_keys: bool) -> String {
    if !capturing_keys {
        return "Press ⌃⌘F to exit full screen".into();
    }
    match space_swipe_fingers() {
        Some(fingers) => {
            let fingers = if fingers == 3 { "three" } else { "four" };
            format!("Swipe left or right with {fingers} fingers to leave full screen")
        }
        None => "Move the pointer to the top of the screen to exit full screen".into(),
    }
}

/// A dark rounded label telling the user how to leave full screen; starts hidden. Add it to
/// an unflipped view that fills the window.
pub fn hint(mtm: MainThreadMarker) -> Retained<NSBox> {
    let label = NSTextField::labelWithString(&ns_str(&hint_text(false)), mtm);
    label.setFont(Some(&NSFont::boldSystemFontOfSize(15.0)));
    label.setTextColor(Some(&NSColor::whiteColor()));
    label.sizeToFit();
    let hint = NSBox::new(mtm);
    hint.setBoxType(NSBoxType::Custom);
    hint.setTitlePosition(NSTitlePosition::NoTitle);
    // A light edge keeps it visible over dark guest screens.
    hint.setBorderWidth(1.0);
    hint.setBorderColor(&NSColor::colorWithWhite_alpha(1.0, 0.35));
    hint.setCornerRadius(12.0);
    hint.setFillColor(&NSColor::colorWithWhite_alpha(0.12, 0.88));
    hint.setContentViewMargins(NSSize::new(20.0, 12.0));
    hint.setContentView(Some(&label));
    hint.sizeToFit();
    hint.setHidden(true);
    // Stay centred near the top as the window resizes.
    hint.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewMinXMargin
            | NSAutoresizingMaskOptions::ViewMaxXMargin
            | NSAutoresizingMaskOptions::ViewMinYMargin,
    );
    hint
}

/// Show `hint` saying `text`, centred near the top of `bounds` (its unflipped superview's),
/// for a few seconds, then fade it out.
pub fn show_hint(hint: &Retained<NSBox>, text: &str, bounds: NSRect) {
    if let Some(label) = hint.contentView().and_then(|v| v.downcast::<NSTextField>().ok()) {
        label.setStringValue(&ns_str(text));
        label.sizeToFit();
        hint.sizeToFit();
    }
    let size = hint.frame().size;
    hint.setFrameOrigin(NSPoint::new(
        ((bounds.size.width - size.width) / 2.0).round(),
        bounds.size.height - size.height - 48.0,
    ));
    hint.setAlphaValue(1.0);
    hint.setHidden(false);
    let generation = HINT_GENERATION.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    let after = |secs: f64, action: fn(&NSBox)| {
        let hint = hint.clone();
        let block = RcBlock::new(move |_timer| {
            if HINT_GENERATION.with(Cell::get) == generation {
                action(&hint);
            }
        });
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs, false, &block) };
    };
    after(3.5, |hint| {
        let animator: Retained<NSView> = unsafe { msg_send![hint, animator] };
        animator.setAlphaValue(0.0);
    });
    // Hidden, it stops catching clicks meant for the guest.
    after(4.5, |hint| hint.setHidden(true));
}

/// The presentation options a VM in full screen wants: menu bar, title bar and Dock hidden.
/// With `menu_bar_slides` (system keys captured, so ⌃⌘F goes to the guest), the menu bar
/// can still slide in, so the Machine menu stays reachable with the mouse.
pub fn options(menu_bar_slides: bool) -> NSApplicationPresentationOptions {
    let menu_bar = if menu_bar_slides {
        NSApplicationPresentationOptions::AutoHideMenuBar
    } else {
        NSApplicationPresentationOptions::HideMenuBar
    };
    NSApplicationPresentationOptions::FullScreen | NSApplicationPresentationOptions::HideDock | menu_bar
}

/// Whether `window` is in full screen.
pub fn is_full_screen(window: &NSWindow) -> bool {
    window.styleMask().contains(NSWindowStyleMask::FullScreen)
}

/// macOS sets the full screen options as the window enters full screen; set `want` again
/// (when the app becomes active, say) in case something reset them. Returns the options
/// that were replaced, if any.
pub fn enforce(window: &NSWindow, want: NSApplicationPresentationOptions) -> Option<NSApplicationPresentationOptions> {
    if !is_full_screen(window) {
        return None;
    }
    let app = NSApplication::sharedApplication(window.mtm());
    let have = app.presentationOptions();
    if have == want {
        return None;
    }
    app.setPresentationOptions(want);
    Some(have)
}
