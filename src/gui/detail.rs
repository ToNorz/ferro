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
use crate::machine;
use crate::manager::{self, DISPLAY_PRESETS, Status};
use crate::network::{self, Endpoint, Helper};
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
        children.push(self.resource_overview(vm, cx).into_any_element());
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
            (_, _, true) => " · Intel / AMD mode (slower)".to_string(),
            (_, Engine::Qemu, false) => " · More compatible mode".to_string(),
            (_, Engine::Ferro, false) => " · Experimental mode".to_string(),
            (_, Engine::Apple, false) => " · Apple silicon".to_string(),
        };
        let subtitle = format!(
            "{}{platform}  ·  {} CPU cores  ·  {} memory  ·  {} storage",
            c.os,
            c.cpus,
            format_size(c.memory_mib << 20),
            format_size(vm.disk_size)
        );
        let status = match (vm.status, &vm.ip) {
            (Status::Running(_), Some(ip)) => format!("Running · Network address {ip}"),
            (s, _) => s.label().to_string(),
        };
        v_flex()
            .gap_4()
            .px_5()
            .py_5()
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().primary.opacity(0.28))
            .bg(cx.theme().primary.opacity(0.045))
            .child(
                h_flex()
                    .gap_4()
                    .child(icon_tile(FerroApp::os_icon(c.os), 76., cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_2xl().font_weight(FontWeight::SEMIBOLD).truncate().child(vm.name.clone()))
                            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(subtitle)),
                    )
                    .child(status_pill(vm.status, status, cx)),
            )
            .child(self.render_actions(vm, cx))
    }

    /// A quick dashboard summary before the editable settings below.
    fn resource_overview(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let items = [
            ("CPU CORES", c.cpus.to_string()),
            ("MEMORY", format_size(c.memory_mib << 20)),
            ("STORAGE", format!("{} used", format_size(vm.disk_usage))),
        ];
        h_flex().gap_3().children(items.into_iter().map(|(label, value)| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .px_4()
                .py_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().group_box.opacity(0.72))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).truncate().child(value))
        }))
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
                        .label("Save & Close")
                        .tooltip("Save this session and close the virtual machine. Open it later to continue where you left off.")
                        .on_click(cx.listener(move |this, _, _, cx| this.control(&b, ControlSignal::Suspend, cx)))
                        .into_any_element(),
                );
                primary.push(
                    Button::new("force-stop")
                        .danger()
                        .label("Stop Immediately")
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
                        .label("Discard saved session")
                        .tooltip("Forget this saved session. Next time, the virtual machine starts from the beginning.")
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
                    .label("Make a Copy")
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
            .child(div().w(px(110.)).child(Input::new(&self.resize_input).suffix("GB").disabled(running)))
            .child(
                Button::new("grow-disk")
                    .small()
                    .label("Increase storage")
                    .disabled(running)
                    .tooltip("Raise the maximum storage this virtual machine can use.")
                    .on_click(cx.listener(move |this, _, window, cx| this.resize_disk(&n3, window, cx))),
            );
        let display = h_flex().max_w(px(320.)).gap_1().flex_wrap().children(DISPLAY_PRESETS.iter().map(|&(w, h)| {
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

        let mut rows = vec![
            setting_row("CPU cores", Some(format!("This Mac has {host_cpus}")), cpus, cx),
            setting_row("Memory", Some(format!("Up to {max_gib} GB of this Mac's {host_gib} GB")), memory, cx),
            setting_row(
                "Storage",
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
            setting_row(
                "Screen size",
                Some("Starting size. The screen adjusts when you resize the window.".into()),
                display,
                cx,
            ),
        ];
        if c.engine() != Engine::Qemu {
            let n = name.clone();
            rows.insert(
                2,
                setting_row(
                    "Fixed memory",
                    Some("Keep the full allocation when macOS needs memory. Leave enough for your Mac.".into()),
                    Switch::new("fixed-memory").checked(c.fixed_memory).on_click(
                        cx.listener(move |this, on: &bool, _, cx| this.edit(&n, |c| c.fixed_memory = *on, cx)),
                    ),
                    cx,
                ),
            );
        }
        if c.os == GuestOs::Linux && c.engine() == Engine::Apple {
            let n = name.clone();
            rows.push(setting_row(
                "Retina resolution",
                Some("Sharper text at a higher graphics cost. Try 200% scaling in Linux. Toggle live in View.".into()),
                Switch::new("linux-retina")
                    .checked(c.linux_retina)
                    .on_click(cx.listener(move |this, on: &bool, _, cx| this.edit(&n, |c| c.linux_retina = *on, cx))),
                cx,
            ));
        }
        section("Performance", rows, cx)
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
            "Installer file",
            Some(if c.iso.is_some() && c.os == GuestOs::Windows {
                format!("{iso_label} · attached for Windows setup. You can remove it after Windows is installed.")
            } else if c.iso.is_some() {
                format!("{iso_label} · attached for setup. Remove it when installation is done.")
            } else {
                "No installer selected".to_string()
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
        section("Startup & system", rows, cx)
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
            let hint = "Optional advanced setting. Most Linux installers do not need this.";
            let set = |c: &mut VmConfig, kernel: PathBuf| {
                c.kernel_boot = Some(crate::config::LinuxKernelBoot { kernel, initrd: None, cmdline: String::new() })
            };
            return vec![
                setting_row(
                    "Linux startup file",
                    Some(hint.into()),
                    picker("choose-kernel", false, "Choose", set, cx),
                    cx,
                )
                .into_any_element(),
            ];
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
            setting_row("Linux startup file", Some(file_name(&k.kernel)), kernel_controls, cx).into_any_element(),
            setting_row(
                "Additional startup file",
                Some(k.initrd.as_deref().map_or("No file selected".to_string(), file_name)),
                initrd_controls,
                cx,
            )
            .into_any_element(),
        ]
    }

    fn network_section(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let locked = vm.status.is_running() || vm.status == Status::Suspended;
        let modes = [
            ("Off", NetworkMode::None),
            ("NAT", NetworkMode::Nat),
            ("Shared", NetworkMode::Shared),
            ("Bridged", NetworkMode::Bridged),
        ];
        let controls = h_flex().gap_1().children(modes.into_iter().map(|(label, mode)| {
            let name = vm.name.clone();
            Button::new(SharedString::from(format!("network-{label}")))
                .small()
                .label(label)
                .disabled(locked)
                .when(c.network == mode, |b| b.primary())
                .when(c.network != mode, |b| b.ghost())
                .on_click(cx.listener(move |this, _, _, cx| this.edit(&name, |cfg| network::select(cfg, mode), cx)))
        }));
        let mut hint = match c.network {
            NetworkMode::None => "No network adapter.",
            NetworkMode::Nat if c.engine() == Engine::Apple => {
                "Use your Mac’s internet connection through Apple’s NAT."
            }
            NetworkMode::Nat => "Private internet access. The guest can reach your Mac at 10.0.2.2.",
            NetworkMode::Shared => "Share a private network with your Mac and other Shared VMs, with internet access.",
            NetworkMode::Bridged => "Join the local network directly. Other devices can reach this VM.",
        }
        .to_string();
        if locked {
            hint.push_str(" Shut down the VM to change its network.");
        }
        let mut rows = vec![setting_row("Connection", Some(hint), controls, cx)];
        let available = if c.network == NetworkMode::Bridged { network::interfaces() } else { vec![] };
        let endpoint = if matches!(c.network, NetworkMode::Shared | NetworkMode::Bridged) {
            Some(Endpoint::resolve(c, &available))
        } else {
            None
        };
        if c.network == NetworkMode::Bridged {
            let interfaces =
                h_flex().max_w(px(320.)).flex_wrap().gap_1().children(available.iter().map(|(id, label)| {
                    let name = vm.name.clone();
                    let selected = c.bridge_interface.as_ref() == Some(id);
                    let id = id.clone();
                    Button::new(SharedString::from(format!("bridge-{id}")))
                        .small()
                        .label(label.clone())
                        .disabled(locked)
                        .when(selected, |b| b.primary())
                        .when(!selected, |b| b.ghost())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.edit(&name, |cfg| cfg.bridge_interface = Some(id.clone()), cx)
                        }))
                }));
            let hint = if available.is_empty() {
                "No bridge interfaces available on this Mac.".into()
            } else {
                "Check the guest or your router for the VM’s address.".into()
            };
            rows.push(setting_row("Bridge interface", Some(hint), interfaces, cx));
        }
        match endpoint {
            Some(Ok(endpoint)) if !endpoint.present() => {
                if let Some(helper) = endpoint.helper {
                    rows.push(self.helper_row(helper, false, cx));
                } else {
                    rows.push(setting_row(
                        "External network helper",
                        Some(format!(
                            "Start socket_vmnet at {} or use the bundled Ferro.app.",
                            endpoint.path.display()
                        )),
                        div(),
                        cx,
                    ));
                }
            }
            Some(Err(e)) => rows.push(setting_row("Network unavailable", Some(e.to_string()), div(), cx)),
            _ => {}
        }
        for helper in &self.network_helpers {
            rows.push(self.helper_row(helper.clone(), true, cx));
        }
        if network::uses_host_dhcp(c) {
            rows.push(setting_row(
                "Network address",
                Some(match (&vm.ip, vm.status.is_running()) {
                    (Some(ip), _) => format!("Use {ip} to connect to the virtual machine."),
                    (None, true) => "Waiting for an address…".into(),
                    (None, false) => "Shown when the virtual machine is running.".into(),
                }),
                div(),
                cx,
            ));
        }
        section("Network", rows, cx)
    }

    fn helper_row(&self, helper: Helper, active: bool, cx: &mut Context<Self>) -> AnyElement {
        let in_use = active && self.vms.iter().any(|vm| vm.status.is_running() && helper.matches(&vm.config));
        let hint = if in_use {
            "Shut down VMs using this network before stopping the helper."
        } else if active {
            "Available to your VMs until you stop the helper or restart your Mac."
        } else {
            "Start the bundled helper with administrator approval. It stops when you restart your Mac."
        };
        let title = helper.title();
        let control = Button::new(SharedString::from(format!("helper-{}", helper.key())))
            .small()
            .label(if active { "Stop helper" } else { "Start helper" })
            .disabled(in_use || self.network_busy)
            .when(!active, |b| b.primary())
            .on_click(cx.listener(move |this, _, _, cx| this.change_helper(helper.clone(), !active, cx)));
        setting_row(&title, Some(hint.into()), control, cx)
    }

    fn change_helper(&mut self, helper: Helper, start: bool, cx: &mut Context<Self>) {
        if self.network_busy {
            return;
        }
        self.network_busy = true;
        let title = helper.title();
        self.info(format!("{title} is waiting for administrator approval…"), cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { helper.change(start) }).await;
            let _ = this.update(cx, |this, cx| {
                this.network_busy = false;
                this.reload();
                match result {
                    Ok(()) if start => this.info(format!("{title} is ready. You can start the VM."), cx),
                    Ok(()) => this.info(format!("{title} helper stopped."), cx),
                    Err(e) => this.error(format!("{e:#}"), cx),
                }
            });
        })
        .detach();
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
                        if s.has_saved_state { "Includes the open session" } else { "System files and settings" }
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
            if vm.snapshots.is_empty() { "No saved points" } else { "Save a restore point" },
            Some(
                if running {
                    "Close or save the virtual machine first"
                } else {
                    "Save the current system so you can return to it later. Uses extra space as files change."
                }
                .into(),
            ),
            Button::new("take-snapshot")
                .small()
                .icon(IconName::Plus)
                .label("Save Restore Point")
                .disabled(running || vm.status == Status::Incomplete)
                .on_click(cx.listener(move |this, _, _, cx| this.take_snapshot(&name, cx))),
            cx,
        ));
        section("Restore points", rows, cx)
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
            (GuestOs::Linux, Engine::Qemu) => {
                "Linux needs an extra setup step before shared folders appear.".to_string()
            }
            (GuestOs::Linux, _) if !c.shared_folders.is_empty() => {
                "Available in Linux after a one-time setup step.".to_string()
            }
            (GuestOs::Linux, _) => "Available inside Linux after you mount it.".to_string(),
            // Windows VMs don't run on the Ferro engine (`VmConfig::engine` gives them Apple's).
            (GuestOs::Windows, Engine::Apple | Engine::Ferro) => {
                "Install the Windows shared-folder support from the optional driver file to use this folder."
                    .to_string()
            }
            (GuestOs::Windows, Engine::Qemu) => {
                "Not available for this Windows setup. Use a network shared folder instead.".to_string()
            }
            (GuestOs::Macos, _) => "Find this folder in the virtual machine under Shared Files.".to_string(),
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
        section("Folders shared with this virtual machine", rows, cx)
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
                Some("Let the virtual machine use this Mac's microphone.".into()),
                toggle("mic", c.microphone, |c, v| c.microphone = v, cx),
                cx,
            ),
        ];
        if c.os == GuestOs::Linux && (apple || ferro) {
            rows.push(setting_row(
                "Copy and paste",
                Some("Copy text between your Mac and Linux. May need the copy and paste helper inside Linux.".into()),
                toggle("clipboard", c.clipboard, |c, v| c.clipboard = v, cx),
                cx,
            ));
        }
        if linux {
            rows.push(setting_row(
                "Trackpad scrolling",
                Some("Accumulate small two-finger movements into wheel steps for Linux. Toggle live in View.".into()),
                toggle("trackpad-scroll", c.trackpad_scroll, |c, v| c.trackpad_scroll = v, cx),
                cx,
            ));
            rows.push(setting_row(
                "Capture shortcuts in full screen",
                Some(
                    "Send system shortcuts to Linux on entry. Use Machine → Capture System Keys to release them."
                        .into(),
                ),
                toggle("capture-full-screen", c.capture_full_screen, |c, v| c.capture_full_screen = v, cx),
                cx,
            ));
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
                "Run Intel Linux apps",
                Some(match (c.rosetta, self.rosetta_installing()) {
                    (_, true) => "Setting up Apple's Intel app support on this Mac…".to_string(),
                    (true, false) => "Lets this Apple silicon Linux system run apps made for Intel Macs.".to_string(),
                    (false, false) => {
                        "Run apps made for Intel Macs inside this Apple silicon Linux system.".to_string()
                    }
                }),
                control,
                cx,
            ));
        }
        if (apple && c.os != GuestOs::Macos || ferro)
            && unsafe { objc2_virtualization::VZGenericPlatformConfiguration::isNestedVirtualizationSupported() }
        {
            rows.push(setting_row(
                "Run other virtual machines inside this one",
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
        section("Sharing & devices", rows, cx)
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
            "Windows support file",
            Some(label.unwrap_or_else(|| "Optional. May help Windows recognize network and shared folders.".into())),
            controls,
            cx,
        )
    }

    /// What runs the VM. ARM64 guests can switch between Apple's framework and QEMU.
    fn engine_row(&self, vm: &VmRow, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let c = &vm.config;
        let engine = c.engine();
        let mut hint = match (c.arch, engine) {
            (Arch::X86_64, _) => "Intel / AMD system. Runs slower on this Mac.".to_string(),
            (Arch::Arm64, Engine::Apple) => "Recommended for speed. Built into macOS.".to_string(),
            (Arch::Arm64, Engine::Qemu) => "Supports a wider range of devices and installers.".to_string(),
            (Arch::Arm64, Engine::Ferro) => match c.ferro_vmm_ready() {
                Ok(()) => "Experimental mode from Ferro.".to_string(),
                Err(_) => "Experimental mode is not available right now.".to_string(),
            },
        };
        if engine == Engine::Qemu
            && let Err(why) = manager::qemu_status(c.arch)
        {
            hint = format!("{hint} This mode is not ready: {why}");
        }
        if vm.status == Status::Suspended {
            hint = format!("{hint} Close the saved session before switching modes.");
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
                .child(pick("engine-apple", "Recommended", Engine::Apple, cx))
                .child(pick("engine-qemu", "More compatible", Engine::Qemu, cx))
                .when(c.os == GuestOs::Linux, |d| d.child(pick("engine-ferro", "Experimental", Engine::Ferro, cx)))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        setting_row("Virtual machine mode", Some(hint), control, cx)
    }
}
