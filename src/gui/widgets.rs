//! Small building blocks shared by the app's pages.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Banner, FerroApp};
use crate::manager::Status;
use crate::update::Release;

/// A titled group of setting rows, drawn as a card.
pub fn section(title: &str, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement + use<> {
    let count = rows.len();
    v_flex()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().muted_foreground)
                .child(title.to_uppercase()),
        )
        .child(v_flex().rounded_lg().border_1().border_color(cx.theme().border).bg(cx.theme().group_box).children(
            rows.into_iter().enumerate().map(move |(i, row)| {
                div().when(i + 1 < count, |d| d.border_b_1().border_color(cx.theme().border)).child(row)
            }),
        ))
}

/// One row in a section: a label (and optional hint) on the left, a control on the right.
pub fn setting_row(label: &str, hint: Option<String>, control: impl IntoElement, cx: &App) -> AnyElement {
    h_flex()
        .px_4()
        .py_2p5()
        .gap_4()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_sm().child(label.to_string()))
                .children(hint.map(|h| div().text_xs().text_color(cx.theme().muted_foreground).child(h))),
        )
        .child(h_flex().flex_shrink_0().gap_2().child(control))
        .into_any_element()
}

/// `−  value  +` control. `on_change` receives the new value.
#[allow(clippy::too_many_arguments)]
pub fn stepper(
    id: &str,
    value: u64,
    min: u64,
    max: u64,
    step: u64,
    label: String,
    disabled: bool,
    cx: &mut Context<FerroApp>,
    on_change: impl Fn(&mut FerroApp, u64, &mut Context<FerroApp>) + 'static,
) -> AnyElement {
    let on_change = std::rc::Rc::new(on_change);
    let dec = on_change.clone();
    h_flex()
        .gap_1()
        .child(
            Button::new(SharedString::from(format!("{id}-dec")))
                .icon(IconName::Minus)
                .small()
                .ghost()
                .disabled(disabled || value <= min)
                .on_click(cx.listener(move |this, _, _, cx| dec(this, value.saturating_sub(step).max(min), cx))),
        )
        .child(div().min_w(px(64.)).text_center().text_sm().font_weight(FontWeight::MEDIUM).child(label))
        .child(
            Button::new(SharedString::from(format!("{id}-inc")))
                .icon(IconName::Plus)
                .small()
                .ghost()
                .disabled(disabled || value >= max)
                .on_click(cx.listener(move |this, _, _, cx| on_change(this, (value + step).min(max), cx))),
        )
        .into_any_element()
}

pub fn status_color(status: Status, cx: &App) -> Hsla {
    match status {
        Status::Running(_) => cx.theme().success,
        Status::Suspended => cx.theme().warning,
        Status::Incomplete => cx.theme().danger,
        Status::Stopped => cx.theme().muted_foreground.opacity(0.6),
    }
}

pub fn status_dot(color: Hsla) -> impl IntoElement + use<> {
    div().size(px(7.)).flex_shrink_0().rounded_full().bg(color)
}

/// A rounded tile holding an icon, used for the OS badge.
pub fn icon_tile(icon: IconName, size: f32, cx: &App) -> impl IntoElement + use<> {
    div()
        .size(px(size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_lg()
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(cx.theme().border)
        .child(Icon::new(icon).size(px(size * 0.5)).text_color(cx.theme().foreground))
}

impl FerroApp {
    pub fn render_banner(&self, banner: Banner, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let color = if banner.error { cx.theme().danger } else { cx.theme().success };
        h_flex()
            .mx_6()
            .mt_4()
            .px_4()
            .py_2()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(color.opacity(0.4))
            .bg(color.opacity(0.1))
            .child(
                Icon::new(if banner.error { IconName::CircleAlert } else { IconName::CircleCheck })
                    .flex_shrink_0()
                    .text_color(color),
            )
            // min_w_0 lets long messages wrap instead of running off the window.
            .child(div().flex_1().min_w_0().text_sm().child(banner.text))
            .child(Button::new("dismiss-banner").icon(IconName::Close).ghost().xsmall().on_click(cx.listener(
                |this, _, _, cx| {
                    this.banner = None;
                    cx.notify();
                },
            )))
    }

    /// A notice that a newer Ferro is out, offering to install it (or, when this copy can't
    /// replace itself, linking to the release page).
    pub fn render_release(&self, release: Release, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let color = cx.theme().primary;
        let (updating, self_update) = (self.updating, FerroApp::can_self_update());
        h_flex()
            .mx_6()
            .mt_4()
            .px_4()
            .py_2()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(color.opacity(0.4))
            .bg(color.opacity(0.1))
            .child(Icon::new(IconName::ArrowDown).flex_shrink_0().text_color(color))
            .child(div().flex_1().min_w_0().text_sm().child(if updating {
                format!("Updating to Ferro {}… Ferro restarts when it's done.", release.version())
            } else {
                format!("Ferro {} is available. You have {}.", release.version(), env!("CARGO_PKG_VERSION"))
            }))
            .child(
                Button::new("open-release")
                    .small()
                    .when(self_update, |b| b.ghost())
                    .when(!self_update, |b| b.primary())
                    .label("Release Notes")
                    .on_click(cx.listener(|this, _, _, _| this.open_release())),
            )
            .when(self_update, |row| {
                row.child(
                    Button::new("install-update")
                        .small()
                        .primary()
                        .label(if updating { "Updating…" } else { "Update Now" })
                        .disabled(updating)
                        .on_click(cx.listener(|this, _, window, cx| this.install_update(window, cx))),
                )
            })
            .when(!updating, |row| {
                row.child(
                    Button::new("dismiss-release")
                        .icon(IconName::Close)
                        .ghost()
                        .xsmall()
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_release(cx))),
                )
            })
    }

    pub fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Icon::new(IconName::Inbox).size(px(44.)).text_color(cx.theme().muted_foreground))
            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("No virtual machines yet"))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("Create one from a Linux installer ISO or a macOS restore image."),
            )
            .child(
                Button::new("empty-new")
                    .primary()
                    .icon(IconName::Plus)
                    .label("New Virtual Machine")
                    .on_click(cx.listener(|this, _, window, cx| this.open_new(window, cx))),
            )
    }

    pub fn render_job(&self, name: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let Some(job) = self.jobs.iter().find(|j| j.name == name) else {
            return div().into_any_element();
        };
        let state = job.state.lock().unwrap().clone();
        let name = name.to_string();
        let failed = state.error.is_some();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .px_12()
            .child(icon_tile(IconName::Frame, 64., cx))
            .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(format!("Installing macOS on {name}")))
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(if failed {
                "Installation failed".to_string()
            } else {
                state.phase.clone()
            }))
            .when(!failed, |d| {
                d.child(
                    v_flex()
                        .w(px(420.))
                        .gap_1()
                        .child(Progress::new("install-progress").value(state.progress.unwrap_or(0.)))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(state.progress.map(|p| format!("{p:.1}%")).unwrap_or_else(|| "Working…".into())),
                        ),
                )
            })
            .children(state.error.map(|e| div().max_w(px(560.)).text_sm().text_color(cx.theme().danger).child(e)))
            .child(
                Button::new("cancel-job")
                    .label(if failed { "Dismiss" } else { "Cancel Installation" })
                    .when(!failed, |b| b.danger())
                    .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(&name, cx))),
            )
            .into_any_element()
    }
}
