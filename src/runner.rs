//! Runs a single VM in this process, either in a native window or headless with the
//! serial console attached to the terminal. Other `ferro` processes control a running
//! VM with signals (see [`ControlSignal`]).

use std::cell::{Cell, OnceCell};
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Mutex;

use anyhow::{Result, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSApplicationPresentationOptions, NSApplicationTerminateReply, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSBox, NSBoxType, NSColor, NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSMenu,
    NSMenuItem, NSMenuItemValidation, NSScreen, NSTextField, NSTitlePosition, NSView, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSError, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSSize, NSTimer,
    NSUserDefaults,
};
use objc2_virtualization::*;

use crate::bundle::Bundle;
use crate::config::{Engine, GuestOs};
use crate::machine::{self, BuildOptions, Console};
use crate::util::{completion_result, ns_error, ns_str};

pub struct RunOptions {
    pub headless: bool,
    /// macOS guests: boot into recoveryOS.
    pub recovery: bool,
    /// Boot with this ISO attached instead of the configured one.
    pub iso: Option<PathBuf>,
    /// Ignore (and delete) a suspended state instead of resuming it.
    pub fresh: bool,
}

/// Signals other processes send to a running VM.
pub enum ControlSignal {
    /// SIGTERM / SIGINT: ask the guest to shut down (a second one forces it off).
    Shutdown,
    /// SIGUSR1: save the VM state to disk and exit.
    Suspend,
    /// SIGUSR2: pull the plug.
    ForceStop,
}

impl ControlSignal {
    pub fn signal(&self) -> i32 {
        match self {
            ControlSignal::Shutdown => libc::SIGTERM,
            ControlSignal::Suspend => libc::SIGUSR1,
            ControlSignal::ForceStop => libc::SIGUSR2,
        }
    }
}

thread_local! {
    static CONTROLLER: OnceCell<Retained<Controller>> = const { OnceCell::new() };
}

/// Terminal settings to restore on exit when we put stdin in raw mode.
static ORIGINAL_TERMIOS: Mutex<Option<libc::termios>> = Mutex::new(None);

