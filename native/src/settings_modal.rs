use super::*;

pub const SETTINGS_MODAL_WIDTH: f32 = 680.;
pub const SETTINGS_MODAL_HEIGHT: f32 = 520.;
pub const SETTINGS_RAIL_WIDTH: f32 = 140.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    Agents,
    Machines,
    Notifications,
    Plugins,
    Recovery,
    Version,
}

pub struct SettingsModal {
    pub tab: SettingsTab,
    pub agent: Option<AgentSettingsModal>,
    pub machine_form: Option<MachineModal>,
    pub version: UpdateModal,
}

impl SettingsModal {
    pub fn new(tab: SettingsTab) -> Self {
        Self {
            tab,
            agent: None,
            machine_form: None,
            version: UpdateModal::default(),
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
        if self
            .any_machine_modal()
            .is_some_and(MachineModal::is_installing)
        {
            return false;
        }
        if self.settings_modal().is_some() {
            self.switch_settings_tab(tab);
        } else {
            self.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(SettingsModal::new(
                tab,
            ))));
            if tab == SettingsTab::Agents {
                self.ensure_agent_settings_loaded();
            } else if tab == SettingsTab::Notifications {
                self.refresh_os_permission();
            }
        }
        self.focus.focus(window);
        cx.notify();
        true
    }

    pub(super) fn switch_settings_tab(&mut self, next: SettingsTab) {
        if self
            .any_machine_modal()
            .is_some_and(MachineModal::is_installing)
        {
            return;
        }
        let Some(settings) = self.settings_modal_mut().filter(|s| s.tab != next) else {
            return;
        };
        if let Some(agent) = &mut settings.agent {
            agent.confirm = None;
        }
        settings.version.cancel_confirmation();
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
        if self.settings_modal().is_none()
            || self
                .any_machine_modal()
                .is_some_and(MachineModal::is_installing)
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
        let width = self.ui_scale.px(120.);
        self.update_badge_status().map(|(label, color)| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_none()
                .size(px(self.ui_scale.px(5.)))
                .rounded_full()
                .bg(rgb(color))
                .tooltip(move |_, cx| cx.new(|_| AgentTooltip(label.into(), width)).into())
        })
    }

    pub(crate) fn settings_modal_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let settings = self.settings_modal()?;
        let scale = self.ui_scale;
        let can_navigate = !self
            .any_machine_modal()
            .is_some_and(MachineModal::is_installing);
        let rail = div()
            .id("settings-side-rail")
            .overflow_y_scroll()
            .debug_selector(|| "settings-side-rail".into())
            .flex()
            .flex_col()
            .flex_none()
            .w(px(scale.px(SETTINGS_RAIL_WIDTH)))
            .max_w(relative(0.45))
            .min_h_0()
            .bg(rgb(0x1b1e23))
            .border_r_1()
            .border_color(rgb(0x323740))
            .p_1()
            .gap_1()
            .children(
                [
                    (
                        SettingsTab::Agents,
                        "settings-tab-agents",
                        Icon::Terminal,
                        "Agent Settings",
                    ),
                    (
                        SettingsTab::Machines,
                        "settings-tab-machines",
                        Icon::Server,
                        "Machine Settings",
                    ),
                    (
                        SettingsTab::Notifications,
                        "settings-tab-notifications",
                        Icon::Bell,
                        "Notifications",
                    ),
                    (SettingsTab::Plugins, "settings-tab-plugins", Icon::Terminal, "Plugins"),
                    (SettingsTab::Recovery, "settings-tab-recovery", Icon::Settings, "Recovery"),
                    (
                        SettingsTab::Version,
                        "settings-tab-version",
                        Icon::Settings,
                        "Version Info",
                    ),
                ]
                .into_iter().filter(|(tab, _, _, _)| *tab != SettingsTab::Recovery || self.recovery_settings_visible())
                .map(|(tab, id, glyph, label)| {
                    Self::action_button_with_style(
                        cx,
                        id,
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(icon(glyph, scale.px(11.), rgb(0xdddddd)))
                            .child(div().min_w_0().child(label))
                            .children(
                                (tab == SettingsTab::Version)
                                    .then(|| self.update_status_dot("settings-version-update-dot"))
                                    .flatten(),
                            ),
                        can_navigate,
                        |button| {
                            button
                                .debug_selector(move || id.into())
                                .when(can_navigate, |b| b.hover(|s| s.bg(rgb(0x394354))))
                                .when(settings.tab == tab, |b| {
                                    b.bg(rgb(0x30456b))
                                        .text_color(rgb(0xdef0ff))
                                        .font_weight(FontWeight::SEMIBOLD)
                                })
                        },
                        move |this, _, _| this.switch_settings_tab(tab),
                    )
                }),
            )
            .child(
                div()
                    .mt_auto()
                    .px_1()
                    .text_color(rgb(0xb6bbc1))
                    .child(format!("v{}", self.update.current_version)),
            );
        let pane = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_2();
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
            SettingsTab::Notifications => pane.child(self.settings_notification_body(cx)),
            SettingsTab::Plugins => pane.child(self.plugin_settings_view(cx)),
            SettingsTab::Recovery => pane.child(self.recovery_settings(cx)),
            SettingsTab::Version => {
                let (body, confirmation) = self.version_info_body(&settings.version, cx);
                pane.child(body).children(confirmation)
            }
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
                        .flex_col()
                        .overflow_hidden()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(0x424851))
                        .bg(rgb(0x202328))
                        .text_sm()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_2()
                                .p_2()
                                .border_b_1()
                                .border_color(rgb(0x323740))
                                .child(icon(Icon::Settings, scale.px(13.), rgb(0xdddddd)))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                                .when(can_navigate, |header| {
                                    header.child(Self::action_button_with_style(
                                        cx,
                                        "settings-close",
                                        "Close ×",
                                        true,
                                        |button| {
                                            button
                                                .ml_auto()
                                                .debug_selector(|| "settings-close".into())
                                                .hover(|s| s.bg(rgb(0x394354)))
                                        },
                                        |this, window, cx| this.close_settings_modal(window, cx),
                                    ))
                                }),
                        )
                        .child(div().flex().flex_1().min_h_0().child(rail).child(pane)),
                ),
        )
    }

    fn settings_notification_body(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let prefs = self.ui_prefs.notifications;
        let (state_label, state_color) = match self.os_permission_state {
            OsPermissionState::Checking => ("Checking…", 0xc6cbd2),
            OsPermissionState::NotDetermined => ("Permission not requested", 0xf2ca80),
            OsPermissionState::Denied => ("Disabled in macOS", 0xff9292),
            OsPermissionState::Allowed => ("Allowed", 0x8ad3a6),
            OsPermissionState::UnavailableUnbundled => {
                ("Requires packaged DDG.app", 0xc6cbd2)
            }
            OsPermissionState::UnavailableSystem => ("Notification Center unavailable", 0xf2ca80),
            OsPermissionState::UnsupportedPlatform => ("Not supported on this platform", 0xc6cbd2),
        };
        let status_action = match self.os_permission_state {
            OsPermissionState::NotDetermined
                if prefs.background_os && !self.os_permission_requested =>
            {
                Some(("Request Permission", false))
            }
            OsPermissionState::Denied => Some(("Open System Settings", true)),
            _ => None,
        };
        let row = |cx: &mut Context<Self>,
                   id: &'static str,
                   title: &'static str,
                   body: &'static str,
                   enabled: bool,
                   setter: fn(&mut NotificationPrefs, bool)| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pb_2()
                .border_b_1()
                .border_color(rgb(0x323740))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_xs().text_color(rgb(0xc6cbd2)).child(body))
                .child(div().flex().gap_1().children([true, false].map(|value| {
                    let selected = enabled == value;
                    Self::action_button_with_style(
                        cx,
                        (id, usize::from(value)),
                        if value { "On" } else { "Off" },
                        !selected,
                        |button| {
                            Self::segmented_choice(button, selected, true, 0x394354)
                                .when(!selected, |button| button.debug_selector(move || id.into()))
                        },
                        move |this, _, _| {
                            this.update_notification_prefs(
                                id == "settings-notif-os-toggle" && value,
                                |prefs| setter(prefs, value),
                            );
                        },
                    )
                })))
        };
        let alert_sound = if self.alert_sound_sink.supported() {
            "Play the system alert sound with notifications."
        } else {
            "In-app alert sound is not supported on this platform."
        };
        div()
            .id("settings-notifications-body")
            .overflow_y_scroll()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Notifications"),
            )
            .child(row(
                cx,
                "settings-notif-os-toggle",
                "macOS Local Notifications",
                "Send Notification Center alerts when the DDG window is inactive.",
                prefs.background_os,
                |p, value| p.background_os = value,
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .debug_selector(|| "settings-notif-os-status".into())
                            .text_xs()
                            .text_color(rgb(state_color))
                            .child(state_label),
                    )
                    .children(status_action.map(|(label, open_settings)| {
                        Self::action_button_with_style(
                            cx,
                            "settings-notif-permission-action",
                            label,
                            true,
                            |button| {
                                button
                                    .debug_selector(|| "settings-notif-permission-action".into())
                                    .hover(|style| style.bg(rgb(0x394354)))
                            },
                            move |this, _, _| {
                                if open_settings {
                                    this.os_notification_sink.open_system_settings();
                                } else {
                                    this.request_os_permission();
                                }
                            },
                        )
                    })),
            )
            .child(row(
                cx,
                "settings-notif-inapp-toggle",
                "In-App Notifications",
                "Show clickable alerts for other tabs while DDG is focused.",
                prefs.foreground_in_app,
                |p, value| p.foreground_in_app = value,
            ))
            .child(row(
                cx,
                "settings-notif-sound-toggle",
                "Notification Sound",
                alert_sound,
                prefs.sound_enabled,
                |p, value| p.sound_enabled = value,
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xc6cbd2))
                    .child("Applies to Done, Blocked, and Error states."),
            )
            .children(self.notice.as_ref().map(|notice| {
                div()
                    .text_xs()
                    .text_color(rgb(0xf2ca80))
                    .child(notice.clone())
            }))
    }

    fn settings_machines_body(&self, cx: &mut Context<Self>) -> Div {
        let layout = div().flex_1().min_h_0().flex().flex_col().gap_2();
        let title = |label| div().font_weight(FontWeight::SEMIBOLD).child(label);
        let header = div().flex().flex_none().items_center().flex_wrap().gap_2();
        if let Some(form) = self.active_machine_modal() {
            return layout
                .child(
                    header
                        .when(!form.is_installing(), |h| {
                            h.child(Self::action_button_with_style(
                                cx,
                                "settings-machine-back",
                                "← Machines",
                                true,
                                |b| {
                                    b.debug_selector(|| "settings-machine-back".into())
                                        .hover(|s| s.bg(rgb(0x394354)))
                                },
                                |this, _, cx| this.dismiss_machine_modal(cx),
                            ))
                        })
                        .child(title(if form.editing_id.is_some() {
                            "Edit Machine"
                        } else {
                            "Add Machine"
                        })),
                )
                .child(
                    div()
                        .id("settings-machine-scroll")
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(self.machine_form_body(form, true, cx)),
                );
        }
        layout
            .child(
                header
                    .child(title("Machine Settings"))
                    .child(Self::action_button_with_style(
                        cx,
                        "settings-add-machine",
                        "+ Add Machine",
                        true,
                        |b| {
                            b.ml_auto()
                                .debug_selector(|| "settings-add-machine".into())
                                .hover(|s| s.bg(rgb(0x394354)))
                        },
                        |this, window, _| {
                            this.open_machine_form(MachineModal::new_add(), true, window)
                        },
                    )),
            )
            .child(
                div()
                    .id("settings-machine-list")
                    .debug_selector(|| "settings-machine-list".into())
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(self.machines.iter().map(|m| {
                        let id = m.profile.id.clone();
                        let edit_id = id.clone();
                        let transport = match &m.profile.transport {
                            HostTransport::Local { .. } => "Local · Read-only".into(),
                            HostTransport::Ssh { target, .. } => format!("SSH · {target}"),
                            HostTransport::DockerExec { container, .. } => {
                                format!("Docker · {container}")
                            }
                            HostTransport::ContainerSsh {
                                host, user, port, ..
                            } => format!("Container SSH · {user}@{host}:{port}"),
                        };
                        let status = match &m.conn_state {
                            ConnectionState::Connected { .. } => "Connected",
                            ConnectionState::Connecting => "Connecting",
                            ConnectionState::Reconnecting { .. } => "Reconnecting",
                            ConnectionState::HostNotInstalled(_) => "Not installed",
                            ConnectionState::ProtocolIncompatible { .. } => "Incompatible protocol",
                            ConnectionState::HostKeyMismatch(_) => "Host key mismatch",
                            ConnectionState::AuthRequired(_) => "Authentication required",
                            ConnectionState::Disconnected(_) => "Disconnected",
                        };
                        let local = matches!(m.profile.transport, HostTransport::Local { .. });
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .p_1()
                            .rounded_sm()
                            .bg(rgb(0x272c33))
                            .debug_selector({
                                let id = id.clone();
                                move || format!("settings-machine-{id}")
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(div().truncate().child(sanitize_display_text(
                                                &m.profile.label,
                                                128,
                                            )))
                                            .when(m.profile.id == self.default_host_id, |d| {
                                                d.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0x8db7ff))
                                                        .child("Default"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .truncate()
                                            .child(sanitize_display_text(&transport, 128)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .text_xs()
                                            .child(
                                                div()
                                                    .size(px(self.ui_scale.px(5.)))
                                                    .flex_none()
                                                    .rounded_full()
                                                    .bg(rgb(m.status_dot_color())),
                                            )
                                            .child(status),
                                    ),
                            )
                            .when(!local, |row| {
                                row.child(Self::action_button_with_style(
                                    cx,
                                    stable_elem_id("settings-edit-machine", &[&id]),
                                    "Edit",
                                    m.install_req_id.is_none() && m.remote_update.req_id.is_none(),
                                    |b| {
                                        b.debug_selector(move || {
                                            format!("settings-edit-machine-{edit_id}")
                                        })
                                        .hover(|s| s.bg(rgb(0x394354)))
                                    },
                                    move |this, window, _| {
                                        this.open_machine_editor(&id, true, window)
                                    },
                                ))
                            })
                    })),
            )
    }
}
