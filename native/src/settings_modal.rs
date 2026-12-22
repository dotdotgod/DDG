use super::*;

mod search;

const SETTINGS_MODAL_WIDTH: f32 = 860.;
const SETTINGS_MODAL_HEIGHT: f32 = 600.;
const SETTINGS_RAIL_WIDTH: f32 = 164.;
const SETTINGS_HEADER_HEIGHT: f32 = 42.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    Agents,
    Machines,
    Notifications,
    Browser,
    Plugins,
    Recovery,
    Version,
}

impl SettingsTab {
    fn title(self) -> &'static str {
        match self {
            Self::Agents => "Agents",
            Self::Machines => "Devices",
            Self::Notifications => "Notifications",
            Self::Browser => "Browser",
            Self::Plugins => "Plugins",
            Self::Recovery => "Recovery",
            Self::Version => "Version Info",
        }
    }
}

pub struct SettingsModal {
    pub tab: SettingsTab,
    pub(crate) close_pending: bool,
    pub agent: Option<AgentSettingsModal>,
    pub version: UpdateModal,
    pub cloud: crate::cloud_settings::Panel,
    pub(crate) browser: Option<crate::browser_settings::Panel>,
    pub(crate) search: Option<search::Search>,
}

impl SettingsModal {
    pub fn new(tab: SettingsTab) -> Self {
        Self {
            tab,
            close_pending: false,
            agent: None,
            version: UpdateModal::default(),
            cloud: crate::cloud_settings::Panel::default(),
            browser: None,
            search: None,
        }
    }
}