/// Print a status line; uses CRLF because the terminal may be in raw mode.
fn status(msg: &str) {
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r\x1b[2m[ferro]\x1b[0m {msg}\r\n");
}

fn restore_terminal() {
    if let Some(t) = ORIGINAL_TERMIOS.lock().unwrap().take() {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
    }
}

fn exit(code: i32) -> ! {
    restore_terminal();
    std::process::exit(code)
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
fn full_screen_hint_text(capturing_keys: bool) -> String {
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

/// A dark rounded label telling the user how to leave full screen; starts hidden.
fn full_screen_hint(mtm: MainThreadMarker) -> Retained<NSBox> {
    let label = NSTextField::labelWithString(&ns_str(&full_screen_hint_text(false)), mtm);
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

const PRESSURE_WARN: i32 = 2;
const PRESSURE_CRITICAL: i32 = 4;

/// Start taking memory from the guest once macOS has less than this percentage free.
const FREE_PCT_LOW: i32 = 20;
/// Only give memory back once macOS has at least this percentage free.
const FREE_PCT_HIGH: i32 = 35;

fn sysctl_i32(name: &std::ffi::CStr, default: i32) -> i32 {
    let mut value = default;
    let mut len = std::mem::size_of::<i32>();
    let r = unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut len, std::ptr::null_mut(), 0) };
    if r == 0 { value } else { default }
}

/// macOS's memory pressure level: 1 normal, [`PRESSURE_WARN`] or [`PRESSURE_CRITICAL`].
fn host_memory_pressure() -> i32 {
    sysctl_i32(c"kern.memorystatus_vm_pressure_level", 1)
}

/// Percentage of the Mac's memory that is free or cheap to reclaim, as `memory_pressure` reports it.
fn host_free_percent() -> i32 {
    sysctl_i32(c"kern.memorystatus_level", 100)
}

/// The memory watch's next move for a guest with `full` bytes of memory whose balloon target is
/// `current`, given how much memory macOS has to spare.
#[derive(Debug, PartialEq, Eq)]
enum BalloonMove {
    Shrink(u64),
    Hold,
    Grow(u64),
}

fn balloon_move(full: u64, current: u64, free_pct: i32, pressure: i32) -> BalloonMove {
    const MIB: u64 = 1 << 20;
    // Small steps let the guest drop disk cache first instead of losing memory it is using.
    let step = (full / 8).max(256 * MIB);
    // The guest can't tell us what it needs, so never squeeze it below this.
    let floor = (full / 4).max(full.min(1 << 30)) & !(MIB - 1);
    let current = current.min(full);
    let tight = pressure >= PRESSURE_WARN || free_pct < FREE_PCT_LOW;
    let roomy = pressure < PRESSURE_WARN && free_pct >= FREE_PCT_HIGH;
    if tight && current > floor {
        let step = if pressure >= PRESSURE_CRITICAL { step * 2 } else { step };
        BalloonMove::Shrink(current.saturating_sub(step).max(floor) & !(MIB - 1))
    } else if roomy && current < full {
        BalloonMove::Grow((current + step).min(full) & !(MIB - 1))
    } else {
        BalloonMove::Hold
    }
}

fn state_name(state: VZVirtualMachineState) -> &'static str {
    match state {
        VZVirtualMachineState::Stopped => "Stopped",
        VZVirtualMachineState::Running => "Running",
        VZVirtualMachineState::Paused => "Paused",
        VZVirtualMachineState::Error => "Error",
        VZVirtualMachineState::Starting => "Starting",
        VZVirtualMachineState::Pausing => "Pausing",
        VZVirtualMachineState::Resuming => "Resuming",
        VZVirtualMachineState::Stopping => "Stopping",
        VZVirtualMachineState::Saving => "Saving",
        VZVirtualMachineState::Restoring => "Restoring",
        _ => "Unknown",
    }
}

pub fn run(bundle: Bundle, opts: RunOptions) -> Result<()> {
    match bundle.config.engine() {
        Engine::Qemu => return crate::qemu::run(bundle, opts.headless, opts.fresh, opts.iso),
        Engine::Ferro => return crate::vmm_engine::run(bundle, opts.headless, opts.fresh, opts.iso),
        Engine::Apple => {}
    }
    let mtm = MainThreadMarker::new().expect("VMs must be run from the main thread");
    if !unsafe { VZVirtualMachine::isSupported() } {
        bail!("virtualization is not supported on this Mac");
    }
    let lock = bundle.lock()?;

    let console = if opts.headless { Console::Stdio { read_fd: start_stdin_pump()? } } else { Console::LogFile };
    let config = machine::build(&bundle, &BuildOptions { console, iso: opts.iso.clone() })?;
    let can_save = unsafe { config.validateSaveRestoreSupportWithError() }.is_ok();
    let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &config) };

    let headless = opts.headless;
    let controller = Controller::new(mtm, vm, bundle, opts, can_save);
    unsafe { controller.ivars().vm.setDelegate(Some(ProtocolObject::from_ref(&*controller))) };
    CONTROLLER.with(|c| c.set(controller.clone()).ok());
    start_signal_thread()?;

    // Keep the lock alive for as long as the process runs.
    std::mem::forget(lock);

    if headless {
        status(&format!(
            "starting {:?}; serial console attached. Press Ctrl-] then ? for help.",
            controller.ivars().bundle.name()
        ));
        controller.start_vm();
        controller.start_state_timer();
        controller.start_memory_watch();
        let run_loop = NSRunLoop::currentRunLoop();
        loop {
            run_loop.run();
        }
    }

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    crate::util::set_dock_icon(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    app.run();
    Ok(())
}

/// Wire the terminal to the guest's serial port through a pipe, so we can intercept an
/// escape sequence (Ctrl-]) for controlling the VM.
fn start_stdin_pump() -> Result<RawFd> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        bail!("pipe() failed: {}", std::io::Error::last_os_error());
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);

    if unsafe { libc::isatty(0) } == 1 {
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(0, &mut t) } == 0 {
            *ORIGINAL_TERMIOS.lock().unwrap() = Some(t);
            let mut raw = t;
            unsafe { libc::cfmakeraw(&mut raw) };
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) };
        }
    }

    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 1024];
        let mut escaped = false;
        loop {
            let n = match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let mut out = Vec::with_capacity(n);
            for &b in &buf[..n] {
                if escaped {
                    escaped = false;
                    let action: Option<fn(&Controller)> = match b {
                        b'q' => Some(Controller::force_stop),
                        b's' => Some(Controller::request_shutdown),
                        b'p' => Some(Controller::toggle_pause),
                        b'z' => Some(Controller::suspend),
                        0x1d => {
                            out.push(0x1d);
                            None
                        }
                        _ => {
                            status(
                                "Ctrl-] then: s = shut down, q = force stop, p = pause/resume, z = suspend, Ctrl-] = send Ctrl-]",
                            );
                            None
                        }
                    };
                    if let Some(action) = action {
                        on_main(action);
                    }
                } else if b == 0x1d {
                    escaped = true;
                } else {
                    out.push(b);
                }
            }
            if !out.is_empty() && unsafe { libc::write(write_fd, out.as_ptr().cast(), out.len()) } < 0 {
                break;
            }
        }
    });
    Ok(read_fd)
}

