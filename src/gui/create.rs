//! The "New Virtual Machine" page.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{section, setting_row, stepper};
use super::{FerroApp, Page};
use crate::bundle;
use crate::config::GuestOs;
use crate::machine;
use crate::manager::{self, NewLinuxVm, NewMacVm};
use crate::util::format_size;

pub struct NewForm {
    pub os: GuestOs,
    pub name: Entity<InputState>,
    pub cpus: usize,
    pub memory_gib: u64,
    /// Disk size in GB, as typed.
    pub disk: Entity<InputState>,
    /// Linux: installer ISO. macOS: .ipsw, or None to download the latest.
    pub image: Option<PathBuf>,
}

impl NewForm {
    pub fn new(name: Entity<InputState>, disk: Entity<InputState>) -> Self {
        let mut form = NewForm { os: GuestOs::Linux, name, cpus: 2, memory_gib: 4, disk, image: None };
        form.apply_defaults();
        form
    }

    fn apply_defaults(&mut self) {
        self.cpus = manager::default_cpus();
        self.memory_gib = manager::default_memory_mib(self.os) / 1024;
        self.image = None;
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut App) {
        self.apply_defaults();
        let suggestion = manager::unique_name(if self.os == GuestOs::Macos { "macos" } else { "linux" });
        self.name.update(cx, |s, cx| s.set_value(suggestion, window, cx));
        let disk = default_disk_gib(self.os).to_string();
        self.disk.update(cx, |s, cx| s.set_value(disk, window, cx));
    }
}

pub fn default_disk_gib(os: GuestOs) -> u64 {
    if os == GuestOs::Macos { 96 } else { 64 }
}

/// Shortcuts beside the disk size field.
const DISK_SIZES: [u64; 4] = [32, 64, 128, 256];

