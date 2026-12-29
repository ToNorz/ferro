//! VM settings sheet. Only configuration changes belong to the draft.
use super::*;
use gpui_kit::component::slider::{SliderEvent, SliderState};

pub(in crate::gui) struct Editor {
    original: VmConfig,
    pub(in crate::gui) draft: VmConfig,
    pane: Pane,
    pub(super) memory: Entity<SliderState>,
    _subscription: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pane {
    Information,
    System,
    Boot,
    Sharing,
    Input,
    Display,
    Network,
    Sound,
    Drive,
    Snapshots,
}

impl Pane {
    fn item(self) -> (&'static str, IconName, u32) {
        match self {
            Self::Information => ("Information", IconName::Info, 0x1684ff),
            Self::System => ("System", IconName::Cpu, 0x777980),
            Self::Boot => ("Boot", IconName::ArrowUp, 0xef8c14),
            Self::Sharing => ("Sharing", IconName::Folder, 0x258ee6),
            Self::Input => ("Input", IconName::CaseSensitive, 0x777980),
            Self::Display => ("Display", IconName::Frame, 0x5856d6),
            Self::Network => ("Network", IconName::Globe, 0x1583ed),
            Self::Sound => ("Sound", IconName::Mic, 0xe84254),
            Self::Drive => ("Disk Image", IconName::HardDrive, 0x797b82),
            Self::Snapshots => ("Snapshots", IconName::RotateCw, 0x26a86c),
        }
    }
}

impl FerroApp {
    pub(super) fn open_editor(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(vm) = self.vm(name) else { return };
        let original = vm.config.clone();
        let memory = cx.new(|_| {
            SliderState::new()
                .min(1024.)
                .max((manager::max_memory_gib() * 1024) as f32)
                .step(256.)
                .default_value(original.memory_mib as f32)
        });
        let subscription = cx.subscribe(&memory, |this, _, event, cx| {
            if let SliderEvent::Change(value) = event
                && let Some(editor) = &mut this.editor
            {
                editor.draft.memory_mib = value.end() as u64;
                cx.notify();
            }
        });
        self.resize_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.editor =
            Some(Editor { draft: original.clone(), original, pane: Pane::System, memory, _subscription: subscription });
        cx.notify();
    }

