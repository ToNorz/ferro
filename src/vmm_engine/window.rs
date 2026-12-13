//! The Ferro engine's VM window: shows the guest's [`Screen`] and sends the keyboard and
//! mouse to the guest's virtio keyboard and tablet.
//!
//! The VM runs on a thread of its own; the main thread runs AppKit. The view polls the
//! screen's generation 60 times a second and, when it changed, hands the frame to its
//! layer as a `CGImage`. The guest's resolution follows the window: one guest pixel per
//! point, as the Apple engine does for Linux guests.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use ferro_vmm::display::{MouseButton, POINTER_MAX, Screen};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationPresentationOptions, NSApplicationTerminateReply, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSBox, NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSResponder, NSScreen, NSView, NSWindow,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::CFData;
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{
    MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSTimer,
};

use super::keymap;
use super::splash::Splash;
use super::{Control, status};
use crate::fullscreen;
use crate::util::ns_str;

/// How often the view checks for a new frame.
const FRAME_INTERVAL: f64 = 1.0 / 60.0;
/// Trackpad scroll distance, in points, that counts as one wheel notch.
const POINTS_PER_NOTCH: f64 = 24.0;

/// Run the window on this (the main) thread until the process exits. `name` is the VM's.
pub fn run(mtm: MainThreadMarker, name: String, screen: Screen, control: Arc<Control>) -> ! {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    crate::util::set_dock_icon(mtm);
    let controller = Controller::new(mtm, name, screen, control);
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    app.run();
    std::process::exit(0)
}

/// The window's initial guest resolution: the configured one, shrunk to fit the screen.
pub fn initial_size(mtm: MainThreadMarker, width: u32, height: u32) -> (u32, u32) {
    let Some(screen) = NSScreen::mainScreen(mtm) else { return (width, height) };
    let visible = screen.visibleFrame().size;
    let fit = (visible.width * 0.9 / width as f64).min(visible.height * 0.9 / height as f64).min(1.0);
    ((width as f64 * fit) as u32, (height as f64 * fit) as u32)
}

/// Quit the app once the VM has stopped. Call from any thread.
pub fn vm_stopped() {
    DispatchQueue::main().exec_async(|| std::process::exit(0));
}

// --- the view ---------------------------------------------------------------------------

pub struct ViewIvars {
    screen: Screen,
    control: Arc<Control>,
    /// The screen generation last shown.
    shown: Cell<u64>,
    /// Linux key codes currently held down, released when the window loses focus.
    held: RefCell<BTreeSet<u16>>,
    /// Trackpad scrolling not yet amounting to a whole notch.
    scroll_rest: Cell<(f64, f64)>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements and GuestView doesn't implement Drop.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewIvars]
    struct GuestView;

    impl GuestView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // The guest repeats held keys itself.
            if !event.isARepeat() {
                self.key(event.keyCode(), true);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            self.key(event.keyCode(), false);
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let mac = event.keyCode();
            if mac == keymap::CAPS_LOCK {
                // Each press toggles; the guest keeps its own Caps Lock state.
                self.key(mac, true);
                self.key(mac, false);
            } else if let Some(mask) = keymap::modifier_mask(mac) {
                self.key(mac, event.modifierFlags().0 & mask != 0);
            }
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Left, true);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Left, false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Right, false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.button(event, MouseButton::Middle, true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.button(event, MouseButton::Middle, false);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            self.scroll(event);
        }
    }
);