impl FerroApp {
    pub fn render_create(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.form;
        let host_cpus = machine::host_cpu_count() as u64;
        let host_gib = (machine::host_memory_bytes() >> 30).max(1);
        let max_gib = manager::max_memory_gib();
        let macos = f.os == GuestOs::Macos;

        let os_choice = h_flex()
            .gap_3()
            .child(self.os_card(
                GuestOs::Linux,
                "Linux",
                "Boot an ARM64 installer ISO: Ubuntu, Fedora, Debian, Alpine…",
                cx,
            ))
            .child(self.os_card(
                GuestOs::Macos,
                "macOS",
                "Install from Apple's restore image (downloaded for you)",
                cx,
            ));

        let cpus = stepper("new-cpus", f.cpus as u64, 1, host_cpus, 1, f.cpus.to_string(), false, cx, |this, v, cx| {
            this.form.cpus = v as usize;
            cx.notify();
        });
        let memory = stepper(
            "new-mem",
            f.memory_gib,
            1,
            max_gib,
            1,
            format!("{} GB", f.memory_gib),
            false,
            cx,
            |this, v, cx| {
                this.form.memory_gib = v;
                cx.notify();
            },
        );
        let typed_gib = f.disk.read(cx).value().trim().parse::<u64>().ok();
        let disk = h_flex()
            .gap_1()
            .children(DISK_SIZES.iter().map(|&gib| {
                Button::new(SharedString::from(format!("disk-{gib}")))
                    .small()
                    .label(format!("{gib}"))
                    .when(typed_gib == Some(gib), |b| b.primary())
                    .when(typed_gib != Some(gib), |b| b.ghost())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.form.disk.update(cx, |s, cx| s.set_value(gib.to_string(), window, cx));
                        cx.notify();
                    }))
            }))
            .child(div().w(px(110.)).child(Input::new(&f.disk).suffix("GB")));

        let image_name = f.image.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
        let (image_label, image_hint) = match (macos, &image_name) {
            (false, Some(n)) => ("Installer ISO", n.clone()),
            (false, None) => ("Installer ISO", "Optional — you can attach one later".to_string()),
            (true, Some(n)) => ("Restore image", n.clone()),
            (true, None) => {
                ("Restore image", "The latest macOS for this Mac will be downloaded (about 15 GB)".to_string())
            }
        };
        let image_controls = h_flex()
            .gap_2()
            .child(
                Button::new("choose-image")
                    .small()
                    .label(if macos { "Use IPSW File…" } else { "Choose ISO…" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_path(false, "Choose", cx, |this, path, cx| {
                            this.form.image = Some(path);
                            cx.notify();
                        })
                    })),
            )
            .when(f.image.is_some(), |d| {
                d.child(
                    Button::new("clear-image")
                        .small()
                        .ghost()
                        .label(if macos { "Download Instead" } else { "Clear" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form.image = None;
                            cx.notify();
                        })),
                )
            });

        v_flex()
            .id("create")
            .size_full()
            .overflow_y_scroll()
            .px_8()
            .pt_6()
            .pb_10()
            .gap_6()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).child("New Virtual Machine"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("VMs run on Apple's built-in hypervisor at near-native speed. Guests must be ARM64."),
                    ),
            )
            .child(os_choice)
            .child(section("Name", vec![setting_row("Name", None, div().w(px(280.)).child(Input::new(&f.name)), cx)], cx))
            .child(section(
                "Resources",
                vec![
                    setting_row("Processors", Some(format!("This Mac has {host_cpus}")), cpus, cx),
                    setting_row("Memory", Some(format!("This Mac has {host_gib} GB; up to {max_gib} GB leaves enough for macOS")), memory, cx),
                    setting_row(
                        "Disk",
                        Some(format!(
                            "Any size from {} to {} GB; space is only used as the guest writes data. {} free on this Mac",
                            manager::MIN_DISK_GIB,
                            manager::MAX_DISK_GIB,
                            format_size(bundle::free_space())
                        )),
                        disk,
                        cx,
                    ),
                ],
                cx,
            ))
            .child(section("Installer", vec![setting_row(image_label, Some(image_hint), image_controls, cx)], cx))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("cancel-new").ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                        let page = this.vms.first().map(|v| Page::Vm(v.name.clone())).unwrap_or(Page::Empty);
                        this.select(page, cx);
                    })))
                    .child(
                        Button::new("create-vm")
                            .primary()
                            .label(if macos { "Download & Install" } else { "Create" })
                            .on_click(cx.listener(|this, _, _, cx| this.submit_new(cx))),
                    ),
            )
    }

    fn os_card(&self, os: GuestOs, title: &str, blurb: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = self.form.os == os;
        let theme = cx.theme();
        v_flex()
            .id(SharedString::from(format!("os-{title}")))
            // min_w_0 lets the two cards share the row instead of overflowing it.
            .flex_1()
            .min_w_0()
            .p_4()
            .gap_2()
            .rounded_lg()
            .cursor_pointer()
            .border_1()
            .when(selected, |d| d.border_color(theme.primary).bg(theme.primary.opacity(0.06)))
            .when(!selected, |d| d.border_color(theme.border).hover(|s| s.bg(theme.secondary)))
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(FerroApp::os_icon(os)).size(px(18.)))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(title.to_string()))
                    .when(selected, |d| {
                        d.child(div().flex_1())
                            .child(Icon::new(IconName::CircleCheck).small().text_color(theme.primary))
                    }),
            )
            .child(div().text_sm().text_color(theme.muted_foreground).child(blurb.to_string()))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.form.os != os {
                    this.form.os = os;
                    this.form.reset(window, cx);
                    cx.notify();
                }
            }))
    }

    fn submit_new(&mut self, cx: &mut Context<Self>) {
        let name = self.form.name.read(cx).value().trim().to_string();
        if let Err(e) = bundle::validate_name(&name) {
            return self.error(format!("{e:#}"), cx);
        }
        if bundle::Bundle::exists(&name) || self.jobs.iter().any(|j| j.name == name) {
            return self.error(format!("A virtual machine named {name} already exists."), cx);
        }
        let disk_gib = match manager::parse_disk_gib(&self.form.disk.read(cx).value()) {
            Ok(gib) => gib,
            Err(e) => return self.error(format!("{e:#}"), cx),
        };
        let f = &self.form;
        let (cpus, memory_mib, disk_bytes, image) = (f.cpus, f.memory_gib * 1024, disk_gib << 30, f.image.clone());
        match f.os {
            GuestOs::Linux => {
                let result =
                    manager::create_linux(NewLinuxVm { name: name.clone(), cpus, memory_mib, disk_bytes, iso: image });
                if self.report("Couldn't create the VM", result, cx).is_some() {
                    self.page = Page::Vm(name.clone());
                    self.info(format!("Created {name}. Press Start to boot the installer."), cx);
                }
            }
            GuestOs::Macos => {
                self.start_macos_install(NewMacVm { name, cpus, memory_mib, disk_bytes, ipsw: image }, cx)
            }
        }
    }
}