    pub(in crate::gui) fn close_editor(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        if save && let Some(editor) = &self.editor {
            let install_rosetta = !editor.original.rosetta
                && editor.draft.rosetta
                && editor.draft.engine() == Engine::Apple
                && machine::rosetta_availability() == "not installed";
            let result = manager::save_settings(&editor.original, &editor.draft);
            if self.report("Couldn’t save settings", result, cx).is_none() {
                return;
            }
            if install_rosetta {
                self.install_rosetta(cx);
            }
        }
        self.editor = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(in crate::gui) fn render_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.editor.as_ref()?;
        let mut vm = self.vm(&editor.original.name)?.clone();
        vm.config = editor.draft.clone();
        let pane = editor.pane;
        let theme = cx.theme().clone();
        let dark = theme.is_dark();
        let sidebar = if dark { 0x29292c } else { 0xeeeeef };
        let surface = if dark { 0x202022 } else { 0xf8f8fa };
        let group = |label: &'static str| {
            div()
                .mt_3()
                .mb_1()
                .px_2()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(label)
        };
        let entry = |p: Pane| {
            let (label, icon, color) = p.item();
            h_flex()
                .id(label)
                .h(px(32.))
                .flex_shrink_0()
                .px_2()
                .gap_2()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .when(p == pane, |d| d.bg(rgb(0x126ad8)).text_color(white()))
                .when(p != pane, |d| d.hover(|s| s.bg(theme.foreground.opacity(0.07))))
                .child(
                    h_flex()
                        .size(px(21.))
                        .rounded(px(5.))
                        .justify_center()
                        .bg(rgb(color))
                        .child(Icon::new(icon).size(px(15.)).text_color(white())),
                )
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(editor) = &mut this.editor {
                        editor.pane = p;
                        cx.notify();
                    }
                }))
        };
        let nav = v_flex()
            .w(px(198.))
            .h_full()
            .flex_shrink_0()
            .rounded_l_xl()
            .bg(rgb(sidebar))
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h(px(54.))
                    .px_4()
                    .gap_2()
                    .flex_shrink_0()
                    .child(Self::os_icon(vm.config.os).size(px(24.)))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(vm.name.clone())),
            )
            .child(
                v_flex()
                    .id("settings-nav")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_4()
                    .gap_0p5()
                    .child(entry(Pane::Information))
                    .child(entry(Pane::System))
                    .when(vm.config.os != GuestOs::Macos, |d| d.child(entry(Pane::Boot)))
                    .child(entry(Pane::Sharing))
                    .when(vm.config.os == GuestOs::Linux && vm.config.engine() == Engine::Apple, |d| {
                        d.child(entry(Pane::Input))
                    })
                    .child(group("Devices"))
                    .child(entry(Pane::Display))
                    .child(entry(Pane::Network))
                    .child(entry(Pane::Sound))
                    .child(group("Drives"))
                    .child(entry(Pane::Drive))
                    .child(entry(Pane::Snapshots)),
            );
        let mut body = v_flex().p_5().gap_5();
        match pane {
            Pane::Information => {
                let c = &vm.config;
                body = body
                    .child(
                        h_flex().gap_4().child(super::super::widgets::icon_tile(Self::os_icon(c.os), 72., cx)).child(
                            v_flex()
                                .min_w_0()
                                .child(
                                    div().truncate().text_xl().font_weight(FontWeight::SEMIBOLD).child(vm.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("{} · {}", c.os, c.arch)),
                                ),
                        ),
                    )
                    .child(section(
                        "Virtual Machine",
                        vec![
                            setting_row("Engine", None, c.engine().to_string(), cx),
                            setting_row(
                                "Created",
                                None,
                                if c.created_at == 0 { "Unknown".to_owned() } else { format_time(c.created_at) },
                                cx,
                            ),
                            setting_row("Size on Disk", None, format_size(vm.disk_usage), cx),
                        ],
                        cx,
                    ))
                    .child(self.location_section(&vm, cx));
            }
            Pane::System => body = body.child(self.system_section(&vm, editor, cx)),
            Pane::Boot => body = body.child(self.boot_section(&vm, cx)),
            Pane::Sharing => body = body.child(self.shares_section(&vm, cx)),
            Pane::Display => body = body.child(self.display_section(&vm, cx)),
            Pane::Network => body = body.child(self.network_section(&vm, cx)),
            Pane::Drive => body = body.child(self.drive_section(&vm, cx)),
            Pane::Snapshots => body = body.child(self.snapshots_section(&vm, editor.original != editor.draft, cx)),
            Pane::Sound | Pane::Input => {}
        }
        body = body.children(self.integration_section(&vm, pane, cx));
        let note = match pane {
            Pane::Drive => "Resizing takes effect immediately and cannot be undone.",
            Pane::Snapshots if editor.original != editor.draft => {
                "Save or cancel your changes before restoring or taking a snapshot."
            }
            Pane::Snapshots => "Snapshot actions take effect immediately.",
            Pane::Network => "Network helper actions take effect immediately.",
            _ if vm.status.is_running() => "Changes apply the next time this VM starts.",
            _ => "",
        };
        let content = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded_r_xl()
            .bg(rgb(surface))
            .child(
                h_flex()
                    .h(px(50.))
                    .flex_shrink_0()
                    .justify_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(pane.item().0),
            )
            .children(self.banner.clone().map(|b| self.render_banner(b, cx)))
            .child(
                div()
                    .id(SharedString::from(format!("pane-{}", pane.item().0)))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(div().flex_1().min_w_0().text_xs().text_color(theme.muted_foreground).child(note))
                    .child(
                        Button::new("cancel-settings")
                            .small()
                            .w(px(80.))
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close_editor(false, window, cx))),
                    )
                    .child(
                        Button::new("save-settings")
                            .small()
                            .w(px(80.))
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| this.close_editor(true, window, cx))),
                    ),
            );
        Some(
            h_flex()
                .absolute()
                .inset_0()
                .occlude()
                .bg(black().opacity(0.48))
                .justify_center()
                // Leave the native window controls clear even at the minimum height.
                .px_5()
                .pt(px(44.))
                .pb_4()
                .child(
                    h_flex()
                        .size_full()
                        .max_w(px(844.))
                        .max_h(px(590.))
                        .rounded_xl()
                        .overflow_hidden()
                        .shadow_xl()
                        .border_1()
                        .border_color(theme.foreground.opacity(0.2))
                        .child(nav)
                        .child(content),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn section(title: &str, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement + use<> {
    v_flex().gap_2().child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title.to_owned())).child(
        v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(if cx.theme().is_dark() { rgb(0x2c2c2e) } else { rgb(0xffffff) })
            .children(rows.into_iter().enumerate().map(|(i, row)| {
                div().mx_3().when(i > 0, |d| d.border_t_1().border_color(cx.theme().border)).child(row)
            })),
    )
}

pub(super) fn setting_row(label: &str, hint: Option<String>, control: impl IntoElement, cx: &App) -> AnyElement {
    v_flex()
        .py_2p5()
        .gap_1()
        .child(
            h_flex()
                .gap_3()
                .child(div().flex_1().min_w_0().text_sm().child(label.to_owned()))
                .child(h_flex().text_sm().flex_shrink_0().child(control)),
        )
        .children(hint.map(|s| div().text_xs().text_color(cx.theme().muted_foreground).child(s)))
        .into_any_element()
}