fn on_main(action: fn(&Controller)) {
    DispatchQueue::main().exec_async(move || {
        CONTROLLER.with(|c| {
            if let Some(c) = c.get() {
                action(c);
            }
        })
    });
}

fn start_signal_thread() -> Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGUSR1, SIGUSR2, SIGHUP])?;
    std::thread::spawn(move || {
        for sig in signals.forever() {
            match sig {
                SIGINT | SIGTERM => on_main(Controller::request_shutdown),
                SIGUSR1 => on_main(Controller::suspend),
                SIGUSR2 => on_main(Controller::force_stop),
                _ => {}
            }
        }
    });
    Ok(())
}

pub struct Ivars {
    vm: Retained<VZVirtualMachine>,
    bundle: Bundle,
    opts: RunOptions,
    can_save: bool,
    window: OnceCell<Retained<NSWindow>>,
    view: OnceCell<Retained<VZVirtualMachineView>>,
    /// "Press ⌃⌘F to exit full screen", shown briefly on entering full screen.
    hint: OnceCell<Retained<NSBox>>,
    /// Bumped each time the hint is shown, so an older timer doesn't hide a newer hint.
    hint_generation: Cell<u32>,
    shutdown_requested: Cell<bool>,
    last_state: Cell<isize>,
    /// Memory-watch ticks in a row where the host could spare more memory for the guest.
    calm_ticks: Cell<u32>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Controller doesn't implement Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            self.build_window();
            self.start_vm();
            self.start_state_timer();
            self.start_memory_watch();
            let app = NSApplication::sharedApplication(self.mtm());
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            if self.state() == VZVirtualMachineState::Stopped || self.state() == VZVirtualMachineState::Error {
                return NSApplicationTerminateReply::TerminateNow;
            }
            self.prompt_close();
            NSApplicationTerminateReply::TerminateCancel
        }

        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _notification: &NSNotification) {
            self.enforce_full_screen_options();
        }
    }

    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> Bool {
            if self.state() == VZVirtualMachineState::Stopped || self.state() == VZVirtualMachineState::Error {
                return Bool::YES;
            }
            self.prompt_close();
            Bool::NO
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            // Zoom and full screen; live resizes are handled once they end.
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
            self.show_full_screen_hint();
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _notification: &NSNotification) {
            self.fit_guest_display();
        }

        #[unsafe(method(window:willUseFullScreenPresentationOptions:))]
        fn will_use_full_screen_options(
            &self,
            _window: &NSWindow,
            _proposed: NSApplicationPresentationOptions,
        ) -> NSApplicationPresentationOptions {
            self.wanted_full_screen_options()
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            exit(0);
        }
    }

    unsafe impl VZVirtualMachineDelegate for Controller {
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            status("guest shut down");
            exit(0);
        }

        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            self.fail(&format!("VM stopped with an error: {:#}", ns_error(error)));
        }

        #[unsafe(method(virtualMachine:networkDevice:attachmentWasDisconnectedWithError:))]
        fn network_disconnected(&self, _vm: &VZVirtualMachine, _dev: &VZNetworkDevice, error: &NSError) {
            status(&format!("network disconnected: {:#}", ns_error(error)));
        }
    }

    unsafe impl NSMenuItemValidation for Controller {
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> Bool {
            Bool::new(self.validate_item(item))
        }
    }

    impl Controller {
        #[unsafe(method(ferroShutdown:))]
        fn action_shutdown(&self, _sender: Option<&AnyObject>) {
            self.request_shutdown();
        }

        #[unsafe(method(ferroForceStop:))]
        fn action_force_stop(&self, _sender: Option<&AnyObject>) {
            self.force_stop();
        }

        #[unsafe(method(ferroTogglePause:))]
        fn action_toggle_pause(&self, _sender: Option<&AnyObject>) {
            self.toggle_pause();
        }

        #[unsafe(method(ferroSuspend:))]
        fn action_suspend(&self, _sender: Option<&AnyObject>) {
            self.suspend();
        }

        #[unsafe(method(ferroToggleCaptureKeys:))]
        fn action_toggle_capture(&self, _sender: Option<&AnyObject>) {
            self.toggle_capture_keys();
        }
    }
);

