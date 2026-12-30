//! The Ferro app, built with GPUI and gpui-component.
//!
//! The app owns no VMs itself: each running VM is a `ferro --run` child process with
//! its own native display window, and macOS installs run as `ferro --install-macos`
//! children that stream progress back. Windows programs run the same way, in
//! `ferro --run-exe` children (see `wine.rs`). This window lists VMs and bottles, edits
//! their settings, and controls those processes. State is re-read from disk twice a second, so
//! changes made by VM processes (or by hand) show up on their own.

mod apps;
mod create;
mod detail;
mod sidebar;
mod widgets;

use std::borrow::Cow;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gpui_kit::component::input::InputState;
use gpui_kit::component::{ActiveTheme, Icon, Theme, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::bottle::{Bottle, BottleConfig, Shortcut};
use crate::bundle::Bundle;
use crate::config::{GuestOs, VmConfig};
use crate::macos::{Report, parse_report};
use crate::manager::{self, Status};
use crate::runner::ControlSignal;
use crate::{update, wine, wine_install};

actions!(ferro, [Quit, NewVm, NewBottle, SaveSettings, CancelSettings]);

pub const LINUX_LOGO: &str = "ferro/linux.svg";
pub const APPLE_LOGO: &str = "ferro/apple.svg";
pub const WINDOWS_LOGO: &str = "ferro/windows.svg";
/// The Ferro mark in two layers, so each can take its own color.
pub const MARK: &str = "ferro/mark.svg";
pub const MARK_ACCENT: &str = "ferro/mark-accent.svg";

/// Apply the same surfaces and control colors to Ferro and GPUI components
/// each time macOS switches appearance.
fn sync_theme(window: &mut Window, cx: &mut App) {
    Theme::sync_system_appearance(Some(window), cx);
    Theme::update(cx, |theme| {
        let dark = theme.is_dark();
        let color = |light, night| Hsla::from(rgb(if dark { night } else { light }));
        theme.background = color(0xf8f8fa, 0x202022);
        theme.foreground = color(0x202024, 0xf5f5f7);
        theme.muted_foreground = color(0x606068, 0xb8b8c0);
        theme.border = color(0xdcdce1, 0x414145);
        theme.group_box = color(0xffffff, 0x2c2c2e);
        theme.group_box_foreground = theme.foreground;
        theme.popover = theme.group_box;
        theme.popover_foreground = theme.foreground;
        theme.sidebar = color(0xeeeef1, 0x28282b);
        theme.sidebar_foreground = theme.foreground;
        theme.sidebar_border = theme.border;
        theme.sidebar_accent = color(0xe0e0e6, 0x39393e);
        theme.accent = theme.sidebar_accent;
        theme.accent_foreground = theme.foreground;
        theme.input = color(0xcdcdd4, 0x49494e);
        theme.secondary = color(0xe9e9ef, 0x39393e);
        theme.secondary_foreground = theme.foreground;
        theme.secondary_hover = color(0xdddde4, 0x44444a);
        theme.secondary_active = color(0xd1d1da, 0x505057);

        theme.primary = color(0x1264cc, 0x206bd3);
        theme.primary_hover = color(0x0e58b7, 0x2271db);
        theme.primary_active = color(0x0b4a9c, 0x1559b5);
        theme.primary_foreground = white();
        theme.sidebar_primary = theme.primary;
        theme.sidebar_primary_foreground = theme.primary_foreground;
        theme.ring = color(0x1264cc, 0x6eaeff);
        theme.switch = color(0xbcbcc4, 0x595960);
        theme.switch_thumb = white();
        theme.slider_bar = theme.primary;
        theme.slider_thumb = white();
        theme.progress_bar = theme.primary;

        // GPUI buttons have their own palette, independent of the base colors.
        theme.button_foreground = theme.foreground;
        theme.button_hover = theme.secondary_hover;
        theme.button_active = theme.secondary_active;
        theme.button_primary = theme.primary;
        theme.button_primary_hover = theme.primary_hover;
        theme.button_primary_active = theme.primary_active;
        theme.button_primary_foreground = theme.primary_foreground;
        theme.button_secondary = theme.secondary;
        theme.button_secondary_hover = theme.secondary_hover;
        theme.button_secondary_active = theme.secondary_active;
        theme.button_secondary_foreground = theme.secondary_foreground;
    });
}

/// gpui-kit's icons plus Ferro's own artwork.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let data: &'static [u8] = match path {
            "ferro/landscape.svg" => include_bytes!("../../assets/landscape.svg"),
            "ferro/trash.svg" => include_bytes!("../../assets/trash.svg"),
            LINUX_LOGO => include_bytes!("../../assets/os/linux.svg"),
            APPLE_LOGO => include_bytes!("../../assets/os/apple.svg"),
            WINDOWS_LOGO => include_bytes!("../../assets/os/windows.svg"),
            MARK => include_bytes!("../../assets/logo/ferro-mark-base.svg"),
            MARK_ACCENT => include_bytes!("../../assets/logo/ferro-mark-accent.svg"),
            _ => return gpui_kit::assets::Assets.load(path),
        };
        Ok(Some(Cow::Borrowed(data)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

pub fn run() {
    // Remove the copy of Ferro the last update replaced, if nothing still runs from it.
    std::thread::spawn(update::clean_up);
    gpui_kit::application().with_assets(Assets).run(|cx: &mut App| {
        gpui_kit::init(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-s", SaveSettings, Some("VmSettings")),
            KeyBinding::new("escape", CancelSettings, Some("VmSettings")),
            KeyBinding::new("cmd-n", NewVm, None),
            KeyBinding::new("cmd-shift-n", NewBottle, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_menus([Menu {
            name: "Ferro".into(),
            items: vec![
                MenuItem::action("New Virtual Machine…", NewVm),
                MenuItem::action("Run Windows Apps…", NewBottle),
                MenuItem::separator(),
                MenuItem::action("Quit Ferro", Quit),
            ],
            disabled: false,
        }]);
        if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
            crate::util::set_dock_icon(mtm);
        }
        // VMs keep running in their own processes after the window closes.
        cx.on_window_closed(|cx, _| cx.quit()).detach();

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1100.), px(740.)), cx))),
            window_min_size: Some(size(px(860.), px(560.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Ferro".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(16.), px(18.))),
            }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            sync_theme(window, cx);
            cx.new(|cx| FerroApp::new(window, cx))
        })
        .expect("failed to open the Ferro window");
        cx.activate(true);
    });
}

