//! The page for one VM: controls, status, and settings.

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{icon_tile, page, section, setting_row, status_pill, stepper};
use super::{FerroApp, VmRow};
use crate::config::{Arch, Engine, GuestOs, NetworkMode, VmConfig};
use crate::machine::{self, LINUX_SHARE_TAG, ROSETTA_TAG};
use crate::manager::{self, DISPLAY_PRESETS, Status};
use crate::runner::ControlSignal;
use crate::util::{format_size, format_time};

impl FerroApp {
    pub fn render_detail(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut children = vec![self.render_header(vm, cx).into_any_element()];
        if vm.status.is_running() {
            children.push(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(cx.theme().secondary)
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(Icon::new(IconName::Info).flex_shrink_0())
                    .child("Running in its own window. Changes here apply the next time it starts.")
                    .into_any_element(),
            );
        }
        children.push(self.hardware_section(vm, cx).into_any_element());
        if vm.config.os != GuestOs::Macos {
            children.push(self.boot_section(vm, cx).into_any_element());
        }
        children.push(self.network_section(vm, cx).into_any_element());
        children.push(self.snapshots_section(vm, cx).into_any_element());
        children.push(self.shares_section(vm, cx).into_any_element());
        children.push(self.integration_section(vm, cx).into_any_element());
        children.push(self.location_section(vm, cx).into_any_element());
        // Per-VM id so each VM page keeps its own scroll position.
        page(format!("detail-{}", vm.name), children)
    }