impl Controller {
    fn new(
        mtm: MainThreadMarker,
        vm: Retained<VZVirtualMachine>,
        bundle: Bundle,
        opts: RunOptions,
        can_save: bool,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            vm,
            bundle,
            opts,
            can_save,
            window: OnceCell::new(),
            view: OnceCell::new(),
            hint: OnceCell::new(),
            hint_generation: Cell::new(0),
            shutdown_requested: Cell::new(false),
            last_state: Cell::new(-1),
            calm_ticks: Cell::new(0),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn validate_item(&self, item: &NSMenuItem) -> bool {
        let vm = &self.ivars().vm;
        let Some(action) = item.action() else { return false };
        unsafe {
            if action == sel!(ferroTogglePause:) {
                let paused = self.state() == VZVirtualMachineState::Paused;
                item.setTitle(&ns_str(if paused { "Resume" } else { "Pause" }));
                return vm.canPause() || vm.canResume();
            }
            if action == sel!(ferroShutdown:) {
                return vm.canRequestStop();
            }
            if action == sel!(ferroForceStop:) {
                return vm.canStop();
            }
            if action == sel!(ferroSuspend:) {
                return self.ivars().can_save && (vm.canPause() || self.state() == VZVirtualMachineState::Paused);
            }
            if action == sel!(ferroToggleCaptureKeys:) {
                let on = self.ivars().view.get().is_some_and(|v| v.capturesSystemKeys());
                item.setState(if on { 1 } else { 0 });
                return true;
            }
        }
        true
    }

    fn state(&self) -> VZVirtualMachineState {
        unsafe { self.ivars().vm.state() }
    }

    fn name(&self) -> &str {
        self.ivars().bundle.name()
    }

    fn fail(&self, msg: &str) -> ! {
        status(msg);
        if !self.ivars().opts.headless {
            let alert = NSAlert::new(self.mtm());
            alert.setAlertStyle(NSAlertStyle::Critical);
            alert.setMessageText(&ns_str(&format!("{} stopped", self.name())));
            alert.setInformativeText(&ns_str(msg));
            alert.runModal();
        }
        exit(1);
    }

    /// Completion handler that turns errors into a fatal alert.
    fn completion(&self, what: &'static str, on_ok: impl Fn(&Controller) + 'static) -> RcBlock<dyn Fn(*mut NSError)> {
        let this = self.retain();
        RcBlock::new(move |err: *mut NSError| match completion_result(err) {
            Ok(()) => on_ok(&this),
            Err(e) => this.fail(&format!("{what} failed: {e:#}")),
        })
    }

    fn start_vm(&self) {
        let ivars = self.ivars();
        let state_file = ivars.bundle.saved_state_path();
        if state_file.exists() {
            if ivars.opts.fresh || !ivars.can_save {
                if !ivars.can_save {
                    status("this configuration can't restore saved state; cold booting");
                }
                let _ = std::fs::remove_file(&state_file);
            } else {
                status("resuming from saved state");
                let this = self.retain();
                let block = RcBlock::new(move |err: *mut NSError| {
                    // A saved state must never be restored twice: the disk has moved on.
                    let _ = std::fs::remove_file(this.ivars().bundle.saved_state_path());
                    match completion_result(err) {
                        Ok(()) => unsafe {
                            this.ivars().vm.resumeWithCompletionHandler(&this.completion("resume", |_| {}))
                        },
                        Err(e) => {
                            status(&format!("couldn't restore saved state ({e:#}); cold booting"));
                            this.cold_start();
                        }
                    }
                });
                unsafe {
                    ivars.vm.restoreMachineStateFromURL_completionHandler(&crate::util::file_url(&state_file), &block)
                };
                return;
            }
        }
        self.cold_start();
    }

    fn cold_start(&self) {
        let ivars = self.ivars();
        let done = self.completion("start", |c| status(&format!("{} is running", c.name())));
        unsafe {
            if ivars.bundle.config.os == GuestOs::Macos && ivars.opts.recovery {
                let opts = VZMacOSVirtualMachineStartOptions::new();
                opts.setStartUpFromMacOSRecovery(true);
                ivars.vm.startWithOptions_completionHandler(&opts, &done);
            } else {
                ivars.vm.startWithCompletionHandler(&done);
            }
        }
    }

    fn request_shutdown(&self) {
        let vm = &self.ivars().vm;
        if self.ivars().shutdown_requested.replace(true) || !unsafe { vm.canRequestStop() } {
            self.force_stop();
            return;
        }
        status("asking the guest to shut down (repeat to force)");
        if let Err(e) = unsafe { vm.requestStopWithError() } {
            status(&format!("shutdown request failed: {:#}", ns_error(&e)));
        }
    }

    fn force_stop(&self) {
        let vm = &self.ivars().vm;
        if !unsafe { vm.canStop() } {
            exit(0);
        }
        status("forcing VM off");
        unsafe { vm.stopWithCompletionHandler(&self.completion("stop", |_| exit(0))) };
    }

    fn toggle_pause(&self) {
        let vm = &self.ivars().vm;
        unsafe {
            if vm.canResume() {
                vm.resumeWithCompletionHandler(&self.completion("resume", |_| status("resumed")));
            } else if vm.canPause() {
                vm.pauseWithCompletionHandler(&self.completion("pause", |_| status("paused")));
            }
        }
    }

    fn suspend(&self) {
        if !self.ivars().can_save {
            status("this VM's configuration doesn't support saving state");
            return;
        }
        let vm = &self.ivars().vm;
        let save = |c: &Controller| {
            status("saving state…");
            let url = crate::util::file_url(&c.ivars().bundle.saved_state_path());
            unsafe {
                c.ivars().vm.saveMachineStateToURL_completionHandler(
                    &url,
                    &c.completion("save state", |c| {
                        status("state saved; powering off");
                        c.ivars().vm.stopWithCompletionHandler(&c.completion("stop", |_| exit(0)));
                    }),
                )
            };
        };
        unsafe {
            if self.state() == VZVirtualMachineState::Paused {
                save(self);
            } else if vm.canPause() {
                vm.pauseWithCompletionHandler(&self.completion("pause", save));
            }
        }
    }

    fn prompt_close(&self) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&ns_str(&format!("{} is still running", self.name())));
        alert.setInformativeText(&ns_str("Shutting down asks the guest to power off cleanly."));
        let mut actions: Vec<fn(&Controller)> = Vec::new();
        let mut add = |title: &str, action: fn(&Controller)| {
            alert.addButtonWithTitle(&ns_str(title));
            actions.push(action);
        };
        add("Shut Down", Controller::request_shutdown);
        if self.ivars().can_save {
            add("Suspend", Controller::suspend);
        }
        add("Force Stop", Controller::force_stop);
        add("Cancel", |_| {});
        let idx = (alert.runModal() - NSAlertFirstButtonReturn) as usize;
        if let Some(action) = actions.get(idx) {
            action(self);
        }
    }

    fn start_state_timer(&self) {
        let this = self.retain();
        let block = RcBlock::new(move |_timer| {
            let state = this.state();
            if this.ivars().last_state.replace(state.0) == state.0 {
                return;
            }
            if state == VZVirtualMachineState::Running {
                this.fit_guest_display();
            }
            if let Some(window) = this.ivars().window.get() {
                window.setTitle(&ns_str(&format!("{} — {}", this.name(), state_name(state))));
            }
        });
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.5, true, &block) };
    }

    /// Give memory back to macOS as it runs short, a step at a time, using the guest's balloon
    /// driver; otherwise a guest holds on to everything it has touched, mostly as disk cache.
    /// The guest gets its memory back, also a step at a time, once macOS has room again.
    fn start_memory_watch(&self) {
        const TICK_SECS: f64 = 5.0;
        /// How long the host must stay roomy before each step of memory goes back to the guest.
        const CALM_TICKS: u32 = 3;
        let this = self.retain();
        let block = RcBlock::new(move |_timer| {
            if this.state() != VZVirtualMachineState::Running {
                return;
            }
            let devices = unsafe { this.ivars().vm.memoryBalloonDevices() };
            let Some(balloon) =
                devices.firstObject().and_then(|d| d.downcast::<VZVirtioTraditionalMemoryBalloonDevice>().ok())
            else {
                return;
            };
            let full = this.ivars().bundle.config.memory_mib << 20;
            let current = unsafe { balloon.targetVirtualMachineMemorySize() };
            let free_pct = host_free_percent();
            let calm = &this.ivars().calm_ticks;
            let target = match balloon_move(full, current, free_pct, host_memory_pressure()) {
                BalloonMove::Shrink(target) => {
                    calm.set(0);
                    status(&format!(
                        "macOS has {free_pct}% memory free; asking the guest to shrink to {} MiB",
                        target >> 20
                    ));
                    target
                }
                BalloonMove::Grow(target) => {
                    calm.set(calm.get() + 1);
                    if calm.get() < CALM_TICKS {
                        return;
                    }
                    calm.set(0);
                    status(&format!("macOS has {free_pct}% memory free; the guest can grow to {} MiB", target >> 20));
                    target
                }
                BalloonMove::Hold => {
                    calm.set(0);
                    return;
                }
            };
            unsafe { balloon.setTargetVirtualMachineMemorySize(target) };
        });
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(TICK_SECS, true, &block) };
    }

    fn build_window(&self) {
        let mtm = self.mtm();
        let ivars = self.ivars();
        let display = &ivars.bundle.config.display;

        // macOS guests render at Retina density, so one guest pixel maps to one screen pixel.
        // Linux installers and desktops don't scale themselves up, so there one guest pixel
        // maps to one point; otherwise text comes out half size on a Retina screen.
        let screen = NSScreen::mainScreen(mtm);
        let scale =
            if self.retina_guest() { screen.as_ref().map(|s| s.backingScaleFactor()).unwrap_or(2.0) } else { 1.0 };
        let mut size = NSSize::new(display.width as f64 / scale, display.height as f64 / scale);
        if let Some(screen) = &screen {
            let visible = screen.visibleFrame().size;
            let fit = (visible.width * 0.9 / size.width).min(visible.height * 0.9 / size.height).min(1.0);
            size = NSSize::new(size.width * fit, size.height * fit);
        }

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
        window.setTitle(&ns_str(self.name()));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));

        let view = unsafe { VZVirtualMachineView::new(mtm) };
        unsafe {
            view.setVirtualMachine(Some(&ivars.vm));
            // Off by default: while it's on, the view takes shortcuts like ⌃⌘F before
            // Ferro sees them. Machine ▸ Capture System Keys turns it on.
            view.setCapturesSystemKeys(false);
            // Resize the guest display to follow the window. The view does this in screen
            // pixels, which suits only Retina guests; fit_guest_display does it in points.
            view.setAutomaticallyReconfiguresDisplay(self.retina_guest());
        }
        // The VM view fills a container so the full screen hint can sit on top of it.
        let container = NSView::new(mtm);
        container.setWantsLayer(true);
        window.setContentView(Some(&container));
        view.setFrame(container.bounds());
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        container.addSubview(&view);
        let hint = full_screen_hint(mtm);
        container.addSubview(&hint);
        ivars.hint.set(hint).ok();
        self.watch_shortcuts();
        window.makeFirstResponder(Some(&view));
        window.center();
        window.makeKeyAndOrderFront(None);

        self.build_menus();
        ivars.window.set(window).ok();
        ivars.view.set(view).ok();
    }

    /// Whether the guest renders at Retina density (pixels per inch in its display config).
    fn retina_guest(&self) -> bool {
        self.ivars().bundle.config.os == GuestOs::Macos
    }

    /// Non-Retina guests: resize the guest display to the window's size in points.
    fn fit_guest_display(&self) {
        if self.retina_guest() || self.state() != VZVirtualMachineState::Running {
            return;
        }
        let Some(view) = self.ivars().view.get() else { return };
        let size = view.bounds().size;
        let size = NSSize::new(size.width.round(), size.height.round());
        unsafe {
            let devices = self.ivars().vm.graphicsDevices();
            let Some(display) = devices.firstObject().and_then(|d| d.displays().firstObject()) else { return };
            let current = display.sizeInPixels();
            if size.width < 1.0 || (current.width == size.width && current.height == size.height) {
                return;
            }
            if let Err(e) = display.reconfigureWithSizeInPixels_error(size) {
                status(&format!("couldn't resize the guest display: {:#}", ns_error(&e)));
            }
        }
    }

    /// Show how to leave full screen for a few seconds, then fade the hint out.
    fn show_full_screen_hint(&self) {
        let (Some(hint), Some(view)) = (self.ivars().hint.get(), self.ivars().view.get()) else { return };
        if let Some(label) = hint.contentView().and_then(|v| v.downcast::<NSTextField>().ok()) {
            label.setStringValue(&ns_str(&full_screen_hint_text(self.capturing_keys())));
            label.sizeToFit();
            hint.sizeToFit();
        }
        let bounds = view.bounds();
        let size = hint.frame().size;
        hint.setFrameOrigin(NSPoint::new(
            ((bounds.size.width - size.width) / 2.0).round(),
            bounds.size.height - size.height - 48.0,
        ));
        hint.setAlphaValue(1.0);
        hint.setHidden(false);
        let generation = self.ivars().hint_generation.get() + 1;
        self.ivars().hint_generation.set(generation);
        let after = |secs: f64, action: fn(&NSBox)| {
            let this = self.retain();
            let block = RcBlock::new(move |_timer| {
                if this.ivars().hint_generation.get() == generation
                    && let Some(hint) = this.ivars().hint.get()
                {
                    action(hint);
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

    fn is_full_screen(&self) -> bool {
        self.ivars().window.get().is_some_and(|w| w.styleMask().contains(NSWindowStyleMask::FullScreen))
    }

    fn capturing_keys(&self) -> bool {
        self.ivars().view.get().is_some_and(|v| unsafe { v.capturesSystemKeys() })
    }

    fn toggle_capture_keys(&self) {
        if let Some(view) = self.ivars().view.get() {
            unsafe { view.setCapturesSystemKeys(!view.capturesSystemKeys()) };
        }
        self.enforce_full_screen_options();
        // The way out of full screen just changed, so say what it is now.
        if self.is_full_screen() {
            self.show_full_screen_hint();
        }
    }

    fn toggle_full_screen(&self) {
        if let Some(window) = self.ivars().window.get() {
            window.toggleFullScreen(None);
        }
    }

    /// Full screen keeps the menu bar, title bar and Dock hidden the whole time, rather
    /// than sliding them in at the screen edges. While system keys are captured the menu
    /// bar can still slide in, so the Machine menu stays reachable with the mouse.
    fn wanted_full_screen_options(&self) -> NSApplicationPresentationOptions {
        let menu_bar = if self.capturing_keys() {
            NSApplicationPresentationOptions::AutoHideMenuBar
        } else {
            NSApplicationPresentationOptions::HideMenuBar
        };
        NSApplicationPresentationOptions::FullScreen | NSApplicationPresentationOptions::HideDock | menu_bar
    }

    /// macOS sets the full screen options when the window enters full screen; set them
    /// again whenever the VM becomes active, in case something reset them.
    fn enforce_full_screen_options(&self) {
        if !self.is_full_screen() {
            return;
        }
        let app = NSApplication::sharedApplication(self.mtm());
        let want = self.wanted_full_screen_options();
        let have = app.presentationOptions();
        if have != want {
            status(&format!("full screen options were {:#x}; setting {:#x}", have.0, want.0));
            app.setPresentationOptions(want);
        }
    }

    /// Handle the window's shortcuts before the VM view sees them: the view passes
    /// key combinations to the guest, so menu key equivalents alone don't fire.
    fn watch_shortcuts(&self) {
        let this = self.retain();
        let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            let e = unsafe { event.as_ref() };
            let relevant = NSEventModifierFlags::Control
                | NSEventModifierFlags::Option
                | NSEventModifierFlags::Command
                | NSEventModifierFlags::Shift;
            let mods = e.modifierFlags() & relevant;
            let key = e.charactersIgnoringModifiers().map(|c| c.to_string().to_lowercase()).unwrap_or_default();
            let ctrl_cmd = NSEventModifierFlags::Control | NSEventModifierFlags::Command;
            let opt_cmd = NSEventModifierFlags::Option | NSEventModifierFlags::Command;
            let action: Option<fn(&Controller)> = match key.as_str() {
                "f" if mods == ctrl_cmd => Some(Controller::toggle_full_screen),
                "p" if mods == opt_cmd => Some(Controller::toggle_pause),
                "z" if mods == opt_cmd => Some(Controller::suspend),
                "s" if mods == opt_cmd => Some(Controller::request_shutdown),
                "." if mods == opt_cmd => Some(Controller::force_stop),
                "k" if mods == opt_cmd => Some(Controller::toggle_capture_keys),
                _ => None,
            };
            match action {
                Some(action) => {
                    action(&this);
                    std::ptr::null_mut()
                }
                None => event.as_ptr(),
            }
        });
        unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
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
                item(&format!("Quit {}", self.name()), Some(sel!(terminate:)), "q", cmd, false),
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
                NSMenuItem::separatorItem(mtm),
                item("Capture System Keys", Some(sel!(ferroToggleCaptureKeys:)), "k", cmd_opt, true),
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn holds_while_macos_has_room() {
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, 1), BalloonMove::Hold);
        // Between the thresholds nothing moves either way.
        assert_eq!(balloon_move(8 * GIB, 6 * GIB, 25, 1), BalloonMove::Hold);
    }

    #[test]
    fn shrinks_in_steps_down_to_the_floor() {
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 10, 1), BalloonMove::Shrink(7 * GIB));
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, PRESSURE_WARN), BalloonMove::Shrink(7 * GIB));
        assert_eq!(balloon_move(8 * GIB, 8 * GIB, 50, PRESSURE_CRITICAL), BalloonMove::Shrink(6 * GIB));
        assert_eq!(balloon_move(8 * GIB, 2 * GIB + GIB / 2, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(2 * GIB));
        assert_eq!(balloon_move(8 * GIB, 2 * GIB, 5, PRESSURE_CRITICAL), BalloonMove::Hold);
    }

    #[test]
    fn small_guests_keep_at_least_a_gigabyte() {
        assert_eq!(balloon_move(2 * GIB, 2 * GIB, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(GIB + GIB / 2));
        assert_eq!(balloon_move(2 * GIB, GIB + GIB / 2, 5, PRESSURE_CRITICAL), BalloonMove::Shrink(GIB));
        assert_eq!(balloon_move(GIB, GIB, 5, PRESSURE_CRITICAL), BalloonMove::Hold);
    }

    #[test]
    fn grows_back_in_steps() {
        assert_eq!(balloon_move(8 * GIB, 2 * GIB, 40, 1), BalloonMove::Grow(3 * GIB));
        assert_eq!(balloon_move(8 * GIB, 7 * GIB + GIB / 2, 40, 1), BalloonMove::Grow(8 * GIB));
        assert_eq!(balloon_move(8 * GIB, 6 * GIB, 40, PRESSURE_WARN), BalloonMove::Shrink(5 * GIB));
    }
}