impl GuestView {
    fn new(mtm: MainThreadMarker, screen: Screen, control: Arc<Control>) -> Retained<GuestView> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            screen,
            control,
            shown: Cell::new(u64::MAX),
            held: RefCell::new(BTreeSet::new()),
            scroll_rest: Cell::new((0.0, 0.0)),
        });
        let view: Retained<GuestView> = unsafe { msg_send![super(this), init] };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            // Letterbox rather than stretch while the guest catches up with a resize.
            layer.setContentsGravity(unsafe { objc2_quartz_core::kCAGravityResizeAspect });
            layer.setBackgroundColor(Some(&objc2_core_graphics::CGColor::new_generic_gray(0.0, 1.0)));
        }
        view
    }

    fn key(&self, mac: u16, pressed: bool) {
        let Some(code) = keymap::linux_key(mac) else { return };
        {
            let mut held = self.ivars().held.borrow_mut();
            if pressed {
                held.insert(code);
            } else if !held.remove(&code) && mac != keymap::CAPS_LOCK {
                return; // released a key the guest never saw pressed
            }
        }
        self.ivars().control.with_handle(|h| h.key(code, pressed));
    }

    /// Let go of every key, so none stays stuck down in the guest after the window loses
    /// focus mid-press (say, for ⌘-Tab).
    fn release_all(&self) {
        let held = std::mem::take(&mut *self.ivars().held.borrow_mut());
        self.ivars().control.with_handle(|h| held.iter().for_each(|&code| h.key(code, false)));
    }

    /// Where the frame is drawn in the view: aspect-fit, centred.
    fn image_rect(&self) -> NSRect {
        let bounds = self.bounds();
        let (fw, fh) = self.ivars().screen.with_frame(|f| (f.width as f64, f.height as f64));
        if fw == 0.0 || fh == 0.0 {
            return bounds;
        }
        let scale = (bounds.size.width / fw).min(bounds.size.height / fh);
        let size = NSSize::new(fw * scale, fh * scale);
        NSRect::new(
            NSPoint::new((bounds.size.width - size.width) / 2.0, (bounds.size.height - size.height) / 2.0),
            size,
        )
    }

    fn pointer(&self, event: &NSEvent) {
        let p = self.convertPoint_fromView(event.locationInWindow(), None);
        let r = self.image_rect();
        if r.size.width <= 0.0 || r.size.height <= 0.0 {
            return;
        }
        let scale = |v: f64, origin: f64, len: f64| (((v - origin) / len).clamp(0.0, 1.0) * POINTER_MAX as f64) as u32;
        let x = scale(p.x, r.origin.x, r.size.width);
        let y = scale(p.y, r.origin.y, r.size.height);
        self.ivars().control.with_handle(|h| h.mouse_move(x, y));
    }

    fn button(&self, event: &NSEvent, button: MouseButton, pressed: bool) {
        self.pointer(event);
        self.ivars().control.with_handle(|h| h.mouse_button(button, pressed));
    }

    fn scroll(&self, event: &NSEvent) {
        let (mut dx, mut dy) = (event.scrollingDeltaX(), event.scrollingDeltaY());
        if event.hasPreciseScrollingDeltas() {
            // Trackpads report points: add them up into notches.
            let (rx, ry) = self.ivars().scroll_rest.get();
            dx = (dx + rx * POINTS_PER_NOTCH) / POINTS_PER_NOTCH;
            dy = (dy + ry * POINTS_PER_NOTCH) / POINTS_PER_NOTCH;
            self.ivars().scroll_rest.set((dx.fract(), dy.fract()));
            dx = dx.trunc();
            dy = dy.trunc();
        } else {
            dx = dx.round();
            dy = dy.round();
        }
        // macOS: positive is content moving right/down; Linux: positive is wheel right/up.
        let (dx, dy) = (-dx as i32, dy as i32);
        if dx != 0 || dy != 0 {
            self.ivars().control.with_handle(|h| h.scroll(dx, dy));
        }
    }

    /// Show the screen's frame if it changed since last time.
    fn refresh(&self) {
        let screen = &self.ivars().screen;
        let generation = screen.generation();
        if self.ivars().shown.replace(generation) == generation {
            return;
        }
        let image = screen.with_frame(|f| {
            if f.width == 0 || f.height == 0 {
                return None;
            }
            let data = CFData::from_bytes(&f.pixels);
            let provider = CGDataProvider::with_cf_data(Some(&data))?;
            let space = CGColorSpace::new_device_rgb()?;
            let info = CGBitmapInfo(CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::NoneSkipFirst.0);
            // SAFETY: the provider holds width * height * 4 bytes in the described layout.
            unsafe {
                CGImage::new(
                    f.width as usize,
                    f.height as usize,
                    8,
                    32,
                    f.stride(),
                    Some(&space),
                    info,
                    Some(&provider),
                    std::ptr::null(),
                    false,
                    CGColorRenderingIntent::RenderingIntentDefault,
                )
            }
        });
        let Some(layer) = self.layer() else { return };
        match image {
            // SAFETY: a CGImage is a valid layer contents object.
            Some(image) => unsafe {
                let obj: &AnyObject = &*(std::ptr::from_ref::<CGImage>(&image).cast::<AnyObject>());
                layer.setContents(Some(obj));
            },
            None => unsafe { layer.setContents(None) },
        }
    }
}

// --- the controller ---------------------------------------------------------------------

