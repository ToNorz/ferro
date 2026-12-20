//! The "New Virtual Machine" page.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{icon_tile, page, section, setting_row, stepper};
use super::{FerroApp, Page};
use crate::bundle;
use crate::config::{Arch, Engine, GuestOs};
use crate::machine;
use crate::manager::{self, NewMacVm, NewVm};
use crate::util::format_size;

pub struct NewForm {
    pub os: GuestOs,
    /// Linux and Windows: the guest's CPU architecture. x86_64 is always emulated.
    pub arch: Arch,
    /// Linux and Windows on ARM64: Apple's Virtualization framework or QEMU.
    pub engine: Engine,
    pub name: Entity<InputState>,
    pub cpus: usize,
    pub memory_gib: u64,
    /// Disk size in GB, as typed.
    pub disk: Entity<InputState>,
    /// Linux and Windows: installer ISO. macOS: .ipsw, or None to download the latest.
    pub image: Option<PathBuf>,
    /// Windows: an optional driver ISO such as virtio-win.
    pub drivers: Option<PathBuf>,
}

impl NewForm {
    pub fn new(name: Entity<InputState>, disk: Entity<InputState>) -> Self {
        let mut form = NewForm {
            os: GuestOs::Linux,
            arch: Arch::Arm64,
            engine: Engine::Apple,
            name,
            cpus: 2,
            memory_gib: 4,
            disk,
            image: None,
            drivers: None,
        };
        form.apply_defaults();
        form
    }

    fn apply_defaults(&mut self) {
        self.cpus = manager::default_cpus();
        self.memory_gib = manager::default_memory_mib(self.os) / 1024;
        self.image = None;
        self.drivers = None;
        self.arch = Arch::Arm64;
        self.engine = Engine::Apple;
    }

    /// The engine the new VM will run on.
    fn effective_engine(&self) -> Engine {
        crate::config::VmConfig { os: self.os, arch: self.arch, engine_choice: self.engine, ..Default::default() }
            .engine()
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut App) {
        self.apply_defaults();
        let suggestion = manager::unique_name(match self.os {
            GuestOs::Linux => "linux",
            GuestOs::Macos => "macos",
            GuestOs::Windows => "windows",
        });
        self.name.update(cx, |s, cx| s.set_value(suggestion, window, cx));
        let disk = default_disk_gib(self.os).to_string();
        self.disk.update(cx, |s, cx| s.set_value(disk, window, cx));
    }
}

