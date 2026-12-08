//! Windows apps: bottles, their page, and the page for making one. See `wine.rs`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{icon_tile, page, section, setting_row, status_pill};
use super::{BottleRow, FerroApp, Launch, Page};
use crate::bottle::{self, Bottle, BottleConfig, Graphics, Program};
use crate::{bundle, pe, wine, wine_install};

/// The "Run Windows Apps" page's fields.
pub struct BottleForm {
    pub name: Entity<InputState>,
    /// A program to run as soon as the bottle exists, usually an installer.
    pub program: Option<PathBuf>,
    /// What Ferro found in that program's header, or why it couldn't read it.
    pub program_info: Option<Result<pe::Kind, String>>,
}

impl BottleForm {
    pub fn new(name: Entity<InputState>) -> Self {
        BottleForm { name, program: None, program_info: None }
    }
}

/// A short description of a file for the Programs list.
fn describe(path: &Path, kind: Option<&pe::Kind>) -> String {
    if let Some(kind) = kind {
        return kind.summary();
    }
    match path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("msi") => "Windows Installer package".into(),
        Some("bat" | "cmd") => "Batch file".into(),
        Some("lnk") => "Shortcut".into(),
        _ => String::new(),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl FerroApp {
    /// Show the "Run Windows Apps" page, with `program` chosen if one was dropped or picked.
    pub fn open_new_bottle(&mut self, program: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_windows_runtime(false, cx);
        self.bottle_form.program = None;
        self.bottle_form.program_info = None;
        let base = program.as_deref().map(bottle::name_for_program).unwrap_or_else(|| "windows-apps".into());
        let name = bottle::unique_name(&base);
        self.bottle_form.name.update(cx, |s, cx| s.set_value(name, window, cx));
        if let Some(program) = program {
            self.choose_form_program(program, window, cx);
        }
        self.page = Page::NewBottle;
        cx.notify();
    }

    fn choose_form_program(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let is_exe = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        self.bottle_form.program_info = is_exe.then(|| pe::inspect(&path).map_err(|e| format!("{e:#}")));
        // Name the bottle after the program, unless a name was typed.
        let typed = self.bottle_form.name.read(cx).value().to_string();
        if typed.is_empty() || typed.starts_with("windows-apps") {
            let name = bottle::unique_name(&bottle::name_for_program(&path));
            self.bottle_form.name.update(cx, |s, cx| s.set_value(name, window, cx));
        }
        self.bottle_form.program = Some(path);
        cx.notify();
    }

    /// Ask for a file, then hand it to `then` with the window (to update text fields).
    fn pick_file(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await
                && let Some(path) = paths.pop()
            {
                let _ = this.update_in(cx, |this, window, cx| then(this, path, window, cx));
            }
        })
        .detach();
    }

    /// A file dropped on the window: run it in the bottle on screen, or make a bottle for it.
    pub fn dropped(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = paths.paths().first().cloned() else { return };
        match self.page.clone() {
            Page::Bottle(name) => self.run_in_bottle(&name, &path.to_string_lossy(), cx),
            _ => self.open_new_bottle(Some(path), window, cx),
        }
    }

    /// Get what Windows programs need, without asking anyone to install anything: Ferro's
    /// Wine, downloaded the first time, and Rosetta, which only Apple's installer can add
    /// (it asks to accept Apple's license). After a failure, only `retry` (someone pressing
    /// Run) tries again, so browsing bottles offline doesn't keep failing.
    pub fn ensure_windows_runtime(&mut self, retry: bool, cx: &mut Context<Self>) {
        if self.wine.is_none() && self.wine_install.is_none() && (retry || self.wine_install_failed.is_none()) {
            self.start_wine_install(cx);
        }
        if !wine::rosetta_installed() && (retry || !self.rosetta_failed) {
            self.install_rosetta(cx);
        }
    }

    /// Whether a program can start now, rather than wait for Wine or Rosetta.
    fn windows_runtime_ready(&self) -> bool {
        self.wine.is_some() && self.wine_install.is_none() && wine::rosetta_installed() && !self.rosetta_installing()
    }

    /// Keep Wine's details current: called on every refresh.
    pub(super) fn refresh_wine(&mut self, cx: &mut Context<Self>) {
        // A finished Wine download.
        let outcome = self.wine_install.as_ref().and_then(|s| s.lock().unwrap().outcome.clone());
        if let Some(outcome) = outcome {
            self.wine_install = None;
            self.wine_version = None;
            self.wine = wine::find().ok();
            match outcome {
                Ok(msg) => {
                    self.wine_install_failed = None;
                    self.info(msg, cx)
                }
                Err(e) => {
                    self.pending_runs.clear();
                    self.error(format!("Couldn't download Wine: {e}"), cx);
                    self.wine_install_failed = Some(e);
                }
            }
        }
        // Programs that were waiting for Wine or Rosetta.
        if !self.pending_runs.is_empty() && self.windows_runtime_ready() {
            for (bottle, program) in std::mem::take(&mut self.pending_runs) {
                self.run_in_bottle(&bottle, &program, cx);
            }
        }
        // `wine --version` starts a process, so ask once per Wine, off the main thread.
        if let Some(rt) = self.wine.clone()
            && self.wine_version.as_ref().map(|(p, _)| p) != Some(&rt.wine)
            && !self.probing_wine_version
        {
            self.probing_wine_version = true;
            cx.spawn(async move |this, cx| {
                let wine = rt.wine.clone();
                let version = cx.background_executor().spawn(async move { rt.version() }).await;
                let _ = this.update(cx, |this, cx| {
                    this.wine_version = Some((wine, version.unwrap_or_else(|| "Wine".into())));
                    this.probing_wine_version = false;
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub fn start_wine_install(&mut self, cx: &mut Context<Self>) {
        if self.wine_install.is_some() {
            return;
        }
        if self.wine.as_ref().is_some_and(|w| w.managed) && self.bottles.iter().any(|b| b.running.is_some()) {
            return self.error("Quit the Windows programs that are running before updating Wine.", cx);
        }
        self.wine_install_failed = None;
        let state = Arc::new(Mutex::new(wine_install::Progress { phase: "Starting…".into(), ..Default::default() }));
        let shared = state.clone();
        std::thread::spawn(move || {
            let result = wine_install::install(&shared).map_err(|e| format!("{e:#}"));
            shared.lock().unwrap().outcome = Some(result);
        });
        self.wine_install = Some(state);
        self.banner = None;
        cx.notify();
    }

    fn create_bottle(&mut self, cx: &mut Context<Self>) {
        let name = self.bottle_form.name.read(cx).value().trim().to_string();
        if let Err(e) = bundle::validate_name(&name) {
            return self.error(format!("{e:#}"), cx);
        }
        if Bottle::exists(&name) {
            return self.error(format!("A bottle named {name} already exists."), cx);
        }
        let program = self.bottle_form.program.clone();
        if let Some(Ok(kind)) = &self.bottle_form.program_info
            && let Some(problem) = kind.problem()
        {
            return self.error(format!("Wine can't run {}. {problem}", file_name(program.as_deref().unwrap())), cx);
        }
        let config = BottleConfig { name: name.clone(), created_at: bundle::now_secs(), ..Default::default() };
        if self.report("Couldn't create the bottle", Bottle::create(config), cx).is_none() {
            return;
        }
        self.page = Page::Bottle(name.clone());
        match program {
            Some(path) => self.run_in_bottle(&name, &path.to_string_lossy(), cx),
            // Set up the C: drive now, so it's ready by the time a program is chosen.
            None => {
                let ready = self.windows_runtime_ready();
                self.run_in_bottle(&name, "wineboot", cx);
                if ready {
                    self.info(format!("Created {name}. Wine is setting it up; then press Run Program…"), cx);
                }
            }
        }
    }

    /// Run a file (by full path) or one of Wine's tools (by name) in a bottle.
    pub fn run_in_bottle(&mut self, name: &str, program: &str, cx: &mut Context<Self>) {
        let what = Path::new(program).file_name().map(|n| n.to_string_lossy().into_owned());
        let what = what.unwrap_or_else(|| program.to_string());
        if !self.windows_runtime_ready() {
            // Check the program now, so a problem shows before the wait rather than after it.
            let checked = wine::Target::parse(program)
                .and_then(|t| wine::preflight(&t).and_then(|kind| t.wine_args(kind.as_ref(), &[]).map(|_| ())));
            if self.report(&format!("Couldn't run {what}"), checked, cx).is_none() {
                return;
            }
            if !self.pending_runs.iter().any(|(b, p)| b == name && p == program) {
                self.pending_runs.push((name.to_string(), program.to_string()));
            }
            self.ensure_windows_runtime(true, cx);
            let waiting_for = if self.wine.is_none() || self.wine_install.is_some() {
                "Wine has downloaded"
            } else {
                "Rosetta is installed"
            };
            return self.info(format!("{what} will start in {name} as soon as {waiting_for}."), cx);
        }
        let result = wine::launch(name, program);
        let Some((child, kind)) = self.report(&format!("Couldn't run {what}"), result, cx) else { return };
        let log = Bottle::path_for(name).join("run.log");
        self.launches.push(Launch { name: format!("{what} in {name}"), log, child });
        // Suggest DXVK for DirectX 9 to 11 games still on Wine's own renderer.
        let dxvk_hint = match &kind {
            Some(pe::Kind::Pe(pe))
                if pe.dxvk_capable()
                    && self.bottle(name).is_some_and(|b| b.config.graphics == Graphics::Auto)
                    && self.wine.as_ref().is_some_and(|w| w.has_vulkan() && !w.has_d3dmetal()) =>
            {
                Some(format!(
                    "It uses {}. If it runs slowly, try DXVK under Graphics & Performance.",
                    pe.graphics().unwrap_or("DirectX")
                ))
            }
            _ => None,
        };
        match kind.as_ref().and_then(pe::Kind::hint).map(String::from).or(dxvk_hint) {
            Some(hint) => self.info(format!("Starting {what}. {hint}"), cx),
            None => self.banner = None,
        }
        cx.notify();
    }

    pub fn stop_bottle(&mut self, name: &str, force: bool, cx: &mut Context<Self>) {
        let result = wine::stop(name, force);
        self.report(&format!("Couldn't stop the programs in {name}"), result, cx);
    }

    pub fn edit_bottle(&mut self, name: &str, f: impl FnOnce(&mut BottleConfig), cx: &mut Context<Self>) {
        let result = bottle::edit(name, f);
        self.report("Couldn't save settings", result, cx);
    }

    /// Keep a program in the bottle's list.
    fn add_program(&mut self, name: &str, path: PathBuf, cx: &mut Context<Self>) {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let kind = wine::Target::parse(&path.to_string_lossy())
            .and_then(|t| wine::preflight(&t).and_then(|k| t.wine_args(k.as_ref(), &[]).map(|_| k)));
        let Some(kind) = self.report(&format!("Can't add {}", file_name(&path)), kind, cx) else { return };
        let program = Program {
            name: path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            summary: describe(&path, kind.as_ref()),
            path,
        };
        self.edit_bottle(
            name,
            move |c| {
                if !c.programs.iter().any(|p| p.path == program.path) {
                    c.programs.push(program);
                }
            },
            cx,
        );
    }

    fn delete_bottle(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Critical,
            &format!("Delete {name}?"),
            Some("The bottle and every program installed in it will be permanently deleted. Files in your Mac's own folders are kept."),
            &["Delete", "Cancel"],
            cx,
        );
        let name = name.to_string();
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| {
                    let result = bottle::delete(&name);
                    this.report(&format!("Couldn't delete {name}"), result, cx);
                });
            }
        })
        .detach();
    }

    fn open_path(path: &Path, reveal: bool) {
        let mut cmd = std::process::Command::new("open");
        if reveal {
            cmd.arg("-R");
        }
        let _ = cmd.arg(path).spawn();
    }

    pub fn render_new_bottle(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.bottle_form;
        let (program_hint, program_ok) = match (&f.program, &f.program_info) {
            (None, _) => {
                (format!("Optional. An installer or program ({}) to run in the new bottle", wine::RUNNABLE), true)
            }
            (Some(p), Some(Ok(kind))) => match kind.problem() {
                Some(problem) => (format!("{} · {problem}", file_name(p)), false),
                None => (format!("{} · {}", file_name(p), kind.summary()), true),
            },
            (Some(p), Some(Err(e))) => (format!("{} · {e}", file_name(p)), false),
            (Some(p), None) => (format!("{} · {}", file_name(p), describe(p, None)), true),
        };
        let program_controls = h_flex()
            .gap_2()
            .child(Button::new("choose-program").small().label("Choose…").on_click(cx.listener(
                |this, _, window, cx| {
                    this.pick_file(window, cx, |this, path, window, cx| this.choose_form_program(path, window, cx))
                },
            )))
            .when(f.program.is_some(), |d| {
                d.child(Button::new("clear-program").small().ghost().label("Clear").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.bottle_form.program = None;
                        this.bottle_form.program_info = None;
                        cx.notify();
                    },
                )))
            });
        let program_row = setting_row("Program", Some(program_hint), program_controls, cx);
        // Wine and Rosetta needn't be ready: the program waits for them.
        let ready = program_ok;
        let children = vec![
            v_flex()
                .gap_1()
                .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("Run Windows Apps"))
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child(
                    "Windows programs run directly on your Mac through Wine, as in CrossOver: no virtual machine \
                     and no Windows license. Each bottle is a separate Windows setup, so programs in one can't \
                     break another.",
                ))
                .into_any_element(),
            section("Program", vec![program_row], cx).into_any_element(),
            section(
                "Bottle",
                vec![setting_row(
                    "Name",
                    Some("Letters, digits, '-', '_' and '.'".into()),
                    div().w(px(280.)).child(Input::new(&f.name)),
                    cx,
                )],
                cx,
            )
            .into_any_element(),
            section("Wine", self.wine_rows(cx), cx).into_any_element(),
            h_flex()
                .gap_2()
                .justify_end()
                .child(Button::new("cancel-bottle").ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                    let page = this.default_page();
                    this.select(page, cx);
                })))
                .child(
                    Button::new("create-bottle")
                        .primary()
                        .disabled(!ready)
                        .label(if f.program.is_some() { "Create & Run" } else { "Create" })
                        .on_click(cx.listener(|this, _, _, cx| this.create_bottle(cx))),
                )
                .into_any_element(),
        ];
        page("new-bottle", children)
    }

    /// Where Wine comes from, and a way to get it.
    fn wine_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        if let Some(state) = &self.wine_install {
            let s = state.lock().unwrap().clone();
            let percent = s.fraction.map(|f| f * 100.);
            rows.push(setting_row(
                &s.phase,
                percent.map(|p| format!("{p:.0}%")),
                div().w(px(220.)).child(Progress::new("wine-progress").value(percent.unwrap_or(0.))),
                cx,
            ));
            return rows;
        }
        let download = |label: &'static str, primary: bool, cx: &mut Context<Self>| {
            Button::new("download-wine")
                .small()
                .icon(IconName::ArrowDown)
                .label(label)
                .when(primary, |b| b.primary())
                .on_click(cx.listener(|this, _, _, cx| this.start_wine_install(cx)))
        };
        match &self.wine {
            None => {
                let (label, hint, button) = match &self.wine_install_failed {
                    Some(e) => ("Couldn't download Wine", e.clone(), "Try Again"),
                    None => (
                        "Wine downloads by itself",
                        "The first time a Windows program runs, Ferro downloads WineHQ's macOS build of Wine Staging (about 230 MB) and checks it against the SHA-256 GitHub lists for it".into(),
                        "Download Now",
                    ),
                };
                rows.push(setting_row(label, Some(hint), download(button, true, cx), cx));
            }
            Some(rt) => {
                let version = self.wine_version.as_ref().filter(|(p, _)| p == &rt.wine).map(|(_, v)| v.clone());
                let version = version.unwrap_or_else(|| "Wine".into());
                let source = if rt.managed { "Ferro's copy".to_string() } else { rt.wine.display().to_string() };
                let control = if rt.managed {
                    download("Check for Update", false, cx).into_any_element()
                } else {
                    div().into_any_element()
                };
                rows.push(setting_row(&version, Some(source), control, cx));
            }
        }
        if !wine::rosetta_installed() {
            let installing = self.rosetta_installing();
            rows.push(setting_row(
                if installing { "Installing Rosetta…" } else { "Rosetta isn't installed yet" },
                Some("Wine is Intel code, which Apple's Rosetta translates. It's part of macOS, so Ferro has Apple's installer add it before the first program runs, and macOS asks you to accept Apple's license".into()),
                Button::new("install-rosetta-now")
                    .small()
                    .label(if installing { "Installing…" } else { "Install Now" })
                    .disabled(installing)
                    .on_click(cx.listener(|this, _, _, cx| this.install_rosetta(cx))),
                cx,
            ));
        }
        rows
    }

    pub fn render_bottle(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut children = vec![self.bottle_header(b, cx).into_any_element()];
        if self.wine.is_none() {
            children.push(section("Wine", self.wine_rows(cx), cx).into_any_element());
        }
        children.push(self.programs_section(b, cx).into_any_element());
        children.push(self.graphics_section(b, cx).into_any_element());
        children.push(self.tools_section(b, cx).into_any_element());
        if self.wine.is_some() {
            children.push(section("Wine", self.wine_rows(cx), cx).into_any_element());
        }
        children.push(self.bottle_files_section(b, cx).into_any_element());
        page(format!("bottle-{}", b.name), children)
    }

    fn bottle_header(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &b.config;
        let graphics = match c.graphics {
            Graphics::Dxvk => "DXVK",
            Graphics::Auto if self.wine.as_ref().is_some_and(|w| w.has_d3dmetal()) => "D3DMetal",
            Graphics::Auto => "Wine graphics",
        };
        let installed = b.shortcuts.len() + c.programs.len();
        let subtitle = format!(
            "Windows apps · {graphics} · {}",
            match installed {
                0 if !b.initialized => "not set up yet".to_string(),
                0 => "no programs yet".to_string(),
                1 => "1 program".to_string(),
                n => format!("{n} programs"),
            }
        );
        let status = b.status();
        let label = if b.running.is_some() { "Running" } else { "Ready" };
        let (n1, n2, n3, n4) = (b.name.clone(), b.name.clone(), b.name.clone(), b.name.clone());
        let mut actions: Vec<AnyElement> = vec![
            Button::new("run-program")
                .primary()
                .icon(IconName::Play)
                .label("Run Program…")
                .tooltip("Run a program or installer in this bottle. You can also drop one on this window")
                .on_click(cx.listener(move |this, _, window, cx| {
                    let name = n1.clone();
                    this.pick_file(window, cx, move |this, path, _, cx| {
                        this.run_in_bottle(&name, &path.to_string_lossy(), cx)
                    });
                }))
                .into_any_element(),
        ];
        if b.running.is_some() {
            actions.push(
                Button::new("quit-programs")
                    .icon(IconName::Square)
                    .label("Quit All")
                    .tooltip("Ask every program in this bottle to quit. Press again to force them")
                    .on_click(cx.listener(move |this, _, _, cx| this.stop_bottle(&n2, false, cx)))
                    .into_any_element(),
            );
            actions.push(
                Button::new("force-quit-programs")
                    .danger()
                    .label("Force Quit")
                    .on_click(cx.listener(move |this, _, _, cx| this.stop_bottle(&n3, true, cx)))
                    .into_any_element(),
            );
        }
        v_flex()
            .gap_5()
            .child(
                h_flex()
                    .gap_4()
                    .child(icon_tile(Icon::empty().path(super::WINDOWS_LOGO), 56., cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).truncate().child(b.name.clone()))
                            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(subtitle)),
                    )
                    .child(status_pill(status, label.to_string(), cx)),
            )
            .child(
                h_flex().gap_2().flex_wrap().children(actions).child(div().flex_1()).child(
                    Button::new("delete-bottle")
                        .ghost()
                        .icon(IconName::Delete)
                        .label("Delete")
                        .disabled(b.running.is_some())
                        .on_click(cx.listener(move |this, _, window, cx| this.delete_bottle(&n4, window, cx))),
                ),
            )
    }

    fn programs_section(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let run_button = |id: String, name: &str, program: String, cx: &mut Context<Self>| {
            let name = name.to_string();
            Button::new(SharedString::from(id))
                .small()
                .icon(IconName::Play)
                .label("Run")
                .on_click(cx.listener(move |this, _, _, cx| this.run_in_bottle(&name, &program, cx)))
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        for (i, s) in b.shortcuts.iter().enumerate() {
            let program = s.path.to_string_lossy().into_owned();
            rows.push(setting_row(
                &s.name,
                Some("Installed · Start menu".into()),
                run_button(format!("run-shortcut-{i}"), &b.name, program, cx),
                cx,
            ));
        }
        for (i, p) in b.config.programs.iter().enumerate() {
            let missing = !p.path.exists();
            let hint = match (missing, p.summary.is_empty()) {
                (true, _) => format!("Missing: {}", p.path.display()),
                (false, true) => p.path.display().to_string(),
                (false, false) => format!("{} · {}", p.summary, p.path.display()),
            };
            let (name, path) = (b.name.clone(), p.path.clone());
            rows.push(setting_row(
                &p.name,
                Some(hint),
                h_flex()
                    .gap_2()
                    .child(
                        run_button(format!("run-program-{i}"), &b.name, p.path.to_string_lossy().into_owned(), cx)
                            .disabled(missing),
                    )
                    .child(
                        Button::new(SharedString::from(format!("forget-program-{i}")))
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .tooltip("Remove from this list")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let path = path.clone();
                                this.edit_bottle(&name, move |c| c.programs.retain(|p| p.path != path), cx)
                            })),
                    ),
                cx,
            ));
        }
        let name = b.name.clone();
        rows.push(setting_row(
            if rows.is_empty() { "No programs yet" } else { "Add another" },
            Some(if rows.is_empty() {
                "Run an installer with Run Program…, and what it installs appears here. Or add a program that needs no installing".into()
            } else {
                "Keep a program that needs no installing in this list".into()
            }),
            Button::new("add-program").small().icon(IconName::Plus).label("Add Program…").on_click(cx.listener(
                move |this, _, window, cx| {
                    let name = name.clone();
                    this.pick_file(window, cx, move |this, path, _, cx| this.add_program(&name, path, cx));
                },
            )),
            cx,
        ));
        section("Programs", rows, cx)
    }

    fn graphics_section(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &b.config;
        let d3dmetal = self.wine.as_ref().is_some_and(|w| w.has_d3dmetal());
        let vulkan = self.wine.as_ref().is_none_or(|w| w.has_vulkan());
        let pick = |id: &'static str, label: &'static str, value: Graphics, cx: &mut Context<Self>| {
            let name = b.name.clone();
            Button::new(id)
                .small()
                .label(label)
                .when(c.graphics == value, |b| b.primary())
                .when(c.graphics != value, |b| b.ghost())
                .on_click(cx.listener(move |this, _, _, cx| this.edit_bottle(&name, |c| c.graphics = value, cx)))
        };
        let graphics_hint = match (c.graphics, d3dmetal) {
            (Graphics::Auto, true) => "D3DMetal from Apple's Game Porting Toolkit: DirectX 11 and 12 straight to Metal",
            (Graphics::Auto, false) => "Wine's own DirectX translation. Works with the most programs",
            (Graphics::Dxvk, _) if !vulkan => "This Wine has no Vulkan (MoltenVK), so DXVK can't run here",
            (Graphics::Dxvk, _) => {
                "DirectX 9, 10 and 11 to Vulkan, run on Metal by MoltenVK. Often much faster in games"
            }
        };
        let mut rows = vec![setting_row(
            "Graphics",
            Some(graphics_hint.into()),
            h_flex().gap_1().child(pick("graphics-auto", "Automatic", Graphics::Auto, cx)).child(pick(
                "graphics-dxvk",
                "DXVK",
                Graphics::Dxvk,
                cx,
            )),
            cx,
        )];
        if c.graphics == Graphics::Dxvk {
            let name = b.name.clone();
            rows.push(setting_row(
                "DXVK files",
                Some(match &c.dxvk_dir {
                    Some(dir) => format!("{} · copied into the bottle when a program starts", dir.display()),
                    None => "Download a DXVK release for macOS (DXVK-macOS on GitHub), unpack it, and choose the folder with x64 and x32 inside".into(),
                }),
                Button::new("choose-dxvk").small().label(if c.dxvk_dir.is_some() { "Change…" } else { "Choose Folder…" }).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let name = name.clone();
                        this.pick_path(true, "Use", cx, move |this, dir, cx| {
                            let checked = wine::validate_dxvk_dir(&dir).map(|()| dir);
                            if let Some(dir) = this.report("Can't use that folder", checked, cx) {
                                this.edit_bottle(&name, |c| c.dxvk_dir = Some(dir), cx)
                            }
                        });
                    }),
                ),
                cx,
            ));
        }
        let toggle = |id: &'static str, checked: bool, f: fn(&mut BottleConfig, bool), cx: &mut Context<Self>| {
            let name = b.name.clone();
            Switch::new(id).checked(checked).on_click(cx.listener(move |this, on: &bool, _, cx| {
                let on = *on;
                this.edit_bottle(&name, |c| f(c, on), cx)
            }))
        };
        rows.push(setting_row(
            "MSync",
            Some(
                "Faster hand-offs between a program's threads, as in CrossOver. Wine builds without it ignore it"
                    .into(),
            ),
            toggle("msync", c.msync, |c, v| c.msync = v, cx),
            cx,
        ));
        rows.push(setting_row(
            "AVX",
            Some("Tell programs the CPU has AVX and AVX2, which Rosetta can run on macOS 15 and later. Some recent games need it".into()),
            toggle("avx", c.avx, |c, v| c.avx = v, cx),
            cx,
        ));
        rows.push(setting_row(
            "Metal HUD",
            Some("Show the frame rate and GPU time over the program's windows".into()),
            toggle("metal-hud", c.metal_hud, |c, v| c.metal_hud = v, cx),
            cx,
        ));
        rows.push(setting_row(
            "Processor",
            Some(if wine::rosetta_installed() {
                "Intel code is translated to Apple silicon by Rosetta 2 once, then cached, so it runs at close to native speed".into()
            } else {
                "Rosetta 2 isn't installed yet. macOS offers to install it the first time Wine runs".into()
            }),
            div(),
            cx,
        ));
        if b.running.is_some() {
            rows.push(setting_row("", Some("Changes apply to programs started from now on".into()), div(), cx));
        }
        section("Graphics & Performance", rows, cx)
    }

    fn tools_section(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tools = h_flex().gap_1().flex_wrap().justify_end().children(wine::TOOLS.iter().map(|&(tool, label)| {
            let name = b.name.clone();
            Button::new(SharedString::from(format!("tool-{tool}")))
                .small()
                .ghost()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| this.run_in_bottle(&name, tool, cx)))
        }));
        let drive_c = b.path.join("prefix/drive_c");
        let initialized = b.initialized;
        section(
            "Tools",
            vec![
                setting_row(
                    "Windows tools",
                    Some("Wine's versions of the Windows tools, for this bottle".into()),
                    tools,
                    cx,
                ),
                setting_row(
                    "C: drive",
                    Some(if initialized {
                        "Where Windows programs install. Your Mac's Desktop, Documents and Downloads are linked into it"
                            .into()
                    } else {
                        "Created the first time something runs in this bottle".into()
                    }),
                    Button::new("open-c-drive")
                        .small()
                        .icon(IconName::FolderOpen)
                        .label("Open")
                        .disabled(!initialized)
                        .on_click(cx.listener(move |_, _, _, _| FerroApp::open_path(&drive_c, false))),
                    cx,
                ),
            ],
            cx,
        )
    }

    fn bottle_files_section(&self, b: &BottleRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (path, log) = (b.path.clone(), b.path.join("run.log"));
        let has_log = log.exists();
        section(
            "Files",
            vec![
                setting_row(
                    "Location",
                    Some(b.path.display().to_string()),
                    Button::new("reveal-bottle")
                        .small()
                        .icon(IconName::FolderOpen)
                        .label("Show in Finder")
                        .on_click(cx.listener(move |_, _, _, _| FerroApp::open_path(&path, true))),
                    cx,
                ),
                setting_row(
                    "Log",
                    Some("What Wine printed while programs ran. Set FERRO_WINE_DEBUG for more detail".into()),
                    Button::new("open-log").small().label("Open Log").disabled(!has_log).on_click(cx.listener(
                        move |_, _, _, _| {
                            let _ = std::process::Command::new("open").arg("-t").arg(&log).spawn();
                        },
                    )),
                    cx,
                ),
            ],
            cx,
        )
    }
}