/// A VM as shown in the UI, re-read from disk on every refresh.
#[derive(Clone)]
pub struct VmRow {
    pub name: String,
    pub config: VmConfig,
    pub status: Status,
    pub disk_size: u64,
    pub disk_usage: u64,
    pub path: PathBuf,
    pub ip: Option<String>,
    pub snapshots: Vec<manager::Snapshot>,
}

impl VmRow {
    fn load(b: &Bundle) -> VmRow {
        let status = manager::status_of(b);
        VmRow {
            name: b.name().to_string(),
            ip: if status.is_running() { manager::guest_ip(&b.config) } else { None },
            config: b.config.clone(),
            status,
            disk_size: b.disk_size(),
            disk_usage: b.disk_usage(),
            path: b.path.clone(),
            snapshots: manager::snapshots(b),
        }
    }
}

/// A bottle as shown in the UI, re-read from disk on every refresh.
#[derive(Clone)]
pub struct BottleRow {
    pub name: String,
    pub config: BottleConfig,
    /// The `ferro --run-exe` process that owns its running programs.
    pub running: Option<i32>,
    /// Whether Wine has set up its C: drive yet.
    pub initialized: bool,
    /// Programs installed into it, from its Start menu.
    pub shortcuts: Vec<Shortcut>,
    pub path: PathBuf,
}

impl BottleRow {
    fn load(b: &Bottle) -> BottleRow {
        BottleRow {
            name: b.name().to_string(),
            config: b.config.clone(),
            running: b.running_pid(),
            initialized: b.is_initialized(),
            shortcuts: b.shortcuts(),
            path: b.path.clone(),
        }
    }

