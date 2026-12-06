//! The Ferro app, built with GPUI and gpui-component.
//!
//! The app owns no VMs itself: each running VM is a `ferro --run` child process with
//! its own native display window, and macOS installs run as `ferro --install-macos`
//! children that stream progress back. This window lists VMs, edits their settings,
//! and controls those processes. State is re-read from disk twice a second, so
//! changes made by VM processes (or by hand) show up on their own.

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

use crate::bundle::Bundle;
use crate::config::{GuestOs, VmConfig};
use crate::macos::{Report, parse_report};
use crate::manager::{self, Status};
use crate::runner::ControlSignal;
use crate::update;

actions!(ferro, [Quit, NewVm]);

pub const LINUX_LOGO: &str = "ferro/linux.svg";
pub const APPLE_LOGO: &str = "ferro/apple.svg";
pub const WINDOWS_LOGO: &str = "ferro/windows.svg";
/// The Ferro mark in two layers, so each can take its own color.
pub const MARK: &str = "ferro/mark.svg";
pub const MARK_ACCENT: &str = "ferro/mark-accent.svg";

/// gpui-kit's icons plus Ferro's own artwork.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let data: &'static [u8] = match path {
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
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("cmd-n", NewVm, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_menus([Menu {
            name: "Ferro".into(),
            items: vec![
                MenuItem::action("New Virtual Machine…", NewVm),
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
            Theme::sync_system_appearance(Some(window), cx);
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

#[derive(Clone, PartialEq)]
pub enum Page {
    Empty,
    New,
    Vm(String),
    Job(String),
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

/// A VM process we launched, watched so a failed start can be reported.
struct Launch {
    name: String,
    child: Child,
}

pub struct FerroApp {
    focus: FocusHandle,
    pub vms: Vec<VmRow>,
    pub page: Page,
    pub form: create::NewForm,
    /// The VM page's "grow disk to" field, in GB.
    pub resize_input: Entity<InputState>,
    pub jobs: Vec<Job>,
    launches: Vec<Launch>,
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
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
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
            form: create::NewForm::new(name_input, disk_input),
            resize_input,
            jobs: Vec::new(),
            launches: Vec::new(),
            rosetta_install: None,
            banner: None,
            new_release: None,
            dismissed_release: None,
            updating: false,
            _subscriptions: vec![appearance],
        };
        app.reload();
        app.page = match app.vms.first() {
            Some(vm) => Page::Vm(vm.name.clone()),
            None => Page::Empty,
        };
        app
    }

    fn reload(&mut self) {
        self.vms = Bundle::list().unwrap_or_default().iter().map(VmRow::load).collect();
    }

    pub fn vm(&self, name: &str) -> Option<&VmRow> {
        self.vms.iter().find(|v| v.name == name)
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

        // Reap VM processes; a non-zero exit means it failed to start or crashed.
        let mut failures = Vec::new();
        self.launches.retain_mut(|l| match l.child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    failures.push(format!("{} stopped with an error: {}", l.name, manager::run_log_tail(&l.name)));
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
            if status.success() && crate::machine::rosetta_availability() == "installed" {
                self.info("Rosetta is installed.", cx);
            } else {
                self.error("Rosetta wasn't installed.", cx);
            }
        }

        // Keep the selection pointing at something that exists.
        let valid = match &self.page {
            Page::Vm(n) => self.vm(n).is_some(),
            Page::Job(n) => self.jobs.iter().any(|j| &j.name == n),
            Page::Empty => self.vms.is_empty(),
            Page::New => true,
        };
        if !valid {
            self.page = match self.vms.first() {
                Some(vm) => Page::Vm(vm.name.clone()),
                None => Page::Empty,
            };
        }
        cx.notify();
    }

    pub fn select(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        cx.notify();
    }

    pub fn open_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form.reset(window, cx);
        self.page = Page::New;
        cx.notify();
    }

    pub fn start(&mut self, name: &str, recovery: bool, fresh: bool, cx: &mut Context<Self>) {
        let result = manager::start(name, manager::StartOptions { recovery, fresh });
        if let Some(child) = self.report(&format!("Couldn't start {name}"), result, cx) {
            self.launches.push(Launch { name: name.to_string(), child });
            self.banner = None;
        }
    }

    pub fn control(&mut self, name: &str, sig: ControlSignal, cx: &mut Context<Self>) {
        let result = manager::signal(name, sig);
        self.report(&format!("Couldn't control {name}"), result, cx);
    }

    pub fn edit(&mut self, name: &str, f: impl FnOnce(&mut VmConfig), cx: &mut Context<Self>) {
        let result = manager::edit(name, f);
        self.report("Couldn't save settings", result, cx);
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

    pub fn install_rosetta(&mut self, cx: &mut Context<Self>) {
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
        self.page = match self.vms.first() {
            Some(vm) => Page::Vm(vm.name.clone()),
            None => Page::Empty,
        };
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
        };
        div()
            .size_full()
            .flex()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NewVm, window, cx| this.open_new(window, cx)))
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .children(self.new_release.clone().map(|r| self.render_release(r, cx)))
                    .children(self.banner.clone().map(|b| self.render_banner(b, cx)))
                    .child(div().flex_1().min_h_0().child(content)),
            )
    }
}
