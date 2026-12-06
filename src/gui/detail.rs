//! The page for one VM: controls, status, and settings.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{icon_tile, section, setting_row, status_color, status_dot, stepper};
use super::{FerroApp, VmRow};
use crate::config::{GuestOs, NetworkMode};
use crate::machine::{self, LINUX_SHARE_TAG, ROSETTA_TAG};
use crate::manager::{self, DISPLAY_PRESETS, Status};
use crate::runner::ControlSignal;
use crate::util::{format_size, format_time};

impl FerroApp {
    pub fn render_detail(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let running = vm.status.is_running();
        v_flex()
            // Per-VM id so each VM page keeps its own scroll position.
            .id(SharedString::from(format!("detail-{}", vm.name)))
            .size_full()
            .overflow_y_scroll()
            .px_8()
            .pt_6()
            .pb_10()
            .gap_6()
            .child(self.render_header(vm, cx))
            .when(running, |d| {
                d.child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                    "This VM is running in its own window. Setting changes take effect the next time it starts.",
                ))
            })
            .child(self.hardware_section(vm, cx))
            .when(vm.config.os == GuestOs::Linux, |d| d.child(self.boot_section(vm, cx)))
            .child(self.network_section(vm, cx))
            .child(self.snapshots_section(vm, cx))
            .child(self.shares_section(vm, cx))
            .child(self.integration_section(vm, cx))
            .child(self.location_section(vm, cx))
    }

    fn render_header(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let subtitle = format!(
            "{} · {} CPUs · {} memory · {} disk",
            c.os,
            c.cpus,
            format_size(c.memory_mib << 20),
            format_size(vm.disk_size)
        );
        v_flex()
            .gap_4()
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
                    .child(
                        h_flex()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(status_dot(status_color(vm.status, cx)))
                            .child(div().text_sm().child(match (vm.status, &vm.ip) {
                                (Status::Running(_), Some(ip)) => format!("Running · {ip}"),
                                (s, _) => s.label().to_string(),
                            })),
                    ),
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
                primary.push(
                    Button::new("suspend")
                        .icon(IconName::Pause)
                        .label("Suspend")
                        .tooltip("Save the VM's state to disk and stop it; Resume picks up where you left off")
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
                        .tooltip("Forget the suspended session and boot fresh next time")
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
        let (a, b, c) = (name.clone(), name.clone(), name.clone());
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
                    .tooltip("Instant copy-on-write copy")
                    .on_click(cx.listener(move |this, _, _, cx| this.clone_vm(&a, cx))),
            )
            .child(
                Button::new("reveal")
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .label("Show in Finder")
                    .on_click(cx.listener(move |this, _, _, _| this.reveal(&b))),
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
                    .tooltip("Make the disk bigger; then grow the partition inside the guest")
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
                setting_row(
                    "Memory",
                    Some(format!("This Mac has {host_gib} GB; up to {max_gib} GB leaves enough for macOS")),
                    memory,
                    cx,
                ),
                setting_row(
                    "Disk",
                    Some(format!(
                        "{} · {} used on this Mac · {} free{}",
                        format_size(vm.disk_size),
                        format_size(vm.disk_usage),
                        format_size(crate::bundle::free_space()),
                        if running { " · shut down to grow it" } else { "" }
                    )),
                    disk,
                    cx,
                ),
                setting_row("Display", Some("The window also resizes the guest display".into()), display, cx),
            ],
            cx,
        )
    }

    fn boot_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let (n1, n2) = (vm.name.clone(), vm.name.clone());
        let iso_label = c
            .iso
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "None".into());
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
            Some(format!("{iso_label} — attached as a USB drive; eject it after installing")),
            iso_controls,
            cx,
        )];
        if let Some(k) = &c.kernel_boot {
            rows.push(setting_row("Kernel boot", Some(format!("{} {}", k.kernel.display(), k.cmdline)), div(), cx));
        }
        section("Boot", rows, cx)
    }

    fn network_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let name = vm.name.clone();
        let nat = c.network == NetworkMode::Nat;
        let mut rows = vec![setting_row(
            "Networking",
            Some("Shared NAT: the VM can reach the internet and this Mac".into()),
            Switch::new("network").checked(nat).on_click(cx.listener(move |this, on: &bool, _, cx| {
                let mode = if *on { NetworkMode::Nat } else { NetworkMode::None };
                this.edit(&name, |c| c.network = mode, cx)
            })),
            cx,
        )];
        if nat {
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
                    Some(if s.has_saved_state { "Resumes the suspended session" } else { "Disk and settings" }.into()),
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
            if vm.snapshots.is_empty() { "No snapshots" } else { "Take another" },
            Some(
                if running {
                    "Suspend or shut down the VM to take a snapshot"
                } else {
                    "Instant, and only uses space as the disk changes. Snapshotting a suspended VM keeps its session"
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
        let hint = match c.os {
            GuestOs::Linux if !c.shared_folders.is_empty() => {
                format!("In the guest: sudo mount -t virtiofs {LINUX_SHARE_TAG} /mnt")
            }
            GuestOs::Linux => "Folders appear inside the guest via virtiofs".to_string(),
            GuestOs::Macos => "Folders appear in the guest at /Volumes/My Shared Files".to_string(),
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
        let linux = c.os == GuestOs::Linux;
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
                Some("Let the VM hear this Mac's microphone".into()),
                toggle("mic", c.microphone, |c, v| c.microphone = v, cx),
                cx,
            ),
        ];
        if linux {
            rows.push(setting_row(
                "Clipboard sharing",
                Some("Needs spice-vdagent in the guest".into()),
                toggle("clipboard", c.clipboard, |c, v| c.clipboard = v, cx),
                cx,
            ));
            let availability = machine::rosetta_availability();
            let control = if availability == "not installed" {
                Button::new("install-rosetta")
                    .small()
                    .label(if self.rosetta_installing() { "Installing…" } else { "Install Rosetta" })
                    .disabled(self.rosetta_installing())
                    .on_click(cx.listener(|this, _, _, cx| this.install_rosetta(cx)))
                    .into_any_element()
            } else {
                toggle("rosetta", c.rosetta, |c, v| c.rosetta = v, cx)
                    .disabled(availability != "installed")
                    .into_any_element()
            };
            rows.push(setting_row(
                "Rosetta",
                Some(if c.rosetta {
                    format!("Run x86_64 Linux programs. In the guest: mount -t virtiofs {ROSETTA_TAG} /mnt/rosetta, then register it with binfmt")
                } else {
                    "Run x86_64 Linux programs on Apple Silicon".to_string()
                }),
                control,
                cx,
            ));
            if unsafe { objc2_virtualization::VZGenericPlatformConfiguration::isNestedVirtualizationSupported() } {
                rows.push(setting_row(
                    "Nested virtualization",
                    Some("Run VMs inside this VM".into()),
                    toggle("nested", c.nested_virtualization, |c, v| c.nested_virtualization = v, cx),
                    cx,
                ));
            }
        }
        section("Integration", rows, cx)
    }

    fn location_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        section(
            "Files",
            vec![setting_row(
                "Bundle",
                Some(vm.path.display().to_string()),
                div().text_xs().text_color(cx.theme().muted_foreground).child("disk.img · config.json · console.log"),
                cx,
            )],
            cx,
        )
    }
}