    /// Its state in the terms VMs use, for the shared status widgets.
    pub fn status(&self) -> Status {
        self.running.map(Status::Running).unwrap_or(Status::Stopped)
    }
}

#[derive(Clone, PartialEq)]
pub enum Page {
    Empty,
    New,
    Vm(String),
    Job(String),
    NewBottle,
    Bottle(String),
}

/// Progress of a background macOS install, written by the thread reading its output.
#[derive(Default, Clone)]
pub struct JobState {
    pub phase: String,
    pub progress: Option<f32>,
    pub error: Option<String>,
    pub done: bool,
}

pub struct Job {
    pub name: String,
    pub state: Arc<Mutex<JobState>>,
    child: Child,
}

#[derive(Clone)]
pub struct Banner {
    pub error: bool,
    pub text: SharedString,
}

/// A VM or Windows program process we launched, watched so a failed start can be reported.
struct Launch {
    name: String,
    /// Where it logs, for the error report.
    log: PathBuf,
    child: Child,
}

pub struct FerroApp {
    focus: FocusHandle,
    pub vms: Vec<VmRow>,
    pub page: Page,
    editor: Option<detail::Editor>,
    pub form: create::NewForm,
    /// The VM page's "grow disk to" field, in GB.
    pub resize_input: Entity<InputState>,
    pub jobs: Vec<Job>,
    launches: Vec<Launch>,
    pub bottles: Vec<BottleRow>,
    pub bottle_form: apps::BottleForm,
    /// The Wine that runs bottles, looked for on every refresh.
    pub wine: Option<wine::Runtime>,
    /// The version that Wine reports, found in the background since it starts a process.
    pub wine_version: Option<(PathBuf, String)>,
    probing_wine_version: bool,
    /// A download of Ferro's own Wine, while one runs.
    pub wine_install: Option<Arc<Mutex<wine_install::Progress>>>,
    /// Why the last automatic Wine download failed, so it isn't retried on its own.
    pub wine_install_failed: Option<String>,
    /// Programs to run in bottles once Wine and Rosetta are ready: (bottle, program).
    pub pending_runs: Vec<(String, String)>,
    /// VMs to start once Rosetta is installed.
    pending_vm_starts: Vec<String>,
    /// Whether the last Rosetta install failed (or its license was declined), so it's only
    /// tried again when someone asks.
    pub rosetta_failed: bool,
    network_busy: bool,
    network_helpers: Vec<crate::network::Helper>,
    rosetta_install: Option<Child>,
    pub banner: Option<Banner>,
    /// A newer release of Ferro on GitHub, shown until dismissed.
    pub new_release: Option<update::Release>,
    /// The release whose notice was dismissed, so the daily check doesn't bring it back.
    dismissed_release: Option<String>,
    /// Whether that release is downloading and installing.
    pub updating: bool,
    _subscriptions: Vec<Subscription>,
}