pub fn default_disk_gib(os: GuestOs) -> u64 {
    match os {
        GuestOs::Linux => 64,
        GuestOs::Macos => 96,
        // Windows 11 setup wants at least 64 GB, and updates need room on top.
        GuestOs::Windows => 128,
    }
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
                "Also use this for your own OS build. Choose its bootable disk image (.iso) below.",
                cx,
            ))
            .child(self.os_card(
                GuestOs::Windows,
                "Windows",
                "Run Windows apps and games in a full Windows desktop",
                cx,
            ))
            .child(self.os_card(
                GuestOs::Macos,
                "macOS",
                "Install a separate copy of macOS. Ferro can download the installer for you",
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
        let windows = f.os == GuestOs::Windows;
        let (image_label, image_hint) = match (macos, &image_name) {
            (false, Some(n)) if windows => ("Windows installer", format!("{n} · ready to install")),
            (false, Some(n)) => ("Installer file", n.clone()),
            (false, None) if windows => (
                "Windows installer",
                match f.arch {
                    Arch::Arm64 => "Choose a Windows 11 installer file (.iso) for Apple silicon".to_string(),
                    Arch::X86_64 => "Choose a Windows 10 or 11 installer file (.iso) for Intel or AMD".to_string(),
                },
            ),
            (false, None) => (
                "Installer file",
                "Choose a bootable disk image (.iso) for Linux or your own OS build. It must match the system type above."
                    .to_string(),
            ),
            (true, Some(n)) => ("macOS installer", n.clone()),
            (true, None) => {
                ("macOS installer", "Ferro can download the latest version for this Mac (about 15 GB)".to_string())
            }
        };
        let image_controls = h_flex()
            .gap_2()
            .child(
                Button::new("choose-image")
                    .small()
                    .label(if macos { "Choose installer…" } else { "Choose file…" })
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

        let mut installer_rows = vec![setting_row(image_label, Some(image_hint), image_controls, cx)];
        if windows {
            installer_rows.push(self.drivers_row(cx).into_any_element());
        }

        let children = vec![
            v_flex()
                .gap_1()
                .child(div().text_3xl().font_weight(FontWeight::SEMIBOLD).child("Create a virtual machine"))
                .child(div().max_w(px(620.)).text_sm().text_color(cx.theme().muted_foreground).child(
                    "Choose the system you want to use. Apple silicon is faster on this Mac; Intel and AMD installers are supported at a slower speed.",
                ))
                .into_any_element(),
            os_choice.into_any_element(),
            self.platform_section(cx).into_any_element(),
            section("Name", vec![setting_row("Name", None, div().w(px(280.)).child(Input::new(&f.name)), cx)], cx)
                .into_any_element(),
            section(
                "Performance",
                vec![
                    setting_row("CPU cores", Some(format!("This Mac has {host_cpus}")), cpus, cx),
                    setting_row("Memory", Some(format!("Up to {max_gib} GB of this Mac's {host_gib} GB")), memory, cx),
                        setting_row(
                            "Storage",
                        Some(format!(
                            "Grows as you use it. {} free on this Mac",
                            format_size(bundle::free_space())
                        )),
                        disk,
                        cx,
                    ),
                ],
                cx,
            )
            .into_any_element(),
            section("Installer", installer_rows, cx).into_any_element(),
            h_flex()
                .gap_2()
                .justify_end()
                .child(Button::new("cancel-new").ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                    let page = this.default_page();
                    this.select(page, cx);
                })))
                .child(
                    Button::new("create-vm")
                        .primary()
                        .label(if macos { "Download & Install" } else { "Create" })
                        .on_click(cx.listener(|this, _, _, cx| this.submit_new(cx))),
                )
                .into_any_element(),
        ];
        page("create", children)
    }

    fn os_card(&self, os: GuestOs, title: &str, blurb: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = self.form.os == os;
        let theme = cx.theme().clone();
        v_flex()
            .id(SharedString::from(format!("os-{title}")))
            // min_w_0 lets the two cards share the row instead of overflowing it.
            .flex_1()
            .min_w_0()
            .p_4()
            .gap_3()
            .rounded_xl()
            .cursor_pointer()
            .border_1()
            .when(selected, |d| d.border_color(theme.primary).bg(theme.primary.opacity(0.06)))
            .when(!selected, |d| d.border_color(theme.border).hover(|s| s.bg(theme.secondary)))
            .child(
                h_flex()
                    .gap_3()
                    .child(icon_tile(FerroApp::os_icon(os), 40., cx))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(title.to_string()))
                    .child(div().flex_1())
                    .when(selected, |d| d.child(Icon::new(IconName::CircleCheck).text_color(theme.primary))),
            )
            .child(div().text_sm().line_height(px(20.)).text_color(theme.muted_foreground).child(blurb.to_string()))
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
        let f_os = f.os;
        match f.os {
            GuestOs::Linux | GuestOs::Windows => {
                if f.effective_engine() == Engine::Qemu
                    && let Err(why) = manager::qemu_status(f.arch)
                {
                    return self.error(format!("The more compatible mode isn't ready yet: {why}"), cx);
                }
                let has_iso = image.is_some();
                let vm = NewVm {
                    name: name.clone(),
                    os: f.os,
                    arch: f.arch,
                    engine: f.engine,
                    cpus,
                    memory_mib,
                    disk_bytes,
                    iso: image,
                    driver_iso: f.drivers.clone(),
                };
                let result = manager::create_vm(vm);
                if self.report("Couldn't create the VM", result, cx).is_some() {
                    self.page = Page::Vm(name.clone());
                    self.info(
                        if has_iso && f_os == GuestOs::Windows {
                            format!(
                                "Created {name}. Press Start, then press a key in the VM's window when it asks to boot from the installer."
                            )
                        } else if has_iso {
                            format!("Created {name}. Press Start to boot the installer.")
                        } else {
                            format!("Created {name}. Choose an installer file under Startup, then press Start.")
                        },
                        cx,
                    );
                }
            }
            GuestOs::Macos => {
                self.start_macos_install(NewMacVm { name, cpus, memory_mib, disk_bytes, ipsw: image }, cx)
            }
        }
    }

    /// Architecture and engine, for Linux and Windows.
    fn platform_section(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.form;
        if f.os == GuestOs::Macos {
            return div().into_any_element();
        }
        let arch = h_flex()
            .gap_1()
            .child(choice("arch-arm64", "Apple silicon", f.arch == Arch::Arm64, cx, |this| {
                this.form.arch = Arch::Arm64
            }))
            .child(choice("arch-x86", "Intel / AMD", f.arch == Arch::X86_64, cx, |this| this.form.arch = Arch::X86_64));
        let arch_hint = match f.arch {
            Arch::Arm64 => "Recommended for speed. Choose an installer made for Apple silicon.",
            Arch::X86_64 => "For Intel and AMD installers. Runs slower on this Mac.",
        };
        let mut rows = vec![setting_row("System type", Some(arch_hint.to_string()), arch, cx)];

        let engine = f.effective_engine();
        if f.arch == Arch::Arm64 {
            let control = h_flex()
                .gap_1()
                .child(choice("engine-apple", "Recommended", f.engine == Engine::Apple, cx, |this| {
                    this.form.engine = Engine::Apple
                }))
                .child(choice("engine-qemu", "More compatible", f.engine == Engine::Qemu, cx, |this| {
                    this.form.engine = Engine::Qemu
                }))
                .when(f.os == GuestOs::Linux, |d| {
                    d.child(choice("engine-ferro", "Experimental", f.engine == Engine::Ferro, cx, |this| {
                        this.form.engine = Engine::Ferro
                    }))
                });
            let hint = match (f.os, engine) {
                (GuestOs::Windows, Engine::Apple) => {
                    "Fastest option. If Windows setup has trouble, switch to More compatible."
                }
                (_, Engine::Apple) => "Fastest option, built into macOS.",
                (_, Engine::Qemu) => {
                    "Supports more devices and installers. Usually just as fast for Apple silicon systems."
                }
                (_, Engine::Ferro) => {
                    "Early access. Includes display, internet, sound, clipboard, and shared folders for Linux."
                }
            };
            rows.push(setting_row("Virtual machine mode", Some(hint.to_string()), control, cx));
        }
        if engine == Engine::Qemu {
            let (label, hint) = match manager::qemu_status(f.arch) {
                Ok(install) if install.bundled => ("Compatibility support", "Included with Ferro".to_string()),
                Ok(_) => ("Compatibility support", "Available on this Mac".to_string()),
                Err(_) => ("Compatibility support", "Not available on this Mac".to_string()),
            };
            rows.push(setting_row(label, Some(hint), div(), cx));
        }
        section("System compatibility", rows, cx).into_any_element()
    }

    /// Windows: an optional second ISO with drivers, such as virtio-win.
    fn drivers_row(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let f = &self.form;
        let hint = match &f.drivers {
            Some(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            None => "Optional. Add this if Windows is missing network or shared folder support".to_string(),
        };
        let controls = h_flex()
            .gap_2()
            .child(Button::new("choose-drivers").small().label("Choose file…").on_click(cx.listener(
                |this, _, _, cx| {
                    this.pick_path(false, "Choose", cx, |this, path, cx| {
                        this.form.drivers = Some(path);
                        cx.notify();
                    })
                },
            )))
            .when(f.drivers.is_some(), |d| {
                d.child(Button::new("clear-drivers").small().ghost().label("Clear").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.form.drivers = None;
                        cx.notify();
                    },
                )))
            });
        setting_row("Windows drivers", Some(hint), controls, cx)
    }
}

/// One option in a row of mutually exclusive buttons.
fn choice(
    id: &'static str,
    label: &'static str,
    selected: bool,
    cx: &mut Context<FerroApp>,
    pick: fn(&mut FerroApp),
) -> Button {
    Button::new(id).small().label(label).when(selected, |b| b.primary()).when(!selected, |b| b.ghost()).on_click(
        cx.listener(move |this, _, _, cx| {
            pick(this);
            cx.notify();
        }),
    )
}