    fn render_header(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let platform = match (c.os, c.engine(), c.is_emulated()) {
            (GuestOs::Macos, _, _) => String::new(),
            (_, _, true) => format!(" · {} emulated", c.arch),
            (_, Engine::Qemu, false) => format!(" · {} on QEMU", c.arch),
            (_, Engine::Ferro, false) => " · Ferro VMM".to_string(),
            (_, Engine::Apple, false) => String::new(),
        };
        let subtitle = format!(
            "{}{platform} · {} CPUs · {} memory · {} disk",
            c.os,
            c.cpus,
            format_size(c.memory_mib << 20),
            format_size(vm.disk_size)
        );
        let status = match (vm.status, &vm.ip) {
            (Status::Running(_), Some(ip)) => format!("Running · {ip}"),
            (s, _) => s.label().to_string(),
        };
        v_flex()
            .gap_5()
            .child(
                h_flex()
                    .gap_4()
                    .child(icon_tile(FerroApp::os_icon(c.os), 56., cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).truncate().child(vm.name.clone()))
                            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(subtitle)),
                    )
                    .child(status_pill(vm.status, status, cx)),
            )
            .child(self.render_actions(vm, cx))
    }

    fn render_actions(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = vm.name.clone();
        let mut primary: Vec<AnyElement> = Vec::new();
        let n = name.clone();
        match vm.status {
            Status::Running(_) => {
                let (a, b, c) = (n.clone(), n.clone(), n.clone());
                primary.push(
                    Button::new("shutdown")
                        .icon(IconName::Square)
                        .label("Shut Down")
                        .on_click(cx.listener(move |this, _, _, cx| this.control(&a, ControlSignal::Shutdown, cx)))
                        .into_any_element(),
                );
                let can_suspend = match vm.config.engine() {
                    Engine::Apple => true,
                    Engine::Qemu => crate::qemu::can_suspend(&vm.config),
                    Engine::Ferro => true,
                };
                primary.push(
                    Button::new("suspend")
                        .disabled(!can_suspend)
                        .icon(IconName::Pause)
                        .label("Suspend")
                        .tooltip("Save the VM's memory to disk and stop it. Resume picks up where it left off.")
                        .on_click(cx.listener(move |this, _, _, cx| this.control(&b, ControlSignal::Suspend, cx)))
                        .into_any_element(),
                );
                primary.push(
                    Button::new("force-stop")
                        .danger()
                        .label("Force Stop")
                        .on_click(cx.listener(move |this, _, _, cx| this.control(&c, ControlSignal::ForceStop, cx)))
                        .into_any_element(),
                );
            }
            Status::Suspended => {
                let (a, b) = (n.clone(), n.clone());
                primary.push(
                    Button::new("resume")
                        .primary()
                        .icon(IconName::Play)
                        .label("Resume")
                        .on_click(cx.listener(move |this, _, _, cx| this.start(&a, false, false, cx)))
                        .into_any_element(),
                );
                primary.push(
                    Button::new("discard")
                        .label("Discard Saved State")
                        .tooltip("Throw away the suspended session. The VM boots fresh next time.")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let result = manager::discard_saved_state(&b);
                            this.report("Couldn't discard saved state", result, cx);
                        }))
                        .into_any_element(),
                );
            }
            Status::Stopped => {
                let a = n.clone();
                primary.push(
                    Button::new("start")
                        .primary()
                        .icon(IconName::Play)
                        .label("Start")
                        .on_click(cx.listener(move |this, _, _, cx| this.start(&a, false, false, cx)))
                        .into_any_element(),
                );
                if vm.config.os == GuestOs::Macos {
                    let b = n.clone();
                    primary.push(
                        Button::new("recovery")
                            .label("Start in Recovery")
                            .on_click(cx.listener(move |this, _, _, cx| this.start(&b, true, false, cx)))
                            .into_any_element(),
                    );
                }
            }
            Status::Incomplete => {}
        }

        let stopped = !vm.status.is_running();
        let (a, c) = (name.clone(), name.clone());
        h_flex()
            .gap_2()
            .flex_wrap()
            .children(primary)
            .child(div().flex_1())
            .child(
                Button::new("clone")
                    .ghost()
                    .icon(IconName::Copy)
                    .label("Clone")
                    .disabled(!stopped || vm.status == Status::Incomplete)
                    .tooltip("Copy this VM. The copy shares disk space with it until either one changes.")
                    .on_click(cx.listener(move |this, _, _, cx| this.clone_vm(&a, cx))),
            )
            .child(
                Button::new("delete")
                    .ghost()
                    .icon(IconName::Delete)
                    .label("Delete")
                    .disabled(!stopped)
                    .on_click(cx.listener(move |this, _, window, cx| this.delete_vm(&c, window, cx))),
            )
    }

    fn hardware_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = vm.name.clone();
        let c = &vm.config;
        let host_cpus = machine::host_cpu_count() as u64;
        let host_gib = (machine::host_memory_bytes() >> 30).max(1);
        let max_gib = manager::max_memory_gib();
        let running = vm.status.is_running();

        let (n1, n2, n3) = (name.clone(), name.clone(), name.clone());
        let cpus =
            stepper("cpus", c.cpus as u64, 1, host_cpus, 1, format!("{}", c.cpus), false, cx, move |this, v, cx| {
                this.edit(&n1, |c| c.cpus = v as usize, cx)
            });
        let mem_gib = (c.memory_mib / 1024).max(1);
        let memory =
            stepper("memory", mem_gib, 1, max_gib, 1, format!("{mem_gib} GB"), false, cx, move |this, v, cx| {
                this.edit(&n2, |c| c.memory_mib = v * 1024, cx)
            });
        let disk = h_flex()
            .gap_2()
            .child(div().w(px(130.)).child(Input::new(&self.resize_input).suffix("GB").disabled(running)))
            .child(
                Button::new("grow-disk")
                    .small()
                    .label("Grow Disk")
                    .disabled(running)
                    .tooltip("Make the disk bigger, then grow the partition inside the guest")
                    .on_click(cx.listener(move |this, _, window, cx| this.resize_disk(&n3, window, cx))),
            );
        let display = h_flex().gap_1().children(DISPLAY_PRESETS.iter().map(|&(w, h)| {
            let selected = c.display.width == w && c.display.height == h;
            let n = name.clone();
            Button::new(SharedString::from(format!("display-{w}x{h}")))
                .small()
                .label(format!("{w}×{h}"))
                .when(selected, |b| b.primary())
                .when(!selected, |b| b.ghost())
                .on_click(cx.listener(move |this, _, _, cx| {
                    let result = manager::set_display(&n, w, h);
                    this.report("Couldn't save settings", result, cx);
                }))
        }));

        section(
            "Hardware",
            vec![
                setting_row("Processors", Some(format!("This Mac has {host_cpus}")), cpus, cx),
                setting_row("Memory", Some(format!("Up to {max_gib} GB of this Mac's {host_gib} GB")), memory, cx),
                setting_row(
                    "Disk",
                    Some(format!(
                        "{} of {} used · {} free on this Mac{}",
                        format_size(vm.disk_usage),
                        format_size(vm.disk_size),
                        format_size(crate::bundle::free_space()),
                        if running { " · shut down to grow it" } else { "" }
                    )),
                    disk,
                    cx,
                ),
                setting_row("Display", Some("Size at startup. Resizing the window resizes it too".into()), display, cx),
            ],
            cx,
        )
    }

    fn boot_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let (n1, n2) = (vm.name.clone(), vm.name.clone());
        let iso_label =
            c.iso.as_ref().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let iso_controls = h_flex()
            .gap_2()
            .child(
                Button::new("choose-iso").small().label(if c.iso.is_some() { "Change…" } else { "Choose…" }).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let name = n1.clone();
                        this.pick_path(false, "Attach", cx, move |this, path, cx| {
                            this.edit(&name, |c| c.iso = Some(path), cx)
                        });
                    }),
                ),
            )
            .when(c.iso.is_some(), |d| {
                d.child(
                    Button::new("eject-iso")
                        .small()
                        .ghost()
                        .label("Eject")
                        .on_click(cx.listener(move |this, _, _, cx| this.edit(&n2, |c| c.iso = None, cx))),
                )
            });
        let mut rows = vec![setting_row(
            "Installer ISO",
            Some(if c.iso.is_some() && c.os == GuestOs::Windows {
                format!(
                    "{iso_label} · attached with Ferro's setup disk for Windows 11. Eject both by ejecting this once Windows is installed"
                )
            } else if c.iso.is_some() {
                format!("{iso_label} · attached as a USB drive. Eject it once the install is done")
            } else {
                "None attached".to_string()
            }),
            iso_controls,
            cx,
        )];
        if c.os == GuestOs::Windows || c.driver_iso.is_some() {
            rows.push(self.driver_iso_row(vm, cx).into_any_element());
        }
        if c.os == GuestOs::Linux {
            rows.extend(self.kernel_rows(vm, cx));
        }
        rows.push(self.engine_row(vm, cx).into_any_element());
        section("Boot", rows, cx)
    }

    /// Linux: boot a kernel (and initrd) directly instead of through EFI. The Ferro engine
    /// needs this, having no firmware yet.
    fn kernel_rows(&self, vm: &VmRow, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let c = &vm.config;
        let file_name =
            |p: &std::path::Path| p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let picker = |id: &'static str,
                      set: bool,
                      prompt: &'static str,
                      f: fn(&mut VmConfig, PathBuf),
                      cx: &mut Context<Self>| {
            let name = vm.name.clone();
            Button::new(id).small().label(if set { "Change…" } else { "Choose…" }).on_click(cx.listener(
                move |this, _, _, cx| {
                    let name = name.clone();
                    this.pick_path(false, prompt, cx, move |this, path, cx| this.edit(&name, |c| f(c, path), cx));
                },
            ))
        };
        let remover = |id: &'static str, f: fn(&mut VmConfig), cx: &mut Context<Self>| {
            let name = vm.name.clone();
            Button::new(id)
                .small()
                .ghost()
                .label("Remove")
                .on_click(cx.listener(move |this, _, _, cx| this.edit(&name, f, cx)))
        };

        let Some(k) = &c.kernel_boot else {
            let hint = if c.engine_choice == Engine::Ferro {
                "None. The Ferro engine boots a kernel directly: choose an ARM64 Linux kernel (vmlinuz or Image)"
            } else {
                "None: boots from the disk or installer with EFI. Optional: an ARM64 Linux kernel to boot directly"
            };
            let set = |c: &mut VmConfig, kernel: PathBuf| {
                c.kernel_boot = Some(crate::config::LinuxKernelBoot { kernel, initrd: None, cmdline: String::new() })
            };
            return vec![
                setting_row("Kernel", Some(hint.into()), picker("choose-kernel", false, "Boot", set, cx), cx)
                    .into_any_element(),
            ];
        };
        let cmdline = if c.engine() == Engine::Ferro {
            crate::vmm_engine::cmdline(&k.cmdline)
        } else if k.cmdline.is_empty() {
            "default command line".to_string()
        } else {
            k.cmdline.clone()
        };
        let kernel_controls = h_flex()
            .gap_2()
            .child(picker(
                "choose-kernel",
                true,
                "Boot",
                |c, kernel| {
                    if let Some(k) = c.kernel_boot.as_mut() {
                        k.kernel = kernel
                    }
                },
                cx,
            ))
            .child(remover("remove-kernel", |c| c.kernel_boot = None, cx));
        let initrd_controls = h_flex()
            .gap_2()
            .child(picker(
                "choose-initrd",
                k.initrd.is_some(),
                "Use",
                |c, initrd| {
                    if let Some(k) = c.kernel_boot.as_mut() {
                        k.initrd = Some(initrd)
                    }
                },
                cx,
            ))
            .when(k.initrd.is_some(), |d| {
                d.child(remover(
                    "remove-initrd",
                    |c| {
                        if let Some(k) = c.kernel_boot.as_mut() {
                            k.initrd = None
                        }
                    },
                    cx,
                ))
            });
        vec![
            setting_row("Kernel", Some(format!("{} · {cmdline}", file_name(&k.kernel))), kernel_controls, cx)
                .into_any_element(),
            setting_row(
                "Initial ramdisk",
                Some(k.initrd.as_deref().map_or("None".to_string(), file_name)),
                initrd_controls,
                cx,
            )
            .into_any_element(),
        ]
    }

    fn network_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let name = vm.name.clone();
        let nat = c.network == NetworkMode::Nat;
        let mut rows = vec![setting_row(
            "Networking",
            Some("Shared (NAT): reaches the internet and this Mac through macOS".into()),
            Switch::new("network").checked(nat).on_click(cx.listener(move |this, on: &bool, _, cx| {
                let mode = if *on { NetworkMode::Nat } else { NetworkMode::None };
                this.edit(&name, |c| c.network = mode, cx)
            })),
            cx,
        )];
        if nat && c.engine() == Engine::Qemu {
            rows.push(setting_row(
                "Address",
                Some(format!(
                    "QEMU's private NAT: the guest gets 10.0.2.15 and reaches this Mac at 10.0.2.2 · MAC {}",
                    c.mac_address.as_deref().unwrap_or("random")
                )),
                div(),
                cx,
            ));
        } else if nat {
            rows.push(setting_row(
                "Address",
                Some(match (&vm.ip, vm.status.is_running()) {
                    (Some(ip), _) => format!("IP {ip} · MAC {}", c.mac_address.as_deref().unwrap_or("random")),
                    (None, true) => "Waiting for the guest to get an address…".into(),
                    (None, false) => format!("MAC {}", c.mac_address.as_deref().unwrap_or("random")),
                }),
                div(),
                cx,
            ));
        }
        section("Network", rows, cx)
    }

    fn snapshots_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let running = vm.status.is_running();
        let mut rows: Vec<AnyElement> = vm
            .snapshots
            .iter()
            .map(|s| {
                let (n1, n2) = (vm.name.clone(), vm.name.clone());
                let (id1, id2) = (s.id.clone(), s.id.clone());
                setting_row(
                    &format_time(s.created_at),
                    Some(
                        if s.has_saved_state { "Disk, settings and suspended session" } else { "Disk and settings" }
                            .into(),
                    ),
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("restore-{}", s.id)))
                                .small()
                                .label("Restore…")
                                .disabled(running)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.snapshot_action(&n1, &id1, true, window, cx)
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("delete-snapshot-{}", s.id)))
                                .icon(IconName::Delete)
                                .ghost()
                                .xsmall()
                                .tooltip("Delete snapshot")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.snapshot_action(&n2, &id2, false, window, cx)
                                })),
                        ),
                    cx,
                )
            })
            .collect();
        let name = vm.name.clone();
        rows.push(setting_row(
            if vm.snapshots.is_empty() { "No snapshots" } else { "New snapshot" },
            Some(
                if running {
                    "Shut down or suspend the VM to take one"
                } else {
                    "Saves the disk and settings, plus the session if suspended. Takes space only as the disk changes"
                }
                .into(),
            ),
            Button::new("take-snapshot")
                .small()
                .icon(IconName::Plus)
                .label("Take Snapshot")
                .disabled(running || vm.status == Status::Incomplete)
                .on_click(cx.listener(move |this, _, _, cx| this.take_snapshot(&name, cx))),
            cx,
        ));
        section("Snapshots", rows, cx)
    }

    fn shares_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let mut rows: Vec<AnyElement> = c
            .shared_folders
            .iter()
            .map(|s| {
                let (n1, n2) = (vm.name.clone(), vm.name.clone());
                let (s1, s2) = (s.name.clone(), s.name.clone());
                setting_row(
                    &s.name,
                    Some(s.path.display().to_string()),
                    h_flex()
                        .gap_3()
                        .child(
                            Switch::new(SharedString::from(format!("ro-{}", s.name)))
                                .label("Read-only")
                                .checked(s.read_only)
                                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.edit(
                                        &n1,
                                        |c| {
                                            c.shared_folders
                                                .iter_mut()
                                                .filter(|f| f.name == s1)
                                                .for_each(|f| f.read_only = on)
                                        },
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("unshare-{}", s.name)))
                                .icon(IconName::Close)
                                .ghost()
                                .xsmall()
                                .tooltip("Stop sharing")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.edit(&n2, |c| c.shared_folders.retain(|f| f.name != s2), cx)
                                })),
                        ),
                    cx,
                )
            })
            .collect();
        let name = vm.name.clone();
        let hint = match (c.os, c.engine()) {
            (_, Engine::Ferro) => "Not available on the Ferro engine yet".to_string(),
            (GuestOs::Linux, Engine::Qemu) => {
                "Shared over 9p. In the guest: sudo mount -t 9p -o trans=virtio <folder name> /mnt".to_string()
            }
            (GuestOs::Linux, _) if !c.shared_folders.is_empty() => {
                format!("In the guest: sudo mount -t virtiofs {LINUX_SHARE_TAG} /mnt")
            }
            (GuestOs::Linux, _) => "Shared with the guest over virtiofs".to_string(),
            (GuestOs::Windows, Engine::Apple) => {
                "In the guest, install WinFsp and the VirtIO-FS service from the virtio-win drivers".to_string()
            }
            (GuestOs::Windows, Engine::Qemu) => {
                "Not available for Windows on QEMU yet. Use a network share instead".to_string()
            }
            (GuestOs::Macos, _) => "Folders appear in the guest at /Volumes/My Shared Files".to_string(),
        };
        rows.push(setting_row(
            if c.shared_folders.is_empty() { "No shared folders" } else { "Add another" },
            Some(hint),
            Button::new("add-share").small().icon(IconName::Plus).label("Add Folder…").on_click(cx.listener(
                move |this, _, _, cx| {
                    let name = name.clone();
                    this.pick_path(true, "Share", cx, move |this, path, cx| {
                        let share = manager::shared_folder_for(&this.vm(&name).unwrap().config, &path);
                        if let Some(share) = this.report("Couldn't share that folder", share, cx) {
                            this.edit(&name, |c| c.shared_folders.push(share), cx)
                        }
                    });
                },
            )),
            cx,
        ));
        section("Shared Folders", rows, cx)
    }

    fn integration_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        // These integrations come from Apple's Virtualization framework, or Ferro's own VMM.
        let apple = c.engine() == Engine::Apple;
        let ferro = c.engine() == Engine::Ferro;
        let linux = c.os == GuestOs::Linux && apple;
        let toggle =
            |id: &'static str, checked: bool, f: fn(&mut crate::config::VmConfig, bool), cx: &mut Context<Self>| {
                let name = vm.name.clone();
                Switch::new(id).checked(checked).on_click(cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.edit(&name, |c| f(c, on), cx)
                }))
            };
        let mut rows = vec![
            setting_row("Sound", None, toggle("audio", c.audio, |c, v| c.audio = v, cx), cx),
            setting_row(
                "Microphone",
                Some("Give the guest access to this Mac's microphone".into()),
                toggle("mic", c.microphone, |c, v| c.microphone = v, cx),
                cx,
            ),
        ];
        if c.os == GuestOs::Linux && (apple || ferro) {
            rows.push(setting_row(
                "Clipboard sharing",
                Some("Needs spice-vdagent installed in the guest".into()),
                toggle("clipboard", c.clipboard, |c, v| c.clipboard = v, cx),
                cx,
            ));
        }
        if linux {
            let availability = machine::rosetta_availability();
            let name = vm.name.clone();
            // Turning it on installs Rosetta on the Mac first if it isn't there yet.
            let control = Switch::new("rosetta").checked(c.rosetta).disabled(availability == "not supported").on_click(
                cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    if on && machine::rosetta_availability() == "not installed" {
                        this.install_rosetta(cx);
                    }
                    this.edit(&name, |c| c.rosetta = on, cx)
                }),
            );
            rows.push(setting_row(
                "Rosetta",
                Some(match (c.rosetta, self.rosetta_installing()) {
                    (_, true) => "Installing Rosetta on this Mac…".to_string(),
                    (true, false) => format!(
                        "Run x86_64 Linux programs. In the guest: mount -t virtiofs {ROSETTA_TAG} /mnt/rosetta, then register it with binfmt"
                    ),
                    (false, false) => "Run x86_64 Linux binaries in this ARM64 guest".to_string(),
                }),
                control,
                cx,
            ));
        }
        if (apple && c.os != GuestOs::Macos || ferro)
            && unsafe { objc2_virtualization::VZGenericPlatformConfiguration::isNestedVirtualizationSupported() }
        {
            rows.push(setting_row(
                "Nested virtualization",
                Some(
                    if c.os == GuestOs::Windows {
                        "Let this VM run VMs of its own, such as WSL 2 or Hyper-V"
                    } else {
                        "Let this VM run VMs of its own"
                    }
                    .into(),
                ),
                toggle("nested", c.nested_virtualization, |c, v| c.nested_virtualization = v, cx),
                cx,
            ));
        }
        section("Integration", rows, cx)
    }

    fn location_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let name = vm.name.clone();
        section(
            "Files",
            vec![setting_row(
                "Location",
                Some(vm.path.display().to_string()),
                Button::new("reveal")
                    .small()
                    .icon(IconName::FolderOpen)
                    .label("Show in Finder")
                    .on_click(cx.listener(move |this, _, _, _| this.reveal(&name))),
                cx,
            )],
            cx,
        )
    }

    /// A second ISO, such as the virtio-win drivers for Windows.
    fn driver_iso_row(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let (n1, n2) = (vm.name.clone(), vm.name.clone());
        let label = c
            .driver_iso
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| format!("{} · attached as a USB drive", f.to_string_lossy()));
        let controls = h_flex()
            .gap_2()
            .child(
                Button::new("choose-driver-iso")
                    .small()
                    .label(if c.driver_iso.is_some() { "Change…" } else { "Choose…" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let name = n1.clone();
                        this.pick_path(false, "Attach", cx, move |this, path, cx| {
                            this.edit(&name, |c| c.driver_iso = Some(path), cx)
                        });
                    })),
            )
            .when(c.driver_iso.is_some(), |d| {
                d.child(
                    Button::new("eject-driver-iso")
                        .small()
                        .ghost()
                        .label("Eject")
                        .on_click(cx.listener(move |this, _, _, cx| this.edit(&n2, |c| c.driver_iso = None, cx))),
                )
            });
        setting_row(
            "Driver ISO",
            Some(label.unwrap_or_else(|| {
                "None attached. The virtio-win ISO has Windows drivers for networking and shared folders".into()
            })),
            controls,
            cx,
        )
    }

    /// What runs the VM. ARM64 guests can switch between Apple's framework and QEMU.
    fn engine_row(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let engine = c.engine();
        let mut hint = match (c.arch, engine) {
            (Arch::X86_64, _) => {
                "QEMU emulates this x86_64 machine, so it runs much slower than an ARM64 guest".to_string()
            }
            (Arch::Arm64, Engine::Apple) => "Apple's Virtualization framework".to_string(),
            (Arch::Arm64, Engine::Qemu) => "QEMU, accelerated by Hypervisor.framework".to_string(),
            (Arch::Arm64, Engine::Ferro) => match c.ferro_vmm_ready() {
                Ok(()) => "Ferro's own VMM on Hypervisor.framework: UEFI or a kernel, display, network, shared folders"
                    .to_string(),
                Err(why) => format!("Ferro's own VMM on Hypervisor.framework · {why}"),
            },
        };
        if engine == Engine::Qemu
            && let Err(why) = manager::qemu_status(c.arch)
        {
            hint = format!("{hint} · {why}");
        }
        if vm.status == Status::Suspended {
            hint = format!("{hint} · discard the saved state to switch");
        }
        let locked = vm.status.is_running() || vm.status == Status::Suspended;
        let control = if c.arch == Arch::Arm64 {
            let pick = |id: &'static str, label: &'static str, value: Engine, cx: &mut Context<Self>| {
                let name = vm.name.clone();
                Button::new(id)
                    .small()
                    .label(label)
                    .disabled(locked)
                    .when(engine == value, |b| b.primary())
                    .when(engine != value, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, _, cx| this.edit(&name, |c| c.engine_choice = value, cx)))
            };
            h_flex()
                .gap_1()
                .child(pick("engine-apple", "Apple", Engine::Apple, cx))
                .child(pick("engine-qemu", "QEMU", Engine::Qemu, cx))
                .when(c.os == GuestOs::Linux, |d| d.child(pick("engine-ferro", "Ferro", Engine::Ferro, cx)))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        setting_row("Engine", Some(hint), control, cx)
    }
}