impl FerroApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. ubuntu"));
        let digits = |s: &str, _: &mut App| s.len() <= 5 && s.chars().all(|c| c.is_ascii_digit());
        let disk_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(create::default_disk_gib(GuestOs::Linux).to_string())
                .validate(digits)
        });
        let resize_input = cx.new(|cx| InputState::new(window, cx).placeholder("New size").validate(digits));
        let bottle_name = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. games"));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            sync_theme(window, cx);
        });

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        // Look for a newer release now and then once a day.
        cx.spawn(async move |this, cx| {
            loop {
                match cx.background_executor().spawn(async { update::check() }).await {
                    Ok(Some(release)) => {
                        let shown = this.update(cx, |this, cx| {
                            if this.dismissed_release.as_deref() != Some(release.tag_name.as_str()) {
                                this.new_release = Some(release);
                                cx.notify();
                            }
                        });
                        if shown.is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("checking for updates: {e:#}"),
                }
                cx.background_executor().timer(Duration::from_secs(24 * 60 * 60)).await;
            }
        })
        .detach();

        let mut app = FerroApp {
            focus,
            vms: Vec::new(),
            page: Page::Empty,
            editor: None,
            form: create::NewForm::new(name_input, disk_input),
            resize_input,
            jobs: Vec::new(),
            launches: Vec::new(),
            bottles: Vec::new(),
            bottle_form: apps::BottleForm::new(bottle_name),
            wine: None,
            wine_version: None,
            probing_wine_version: false,
            wine_install: None,
            wine_install_failed: None,
            pending_runs: Vec::new(),
            pending_vm_starts: Vec::new(),
            rosetta_failed: false,
            network_busy: false,
            network_helpers: vec![],
            rosetta_install: None,
            banner: None,
            new_release: None,
            dismissed_release: None,
            updating: false,
            _subscriptions: vec![appearance],
        };
        app.reload();
        app.page = app.default_page();
        app
    }

    fn reload(&mut self) {
        self.vms = Bundle::list().unwrap_or_default().iter().map(VmRow::load).collect();
        self.bottles = Bottle::list().unwrap_or_default().iter().map(BottleRow::load).collect();
        self.wine = wine::find().ok();
        self.network_helpers = crate::network::Helper::active();
    }

    pub fn vm(&self, name: &str) -> Option<&VmRow> {
        self.vms.iter().find(|v| v.name == name)
    }

    pub fn bottle(&self, name: &str) -> Option<&BottleRow> {
        self.bottles.iter().find(|b| b.name == name)
    }

    /// The page to show when the current one goes away: the first VM, else the first bottle.
    pub fn default_page(&self) -> Page {
        match (self.vms.first(), self.bottles.first()) {
            (Some(vm), _) => Page::Vm(vm.name.clone()),
            (None, Some(b)) => Page::Bottle(b.name.clone()),
            (None, None) => Page::Empty,
        }
    }

    pub fn error(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.banner = Some(Banner { error: true, text: text.into() });
        cx.notify();
    }

    pub fn info(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.banner = Some(Banner { error: false, text: text.into() });
        cx.notify();
    }

    /// Show the outcome of an operation: errors become a banner.
    pub fn report<T>(&mut self, what: &str, result: Result<T>, cx: &mut Context<Self>) -> Option<T> {
        match result {
            Ok(v) => {
                self.reload();
                cx.notify();
                Some(v)
            }
            Err(e) => {
                self.error(format!("{what}: {e:#}"), cx);
                None
            }
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload();

        // Reap VM and Wine processes; a non-zero exit means it failed to start or crashed.
        let mut failures = Vec::new();
        self.launches.retain_mut(|l| match l.child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    failures.push(format!("{} stopped with an error: {}", l.name, manager::log_tail(&l.log)));
                }
                false
            }
            _ => true,
        });
        if let Some(msg) = failures.pop() {
            self.error(msg, cx);
        }

        // Finished macOS installs.
        let mut finished = None;
        for job in &mut self.jobs {
            let done = job.state.lock().unwrap().done;
            if done && job.child.try_wait().ok().flatten().is_some() {
                finished = Some(job.name.clone());
            }
        }
        if let Some(name) = finished {
            self.jobs.retain(|j| j.name != name);
            if self.page == Page::Job(name.clone()) {
                self.page = Page::Vm(name.clone());
            }
            self.info(format!("macOS is installed on {name}. Press Start to boot it."), cx);
        }

        if let Some(child) = &mut self.rosetta_install
            && let Ok(Some(status)) = child.try_wait()
        {
            self.rosetta_install = None;
            let installed = crate::machine::rosetta_availability() == "installed" && wine::rosetta_installed();
            self.rosetta_failed = !(status.success() && installed);
            if status.success() && installed {
                self.info("Rosetta is installed.", cx);
                for name in std::mem::take(&mut self.pending_vm_starts) {
                    self.start(&name, false, false, cx);
                }
            } else {
                self.pending_vm_starts.clear();
                self.pending_runs.clear();
                self.error(
                    "Rosetta wasn't installed, so Intel programs can't run. Try again, and accept Apple's license when macOS asks.",
                    cx,
                );
            }
        }

        self.refresh_wine(cx);

        // Keep the selection pointing at something that exists.
        let valid = match &self.page {
            Page::Vm(n) => self.vm(n).is_some(),
            Page::Job(n) => self.jobs.iter().any(|j| &j.name == n),
            Page::Bottle(n) => self.bottle(n).is_some(),
            Page::Empty => self.vms.is_empty() && self.bottles.is_empty(),
            Page::New | Page::NewBottle => true,
        };
        if !valid {
            self.editor = None;
            self.page = self.default_page();
        }
        cx.notify();
    }

    pub fn select(&mut self, page: Page, cx: &mut Context<Self>) {
        if matches!(page, Page::Bottle(_)) {
            self.ensure_windows_runtime(false, cx);
        }
        self.page = page;
        cx.notify();
    }

    pub fn open_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.reset(window, cx);
        self.page = Page::New;
        cx.notify();
    }

    pub fn start(&mut self, name: &str, recovery: bool, fresh: bool, cx: &mut Context<Self>) {
        // A Linux VM with Rosetta on needs Rosetta on the Mac: install it, then start.
        let needs_rosetta = self.vm(name).is_some_and(|vm| {
            let c = &vm.config;
            c.rosetta && c.os == GuestOs::Linux && c.engine() == crate::config::Engine::Apple
        });
        if needs_rosetta && crate::machine::rosetta_availability() == "not installed" {
            if !self.pending_vm_starts.iter().any(|n| n == name) {
                self.pending_vm_starts.push(name.to_string());
            }
            self.install_rosetta(cx);
            return self.info(format!("Installing Rosetta for {name}. It starts as soon as Rosetta is ready."), cx);
        }
        let result = manager::start(name, manager::StartOptions { recovery, fresh });
        if let Some(child) = self.report(&format!("Couldn't start {name}"), result, cx) {
            self.launches.push(Launch { name: name.to_string(), log: Bundle::path_for(name).join("run.log"), child });
            self.banner = None;
        }
    }

    pub fn control(&mut self, name: &str, sig: ControlSignal, cx: &mut Context<Self>) {
        let result = manager::signal(name, sig);
        self.report(&format!("Couldn't control {name}"), result, cx);
    }

    pub fn edit(&mut self, name: &str, f: impl FnOnce(&mut VmConfig), cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.editor
            && editor.draft.name == name
        {
            f(&mut editor.draft);
            cx.notify();
        }
    }

    pub fn clone_vm(&mut self, name: &str, cx: &mut Context<Self>) {
        let result = manager::clone(name);
        if let Some(new) = self.report(&format!("Couldn't clone {name}"), result, cx) {
            self.page = Page::Vm(new.clone());
            self.info(format!("Cloned {name} as {new}."), cx);
        }
    }

    pub fn delete_vm(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let usage = self.vm(name).map(|v| crate::util::format_size(v.disk_usage)).unwrap_or_default();
        let answer = window.prompt(
            PromptLevel::Critical,
            &format!("Delete {name}?"),
            Some(&format!("The virtual machine and its disk ({usage}) will be permanently deleted.")),
            &["Delete", "Cancel"],
            cx,
        );
        let name = name.to_string();
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| {
                    let result = manager::delete(&name);
                    this.report(&format!("Couldn't delete {name}"), result, cx);
                });
            }
        })
        .detach();
    }

    pub fn take_snapshot(&mut self, name: &str, cx: &mut Context<Self>) {
        let result = manager::take_snapshot(name);
        if self.report(&format!("Couldn't snapshot {name}"), result, cx).is_some() {
            self.info(format!("Took a snapshot of {name}."), cx);
        }
    }

    /// Restore or delete a snapshot after the user confirms.
    pub fn snapshot_action(
        &mut self,
        name: &str,
        id: &str,
        restore: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let when = id.parse().map(crate::util::format_time).unwrap_or_default();
        let (title, detail, button) = if restore {
            (
                format!("Restore {name} to {when}?"),
                "The VM's current disk, settings and any suspended session will be replaced. Take a snapshot first to keep them.",
                "Restore",
            )
        } else {
            (format!("Delete the snapshot from {when}?"), "This can't be undone.", "Delete")
        };
        let answer = window.prompt(PromptLevel::Warning, &title, Some(detail), &[button, "Cancel"], cx);
        let (name, id) = (name.to_string(), id.to_string());
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| {
                    if restore {
                        let result = manager::restore_snapshot(&name, &id);
                        if this.report(&format!("Couldn't restore {name}"), result, cx).is_some() {
                            this.editor = None;
                            this.info(format!("Restored {name} to {when}."), cx);
                        }
                    } else {
                        let result = manager::delete_snapshot(&name, &id);
                        this.report("Couldn't delete the snapshot", result, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn resize_disk(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let size = manager::parse_disk_gib(&self.resize_input.read(cx).value());
        let result = size.and_then(|gib| manager::resize_disk(name, gib << 30).map(|()| gib));
        if let Some(gib) = self.report("Couldn't resize the disk", result, cx) {
            self.resize_input.update(cx, |s, cx| s.set_value("", window, cx));
            self.info(
                format!("{name}'s disk is now {gib} GB. Grow its partition inside the guest to use the space."),
                cx,
            );
        }
    }

    pub fn reveal(&mut self, name: &str) {
        let _ = std::process::Command::new("open").arg("-R").arg(Bundle::path_for(name)).spawn();
    }

    /// Ask for a file or folder, then hand the chosen path to `then`.
    pub fn pick_path(
        &mut self,
        directories: bool,
        prompt: &str,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: Some(prompt.to_string().into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await
                && let Some(path) = paths.pop()
            {
                let _ = this.update(cx, |this, cx| then(this, path, cx));
            }
        })
        .detach();
    }

    /// Install Rosetta, Apple's translator for Intel code. It can't ship inside Ferro:
    /// it's part of macOS, installed by Apple's installer, which asks to accept its license.
    pub fn install_rosetta(&mut self, cx: &mut Context<Self>) {
        if self.rosetta_install.is_some() {
            return;
        }
        let result = manager::spawn_rosetta_install();
        if let Some(child) = self.report("Couldn't install Rosetta", result, cx) {
            self.rosetta_install = Some(child);
            self.info("Installing Rosetta… macOS may ask you to accept a license.", cx);
        }
    }

    pub fn rosetta_installing(&self) -> bool {
        self.rosetta_install.is_some()
    }

    pub fn start_macos_install(&mut self, vm: manager::NewMacVm, cx: &mut Context<Self>) {
        let result = manager::spawn_macos_install(&vm);
        let Some(mut child) = self.report("Couldn't start the macOS installer", result, cx) else { return };
        let state = Arc::new(Mutex::new(JobState { phase: "Starting…".into(), ..Default::default() }));
        let stdout = child.stdout.take().expect("installer stdout is piped");
        let shared = state.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let mut s = shared.lock().unwrap();
                match parse_report(&line) {
                    Some(Report::Phase(p)) => {
                        s.phase = p;
                        s.progress = None;
                    }
                    Some(Report::Progress(p)) => s.progress = Some(p),
                    Some(Report::Done) => s.done = true,
                    Some(Report::Error(e)) => s.error = Some(e),
                    None => {}
                }
            }
            let mut s = shared.lock().unwrap();
            if !s.done && s.error.is_none() {
                s.error = Some("The installer stopped unexpectedly.".into());
            }
        });
        self.page = Page::Job(vm.name.clone());
        self.jobs.push(Job { name: vm.name, state, child });
        self.banner = None;
        cx.notify();
    }

    /// Cancel (or dismiss a failed) install, removing its half-made VM.
    pub fn cancel_job(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(i) = self.jobs.iter().position(|j| j.name == name) {
            let mut job = self.jobs.remove(i);
            let _ = job.child.kill();
            let _ = job.child.wait();
            let path = Bundle::path_for(name);
            if path.join(crate::macos::INSTALLING_MARKER).exists() {
                let _ = std::fs::remove_dir_all(path);
            }
        }
        self.reload();
        self.page = self.default_page();
        cx.notify();
    }

    pub fn open_release(&mut self) {
        if let Some(release) = &self.new_release {
            let _ = std::process::Command::new("open").arg(&release.html_url).spawn();
        }
    }

    /// Whether this copy of Ferro can update itself; if not, the notice links to the release.
    pub fn can_self_update() -> bool {
        update::installed_app().is_some()
    }

    /// Ask, then download the new release, swap it in for this app and relaunch.
    pub fn install_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(release), Some(app)) = (self.new_release.clone(), update::installed_app()) else { return };
        if let Some(job) = self.jobs.first() {
            self.error(format!("Wait for macOS to finish installing on {} before updating Ferro.", job.name), cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("Update to Ferro {}?", release.version()),
            Some("Ferro will download the update and restart. Running VMs keep running."),
            &["Update", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.updating = true;
                cx.notify();
            });
            let result = cx
                .background_executor()
                .spawn(async move { update::install(&release, &app).and_then(|()| update::relaunch_when_done(&app)) })
                .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => cx.quit(),
                Err(e) => {
                    this.updating = false;
                    this.error(format!("Couldn't update Ferro: {e:#}"), cx);
                }
            });
        })
        .detach();
    }

    pub fn dismiss_release(&mut self, cx: &mut Context<Self>) {
        self.dismissed_release = self.new_release.take().map(|r| r.tag_name);
        cx.notify();
    }

    pub fn host_summary() -> String {
        format!(
            "{} CPUs · {} RAM",
            crate::machine::host_cpu_count(),
            crate::util::format_size(crate::machine::host_memory_bytes())
        )
    }

    pub fn os_icon(os: GuestOs) -> Icon {
        Icon::empty().path(match os {
            GuestOs::Linux => LINUX_LOGO,
            GuestOs::Macos => APPLE_LOGO,
            GuestOs::Windows => WINDOWS_LOGO,
        })
    }
}