pub struct ControllerIvars {
    name: String,
    screen: Screen,
    control: Arc<Control>,
    window: OnceCell<Retained<NSWindow>>,
    view: OnceCell<Retained<GuestView>>,
    /// "Press ⌃⌘F to exit full screen", shown briefly on entering full screen.
    hint: OnceCell<Retained<NSBox>>,
    /// The Ferro splash, over the guest's screen until it shows something of its own.
    splash: OnceCell<Rc<Splash>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Controller doesn't implement Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ControllerIvars]
    struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.build_window();
            self.build_menus();
            self.start_refresh();
            #[allow(deprecated)]
            NSApplication::sharedApplication(self.mtm()).activateIgnoringOtherApps(true);
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            self.prompt_close();
            NSApplicationTerminateReply::TerminateCancel
        }

        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _notification: &NSNotification) {
            self.enforce_full_screen_options();
        }

        #[unsafe(method(applicationDidResignActive:))]
        fn did_resign_active(&self, _notification: &NSNotification) {
            if let Some(view) = self.ivars().view.get() {
                view.release_all();
            }
        }
    }

    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> Bool {
            self.prompt_close();
            Bool::NO
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            if self.ivars().window.get().is_some_and(|w| !w.inLiveResize()) {
                self.fit_guest_display();
            }
        }

        #[unsafe(method(windowDidEndLiveResize:))]
        fn window_did_end_live_resize(&self, _notification: &NSNotification) {
            self.fit_guest_display();
        }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn window_did_enter_full_screen(&self, _notification: &NSNotification) {
            self.fit_guest_display();
            self.enforce_full_screen_options();
            let options = NSApplication::sharedApplication(self.mtm()).presentationOptions();
            log::debug!("full screen, with presentation options {:#x}", options.0);
            if let (Some(hint), Some(view)) = (self.ivars().hint.get(), self.ivars().view.get()) {
                fullscreen::show_hint(hint, &fullscreen::hint_text(false), view.bounds());
            }
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _notification: &NSNotification) {
            log::debug!("left full screen");
            self.fit_guest_display();
        }

        // Keep the menu bar, title bar and Dock hidden in full screen, rather than sliding
        // them in whenever the pointer reaches the top, as the guest's pointer often does.
        #[unsafe(method(window:willUseFullScreenPresentationOptions:))]
        fn will_use_full_screen_options(
            &self,
            _window: &NSWindow,
            _proposed: NSApplicationPresentationOptions,
        ) -> NSApplicationPresentationOptions {
            fullscreen::options(false)
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            if let Some(view) = self.ivars().view.get() {
                view.release_all();
            }
        }
    }

    impl Controller {
        #[unsafe(method(ferroShutdown:))]
        fn action_shutdown(&self, _sender: Option<&AnyObject>) {
            self.ivars().control.shutdown();
        }

        #[unsafe(method(ferroForceStop:))]
        fn action_force_stop(&self, _sender: Option<&AnyObject>) {
            self.ivars().control.force_stop();
        }

        #[unsafe(method(ferroTogglePause:))]
        fn action_toggle_pause(&self, _sender: Option<&AnyObject>) {
            self.ivars().control.toggle_pause();
        }

        #[unsafe(method(ferroSuspend:))]
        fn action_suspend(&self, _sender: Option<&AnyObject>) {
            self.suspend();
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, name: String, screen: Screen, control: Arc<Control>) -> Retained<Controller> {
        let this = Self::alloc(mtm).set_ivars(ControllerIvars {
            name,
            screen,
            control,
            window: OnceCell::new(),
            view: OnceCell::new(),
            hint: OnceCell::new(),
            splash: OnceCell::new(),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn build_window(&self) {
        let mtm = self.mtm();
        let ivars = self.ivars();
        let (w, h) = ivars.screen.preferred_size();
        let size = NSSize::new(w as f64, h as f64);
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), size),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&ns_str(&ivars.name));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        window.setAcceptsMouseMovedEvents(true);
        window.setContentMinSize(NSSize::new(
            ferro_vmm::display::MIN_SIZE.0 as f64,
            ferro_vmm::display::MIN_SIZE.1 as f64,
        ));

        // The guest's view fills a plain container, which also holds the full screen hint.
        let container = NSView::new(mtm);
        window.setContentView(Some(&container));
        let view = GuestView::new(mtm, ivars.screen.clone(), ivars.control.clone());
        view.setFrame(container.bounds());
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        container.addSubview(&view);
        let splash = Rc::new(Splash::new(mtm, container.bounds()));
        container.addSubview(splash.view());
        ivars.splash.set(splash).ok();
        let hint = fullscreen::hint(mtm);
        container.addSubview(&hint);
        ivars.hint.set(hint).ok();
        window.makeFirstResponder(Some(&view));
        window.center();
        window.makeKeyAndOrderFront(None);
        ivars.window.set(window).ok();
        ivars.view.set(view).ok();
    }

    /// See [`fullscreen::enforce`].
    fn enforce_full_screen_options(&self) {
        if let Some(window) = self.ivars().window.get()
            && let Some(have) = fullscreen::enforce(window, fullscreen::options(false))
        {
            log::debug!("full screen options were {:#x}; set them again", have.0);
        }
    }

    /// Ask the guest for the window's size in points.
    fn fit_guest_display(&self) {
        if let Some(splash) = self.ivars().splash.get() {
            splash.layout();
        }
        let Some(view) = self.ivars().view.get() else { return };
        let size = view.bounds().size;
        if size.width >= 1.0 && size.height >= 1.0 {
            self.ivars().screen.set_size(size.width.round() as u32, size.height.round() as u32);
        }
    }

    fn start_refresh(&self) {
        let Some(view) = self.ivars().view.get().cloned() else { return };
        let splash = self.ivars().splash.get().cloned();
        let screen = self.ivars().screen.clone();
        let block = RcBlock::new(move |_timer| {
            view.refresh();
            if let Some(splash) = &splash {
                splash.update(screen.splash());
            }
        });
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(FRAME_INTERVAL, true, &block) };
    }

    fn prompt_close(&self) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&ns_str(&format!("{} is still running", self.ivars().name)));
        alert.setInformativeText(&ns_str("Shutting down asks the guest to power off cleanly."));
        alert.addButtonWithTitle(&ns_str("Shut Down"));
        alert.addButtonWithTitle(&ns_str("Suspend"));
        alert.addButtonWithTitle(&ns_str("Force Stop"));
        alert.addButtonWithTitle(&ns_str("Cancel"));
        match alert.runModal() - NSAlertFirstButtonReturn {
            0 => self.ivars().control.shutdown(),
            1 => self.suspend(),
            2 => self.ivars().control.force_stop(),
            _ => {}
        }
    }

    /// Save the VM to disk, off the main thread so the window stays responsive. The app
    /// quits once the VM has stopped.
    fn suspend(&self) {
        let control = self.ivars().control.clone();
        if let Err(e) = std::thread::Builder::new().name("suspend".into()).spawn(move || control.suspend()) {
            status(&format!("couldn't suspend: {e}"));
        }
    }

    fn build_menus(&self) {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let item = |title: &str, action: Option<Sel>, key: &str, mods: NSEventModifierFlags, ours: bool| {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &ns_str(title),
                    action,
                    &ns_str(key),
                )
            };
            item.setKeyEquivalentModifierMask(mods);
            if ours {
                unsafe { item.setTarget(Some(target)) };
            }
            item
        };
        let submenu = |title: &str, items: Vec<Retained<NSMenuItem>>| {
            let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns_str(title));
            for i in &items {
                menu.addItem(i);
            }
            let holder = NSMenuItem::new(mtm);
            holder.setSubmenu(Some(&menu));
            holder
        };
        let cmd = NSEventModifierFlags::Command;
        let cmd_opt = NSEventModifierFlags::Command | NSEventModifierFlags::Option;
        let main = NSMenu::new(mtm);
        main.addItem(&submenu(
            "Ferro",
            vec![
                item("Hide Ferro", Some(sel!(hide:)), "h", cmd, false),
                NSMenuItem::separatorItem(mtm),
                item(&format!("Quit {}", self.ivars().name), Some(sel!(terminate:)), "q", cmd, false),
            ],
        ));
        main.addItem(&submenu(
            "Machine",
            vec![
                item("Pause", Some(sel!(ferroTogglePause:)), "p", cmd_opt, true),
                item("Suspend to Disk", Some(sel!(ferroSuspend:)), "z", cmd_opt, true),
                NSMenuItem::separatorItem(mtm),
                item("Shut Down", Some(sel!(ferroShutdown:)), "s", cmd_opt, true),
                item("Force Stop", Some(sel!(ferroForceStop:)), ".", cmd_opt, true),
            ],
        ));
        main.addItem(&submenu(
            "View",
            vec![item(
                "Enter Full Screen",
                Some(sel!(toggleFullScreen:)),
                "f",
                NSEventModifierFlags::Command | NSEventModifierFlags::Control,
                false,
            )],
        ));
        main.addItem(&submenu("Window", vec![item("Minimize", Some(sel!(performMiniaturize:)), "m", cmd, false)]));
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main));
        status("window open; the guest's display appears once its virtio-gpu driver loads");
    }
}