impl Desktop {
    pub(crate) fn open_settings_modal(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_navigate_settings() || !self.settings_tab_visible(tab) {
            return false;
        }
        if self.settings_modal().is_some() {
            if self.settings_modal().unwrap().search.is_none() {
                self.settings_modal_mut().unwrap().search = Some(search::Search::new(cx));
            }
            return self.navigate_settings_tab(tab, window, cx);
        }
        self.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(SettingsModal {
            search: Some(search::Search::new(cx)),
            ..SettingsModal::new(tab)
        })));
        if tab == SettingsTab::Agents {
            self.ensure_agent_settings_loaded();
        } else if tab == SettingsTab::Notifications {
            self.refresh_os_permission();
        } else if tab == SettingsTab::Browser {
            self.settings_modal_mut().unwrap().browser = Some(crate::browser_settings::Panel::load());
        }
        if tab == SettingsTab::Machines && !cfg!(test) {
            self.cloud_action(crate::cloud_settings::Action::Refresh, cx);
        }
        self.focus.focus(window);
        cx.notify();
        true
    }

    fn can_navigate_settings(&self) -> bool {
        !self.settings_modal().is_some_and(|s| s.close_pending)
    }

    fn settings_tab_visible(&self, tab: SettingsTab) -> bool {
        tab != SettingsTab::Recovery || self.recovery_settings_visible()
    }

    fn navigate_settings_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.settings_modal().is_none() || !self.can_navigate_settings() || !self.settings_tab_visible(tab) {
            return false;
        }
        let previous = self.settings_modal().unwrap().tab;
        self.switch_settings_tab(tab);
        if previous != tab && tab == SettingsTab::Machines && !cfg!(test) {
            self.cloud_action(crate::cloud_settings::Action::Refresh, cx);
        }
        self.focus.focus(window);
        cx.notify();
        true
    }

    pub(super) fn switch_settings_tab(&mut self, next: SettingsTab) {
        if !self.can_navigate_settings() || !self.settings_tab_visible(next) {
            return;
        }
        let Some(settings) = self.settings_modal_mut().filter(|s| s.tab != next)
        else {
            return;
        };
        if let Some(agent) = &mut settings.agent {
            agent.confirm = None;
        }
        settings.version.cancel_confirmation();
        settings.cloud.cancel();
        if settings.tab == SettingsTab::Browser
            && let Some(browser) = &mut settings.browser
            && !browser.leave_with_draft()
        {
            settings.browser = None;
        }
        if next == SettingsTab::Browser {
            settings.browser.get_or_insert_with(crate::browser_settings::Panel::load);
        }
        settings.tab = next;
        self.reset_plugin_settings();
        self.preset_control = None;
        if next == SettingsTab::Agents {
            self.ensure_agent_settings_loaded();
        } else if next == SettingsTab::Notifications {
            self.refresh_os_permission();
        }
    }

    fn ensure_agent_settings_loaded(&mut self) {
        if self.settings_modal().is_none_or(|s| s.agent.is_some()) {
            return;
        }
        #[cfg(not(test))]
        let path = AgentsConfig::default_path().ok();
        #[cfg(test)]
        let path = self.test_agents_path.clone();
        if let Some(path) = path {
            self.settings_modal_mut().unwrap().agent = Some(AgentSettingsModal::load(path));
            self.request_preset_detection(self.active_host_id.clone());
        } else {
            self.notice = Some("Could not open the agents.json settings path".into());
        }
    }

    pub(crate) fn close_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_modal().is_none_or(|s| s.close_pending)
        {
            return;
        }
        if self.any_agent_modal().is_some_and(AgentSettingsModal::is_dirty) {
            self.settings_modal_mut().unwrap().close_pending = true;
            self.focus.focus(window);
            cx.notify();
            return;
        }
        self.finish_close_settings(window, cx);
    }

    fn finish_close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_modal().is_none()
        {
            return;
        }
        self.active_overlay = None;
        self.reset_plugin_settings();
        self.preset_control = None;
        self.preset_connection = None;
        self.focus.focus(window);
        cx.notify();
    }

    pub(crate) fn update_status_dot(&self, id: &'static str) -> Option<Stateful<Div>> {
        let width = self.scale.current.px(120.);
        self.update_badge_status().map(|(label, color)| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_none()
                .size(px(self.scale.current.px(5.)))
                .rounded_full()
                .bg(rgb(color))
                .tooltip(move |_, cx| cx.new(|_| AgentTooltip(label.into(), width)).into())
        })
    }

    pub(crate) fn settings_modal_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let settings = self.settings_modal()?;
        let scale = self.scale.current;
        let body = if settings.close_pending {
            self.settings_close_prompt(cx).into_any_element()
        } else {
            self.settings_shell(settings, cx).into_any_element()
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .bg(rgba(0x00000088))
                .p_1p5()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .debug_selector(|| "settings-modal-panel".into())
                        .w(px(scale.px(SETTINGS_MODAL_WIDTH)))
                        .h(px(scale.px(SETTINGS_MODAL_HEIGHT)))
                        .max_w_full()
                        .max_h_full()
                        .flex()
                        .overflow_hidden()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(0x424851))
                        .bg(rgb(0x202328))
                        .text_sm()
                        .child(body),
                ),
        )
    }

    fn settings_shell(&self, settings: &SettingsModal, cx: &mut Context<Self>) -> Div {
        let scale = self.scale.current;
        let can_navigate = self.can_navigate_settings();
        let search = settings.search.as_ref().filter(|_| can_navigate);
        let searching = search.is_some_and(|search| search.has_query(cx));
        let header = || {
            div()
                .h(px(scale.px(SETTINGS_HEADER_HEIGHT)))
                .flex_none()
                .flex()
                .items_center()
                .gap_1p5()
                .border_b_1()
                .border_color(rgb(0x323740))
        };
        let rail = div()
            .debug_selector(|| "settings-side-rail".into())
            .flex()
            .flex_col()
            .flex_none()
            .w(px(scale.px(SETTINGS_RAIL_WIDTH)))
            .max_w(relative(0.35))
            .min_h_0()
            .bg(rgb(0x1b1e23))
            .border_r_1()
            .border_color(rgb(0x323740))
            .child(
                header()
                    .debug_selector(|| "settings-rail-header".into())
                    .px_3()
                    .child(icon(Icon::Settings, scale.px(13.), rgb(0xb6bbc1)))
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Settings"),
                    ),
            )
            .children(search.map(|search| self.settings_search_field(search, cx)))
            .child(
                div()
                    .id(if searching { "settings-search-scroll" } else { "settings-side-rail" })
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_2()
                    .when(searching, |rail| rail.child(self.settings_search_results(search.unwrap(), cx)))
                    .when(!searching, |rail| rail.children(
                        [
                            (
                                "General",
                                &[
                                    (SettingsTab::Agents, "settings-tab-agents", Icon::Terminal),
                                    (SettingsTab::Machines, "settings-tab-machines", Icon::Server),
                                    (
                                        SettingsTab::Notifications,
                                        "settings-tab-notifications",
                                        Icon::Bell,
                                    ),
                                ][..],
                            ),
                            (
                                "Extensions",
                                &[
                                    (SettingsTab::Browser, "settings-tab-browser", Icon::Browser),
                                    (SettingsTab::Plugins, "settings-tab-plugins", Icon::Terminal),
                                ][..],
                            ),
                            (
                                "System",
                                &[
                                    (
                                        SettingsTab::Recovery,
                                        "settings-tab-recovery",
                                        Icon::Refresh,
                                    ),
                                    (SettingsTab::Version, "settings-tab-version", Icon::Settings),
                                ][..],
                            ),
                        ]
                        .into_iter()
                        .map(|(group, tabs)| {
                            div()
                                .flex()
                                .flex_col()
                                .flex_none()
                                .gap_0p5()
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .truncate()
                                        .text_xs()
                                        .text_color(rgb(0xb6bbc1))
                                        .child(group),
                                )
                                .children(
                                    tabs.iter()
                                        .copied()
                                        .filter(|(tab, _, _)| self.settings_tab_visible(*tab))
                                        .map(|(tab, id, glyph)| {
                                            let selected = settings.tab == tab;
                                            Self::action_button_with_style(
                                                cx,
                                                id,
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(icon(
                                                        glyph,
                                                        scale.px(12.),
                                                        rgb(if selected {
                                                            0xdef0ff
                                                        } else {
                                                            0xb6bbc1
                                                        }),
                                                    ))
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .child(tab.title()),
                                                    )
                                                    .children(
                                                        (tab == SettingsTab::Version)
                                                            .then(|| {
                                                                self.update_status_dot(
                                                                    "settings-version-update-dot",
                                                                )
                                                            })
                                                            .flatten(),
                                                    ),
                                                can_navigate,
                                                |button| {
                                                    button
                                                        .debug_selector(move || id.into())
                                                        .px_2()
                                                        .py_1()
                                                        .text_sm()
                                                        .when(can_navigate, |b| {
                                                            b.hover(|s| s.bg(rgb(0x394354)))
                                                        })
                                                        .when(selected, |b| {
                                                            b.bg(rgb(0x30456b))
                                                                .text_color(rgb(0xdef0ff))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                        })
                                                        .when(!can_navigate && !selected, |b| {
                                                            b.text_color(rgb(0xb6bbc1))
                                                        })
                                                },
                                                move |this, window, cx| {
                                                    this.navigate_settings_tab(tab, window, cx);
                                                },
                                            )
                                        }),
                                )
                        }),
                    )),
            );
        let page_header = header()
            .debug_selector(|| "settings-page-header".into())
            .justify_between()
            .px_3()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(settings.tab.title()),
            )
            .when(can_navigate, |header| {
                header.child(Self::action_button_with_style(
                    cx,
                    "settings-close",
                    icon(Icon::X, scale.px(12.), rgb(0xdbe0e6)),
                    true,
                    |button| {
                        button
                            .debug_selector(|| "settings-close".into())
                            .flex_none()
                            .size(px(scale.px(26.)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(rgb(0x394354)))
                            .tooltip(move |_, cx| {
                                cx.new(|_| AgentTooltip("Close Settings".into(), scale.px(120.)))
                                    .into()
                            })
                    },
                    |this, window, cx| this.close_settings_modal(window, cx),
                ))
            });
        let pane = div()
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                if this.settings_search_owns_input(window, cx) {
                    this.focus.focus(window);
                    cx.notify();
                }
            }))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_3();
        let pane = match settings.tab {
            SettingsTab::Agents => pane.child(match self.active_agent_modal() {
                Some(agent) => self.agent_settings_body(agent, cx),
                None => div()
                    .child("Could not open the agents.json settings path")
                    .child(Self::action_button(
                        cx,
                        "settings-agent-retry",
                        "Retry",
                        |this, _, _| {
                            this.ensure_agent_settings_loaded();
                        },
                    )),
            }),
            SettingsTab::Machines => pane.child(self.settings_machines_body(cx)),
            SettingsTab::Notifications => pane.child(
                crate::notifications::settings_notification_body(self, cx).flex_1().min_w_0().pr_1(),
            ),
            SettingsTab::Browser => pane.children(
                settings
                    .browser
                    .as_ref()
                    .map(|panel| self.open_browser_settings_panel(panel, cx)),
            ),
            SettingsTab::Plugins => pane.child(self.plugin_settings_view(cx).pr_1()),
            SettingsTab::Recovery => pane.child(self.recovery_settings(cx).flex_1().min_h_0().min_w_0().pr_1()),
            SettingsTab::Version => {
                let (body, confirmation) =
                    crate::update::version_info_body(self, &settings.version, cx);
                pane.child(body.flex_1().min_w_0().pr_1()).children(confirmation)
            }
        };
        div().flex().flex_1().min_w_0().min_h_0().child(rail).child(
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .child(page_header)
                .child(pane),
        )
    }

    fn settings_close_prompt(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let button = |cx: &mut Context<Self>,
                      id: &'static str,
                      label: &'static str,
                      primary: bool,
                      action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            Self::action_button_with_style(
                cx,
                id,
                label,
                true,
                |button| {
                    let button = button
                        .debug_selector(move || id.into())
                        .px_2()
                        .py_1()
                        .text_sm();
                    if primary {
                        Self::primary_action(button.bg(rgb(0x283449)), true)
                    } else {
                        button.hover(|s| s.bg(rgb(0x394354)))
                    }
                },
                action,
            )
        };
        div()
            .id("settings-close-prompt")
            .debug_selector(|| "settings-close-prompt".into())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .w(px(self.scale.current.px(376.)))
                    .max_w_full()
                    .my_auto()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Save agent changes before closing?"),
                    )
                    .child(
                        div()
                            .text_color(rgb(0xb6bbc1))
                            .child("Discarding will lose your unsaved agent settings."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .pt_2()
                            .child(button(
                                cx,
                                "settings-close-cancel",
                                "Cancel",
                                false,
                                |this, _, _| {
                                    if let Some(settings) = this.settings_modal_mut() {
                                        settings.close_pending = false;
                                    }
                                },
                            ))
                            .child(button(
                                cx,
                                "settings-close-discard",
                                "Discard",
                                false,
                                Self::finish_close_settings,
                            ))
                            .child(button(
                                cx,
                                "settings-close-save",
                                "Save",
                                true,
                                Self::save_then_close_settings,
                            )),
                    ),
            )
    }

    fn save_then_close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = self.settings_modal_mut().filter(|s| s.close_pending) else {
            return;
        };
        settings.close_pending = false;
        self.switch_settings_tab(SettingsTab::Agents);
        self.save_agent_settings(false);
        if self
            .active_agent_modal()
            .is_some_and(|agent| agent.saved_hint)
        {
            self.finish_close_settings(window, cx);
        }
    }

    fn settings_machines_body(&self, cx: &mut Context<Self>) -> Div {
        let layout = div().flex_1().min_h_0().flex().flex_col().gap_2();
        let title = |label| div().font_weight(FontWeight::SEMIBOLD).child(label);
        layout.child(title("Devices"))
            .child(
                div()
                    .id("settings-machine-list")
                    .debug_selector(|| "settings-machine-list".into())
                    .min_h_0()
                    .flex_1()
                    .pr_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(title(LOCAL_DEVICE_LABEL))
                    .child(self.cloud_panel(cx))
                    .child(self.mesh_local_panel(cx))
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{SETTINGS_MODAL_HEIGHT, SETTINGS_MODAL_WIDTH, SettingsTab};
    use crate::tests::headless::{click_settings_control, desktop, desktop_with_prefs};
    use crate::UiScale;
    use gpui::{TestAppContext, px, size};

    #[gpui::test]
    fn settings_shell_clamps_and_keeps_machine_list_scrollable(cx: &mut TestAppContext) {
        let scale = UiScale::from_percent(150);
        let (view, cx) = desktop_with_prefs(cx, scale.into());
        for (width, height) in [(1550., 1100.), (540., 360.)] {
            cx.simulate_resize(size(px(width), px(height)));
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    assert!(d.open_settings_modal(SettingsTab::Machines, window, cx));
                })
            });
            cx.run_until_parked();
            let panel = cx.debug_bounds("settings-modal-panel").unwrap();
            let rail = cx.debug_bounds("settings-rail-header").unwrap();
            let page = cx.debug_bounds("settings-page-header").unwrap();
            let close = cx.debug_bounds("settings-close").unwrap();
            let list = cx.debug_bounds("settings-machine-list").unwrap();
            assert!(panel.left() > px(0.) && panel.top() > px(0.));
            assert!(panel.right() < px(width) && panel.bottom() < px(height));
            if width > scale.px(SETTINGS_MODAL_WIDTH) {
                assert_eq!(
                    panel.size,
                    size(
                        px(scale.px(SETTINGS_MODAL_WIDTH)),
                        px(scale.px(SETTINGS_MODAL_HEIGHT))
                    )
                );
            }
            assert_eq!(rail.top(), page.top());
            assert!(rail.right() <= page.left());
            assert!(page.left() <= close.left() && close.right() < page.right());
            assert!(page.bottom() < list.top() && list.bottom() <= panel.bottom());
        }
    }

    #[gpui::test]
    fn settings_notification_destination_cannot_bypass_hidden_draft_prompt(
        cx: &mut TestAppContext,
    ) {
        use crate::notifications::{NotificationHost, NotificationTarget};
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.test_agents_path = Some(dir.path().join("agents.json"));
                assert!(d.open_settings_modal(SettingsTab::Agents, window, cx));
                d.active_agent_modal_mut().unwrap().add();
                d.switch_settings_tab(SettingsTab::Machines);
                let room = d.active_room_id.clone().unwrap();
                let target = NotificationTarget {
                    host_id: "local".into(),
                    host_identity: "local".into(),
                    tab_id: "ses_00000000000000000000000002".into(),
                    run_generation: 1,
                };
                let previous_tab = d.room().unwrap().focused_tab().unwrap().id.clone();
                d.open_notification_destination(&target, room, false, window, cx);
                assert_eq!(d.room().unwrap().focused_tab().unwrap().id, previous_tab);
                assert!(d.settings_modal().unwrap().close_pending);
                assert!(d.focus.is_focused(window));
                assert!(!d.open_update_modal(window, cx));
            })
        });
        cx.run_until_parked();
        let prompt = cx.debug_bounds("settings-close-prompt").unwrap();
        for id in [
            "settings-close-cancel",
            "settings-close-discard",
            "settings-close-save",
        ] {
            assert!(prompt.contains(&cx.debug_bounds(id).unwrap().center()));
        }
        click_settings_control(cx, "settings-close-cancel");
        cx.update(|_, app| {
            let d = view.read(app);
            let settings = d.settings_modal().unwrap();
            assert!(!settings.close_pending);
            assert_eq!(settings.tab, SettingsTab::Machines);
            assert!(d.any_agent_modal().unwrap().is_dirty());
        });
    }
}