impl Render for FerroApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page.clone() {
            Page::Empty => self.render_empty(cx).into_any_element(),
            Page::New => self.render_create(window, cx).into_any_element(),
            Page::Vm(name) => match self.vm(&name).cloned() {
                Some(vm) => self.render_detail(&vm, cx).into_any_element(),
                None => self.render_empty(cx).into_any_element(),
            },
            Page::Job(name) => self.render_job(&name, cx).into_any_element(),
            Page::NewBottle => self.render_new_bottle(cx).into_any_element(),
            Page::Bottle(name) => match self.bottle(&name).cloned() {
                Some(b) => self.render_bottle(&b, cx).into_any_element(),
                None => self.render_empty(cx).into_any_element(),
            },
        };
        div()
            .size_full()
            .flex()
            .track_focus(&self.focus)
            .when(self.editor.is_some(), |root| {
                root.key_context("VmSettings")
                    .on_action(cx.listener(|this, _: &SaveSettings, window, cx| this.close_editor(true, window, cx)))
                    .on_action(cx.listener(|this, _: &CancelSettings, window, cx| this.close_editor(false, window, cx)))
            })
            .when(self.editor.is_none(), |root| {
                root.on_action(cx.listener(|this, _: &NewVm, window, cx| this.open_new(window, cx)))
                    .on_action(cx.listener(|this, _: &NewBottle, window, cx| this.open_new_bottle(None, window, cx)))
                    // Drop a Windows program anywhere to run it.
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.dropped(paths, window, cx)))
            })
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .children(self.new_release.clone().map(|r| self.render_release(r, cx)))
                    .when(self.editor.is_none(), |pane| {
                        pane.children(self.banner.clone().map(|b| self.render_banner(b, cx)))
                    })
                    .child(div().flex_1().min_h_0().child(content)),
            )
            .children(self.render_editor(cx))
    }
}
