//! The VM and bottle lists on the left of the window.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::widgets::{app_icon, icon_tile, status_color, status_dot};
use super::{FerroApp, Page};
use crate::config::GuestOs;

impl FerroApp {
    pub fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let job_names: Vec<String> = self.jobs.iter().map(|j| j.name.clone()).collect();

        let vm_rows = self.vms.iter().filter(|vm| !job_names.contains(&vm.name)).map(|vm| {
            let name = vm.name.clone();
            let selected = self.page == Page::Vm(name.clone());
            let status = vm.status;
            self.sidebar_row(
                &name,
                FerroApp::os_icon(vm.config.os),
                status_color(status, cx),
                status.label().to_string(),
                selected,
                Page::Vm(name.clone()),
                cx,
            )
        });
        let mut rows: Vec<AnyElement> = vm_rows.collect();
        let job_rows = self.jobs.iter().map(|job| {
            let state = job.state.lock().unwrap().clone();
            let (color, label) = match (&state.error, state.progress) {
                (Some(_), _) => (theme.danger, "Install failed".to_string()),
                (None, Some(p)) => (theme.info, format!("Installing… {p:.0}%")),
                (None, None) => (theme.info, "Installing…".to_string()),
            };
            let selected = self.page == Page::Job(job.name.clone());
            let icon = FerroApp::os_icon(GuestOs::Macos);
            self.sidebar_row(&job.name, icon, color, label, selected, Page::Job(job.name.clone()), cx)
        });
        rows.extend(job_rows);

        let bottle_rows: Vec<AnyElement> = self
            .bottles
            .iter()
            .map(|b| {
                let selected = self.page == Page::Bottle(b.name.clone());
                let status = b.status();
                let label = if b.running.is_some() { "Running" } else { "Ready" };
                let icon = FerroApp::os_icon(GuestOs::Windows);
                self.sidebar_row(
                    &b.name,
                    icon,
                    status_color(status, cx),
                    label.into(),
                    selected,
                    Page::Bottle(b.name.clone()),
                    cx,
                )
            })
            .collect();
        let heading = |text: &'static str| {
            div()
                .px_2()
                .pt_3()
                .pb_2()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let none = || div().px_2().py_1().text_sm().text_color(theme.muted_foreground);

        v_flex()
            .w(px(250.))
            .h_full()
            .flex_shrink_0()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                // Leaves room for the traffic lights in the transparent title bar.
                h_flex()
                    .h(px(58.))
                    .pl(px(88.))
                    .pr_3()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(app_icon(22.))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("Ferro")),
                    )
                    .child(
                        Button::new("sidebar-new")
                            .icon(IconName::Plus)
                            .ghost()
                            .small()
                            .tooltip("New Virtual Machine (⌘N)")
                            .on_click(cx.listener(|this, _, window, cx| this.open_new(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("vm-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .gap_0p5()
                    .child(heading("Virtual Machines"))
                    .children(rows)
                    .when(self.vms.is_empty() && self.jobs.is_empty(), |d| {
                        d.child(none().child("No virtual machines yet"))
                    })
                    .child(
                        h_flex().mt_4().justify_between().child(heading("Windows Apps")).child(
                            Button::new("sidebar-new-bottle")
                                .icon(IconName::Plus)
                                .ghost()
                                .xsmall()
                                .tooltip("Run Windows Apps (⇧⌘N)")
                                .on_click(cx.listener(|this, _, window, cx| this.open_new_bottle(None, window, cx))),
                        ),
                    )
                    .when(bottle_rows.is_empty(), |d| d.child(none().child("Drop an .exe to get started")))
                    .children(bottle_rows),
            )
            .child(
                div()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child("This Mac"),
                            )
                            .child(div().text_xs().text_color(theme.muted_foreground).child(FerroApp::host_summary())),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn sidebar_row(
        &self,
        name: &str,
        icon: Icon,
        dot: Hsla,
        status: String,
        selected: bool,
        page: Page,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        // A VM and a bottle may share a name, but not an element id.
        let id = match &page {
            Page::Bottle(_) => format!("bottle-row-{name}"),
            _ => format!("row-{name}"),
        };
        h_flex()
            .id(SharedString::from(id))
            .px_2()
            .py_2()
            .gap_2p5()
            .rounded_lg()
            .cursor_pointer()
            .when(selected, |d| d.bg(theme.sidebar_primary).text_color(theme.sidebar_primary_foreground))
            .when(!selected, |d| d.hover(|s| s.bg(theme.sidebar_accent)))
            .child(icon_tile(icon, 40., cx))
            .child(
                v_flex()
                    .min_w_0()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(name.to_string()))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(status_dot(if selected {
                                theme.sidebar_primary_foreground.opacity(0.8)
                            } else {
                                dot
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if selected {
                                        theme.sidebar_primary_foreground.opacity(0.95)
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(status),
                            ),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.select(page.clone(), cx)))
            .into_any_element()
    }
}
