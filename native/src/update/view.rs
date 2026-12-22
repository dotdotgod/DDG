use super::{
    UpdateHost,
    controller::{
        acknowledge_update_rollback, check_updates, configure_update, confirm_change,
        open_update_modal, request_rollback, run_change,
    },
    model::{
        ApplyPolicy, Banner, Change, Confirmation, ErrorCard, UpdateModal, UpdatePhase, card,
        display_error, open_url, phase_text,
    },
};
use crate::MachineView;
use ddg_agents_proto::host::{
    browser_live::FEATURE_BROWSER_LIVE_V1,
    browser_tabs::FEATURE_BROWSER_TABS_V1,
};
use ddg_agents_transport::{ConnectionState, HostTransport};
use ddg_agents_update::{
    UpdateErrorCode as Code,
    config::{AutoCheckPolicy, RepoSlug, SourceOrigin, UpdateChannel},
    redact::redact_sensitive_text,
    release::{build_release_web_url, sanitize_release_notes},
    version::ReleaseTag,
};
use gpui::{prelude::*, *};

pub const UPDATE_BANNER_HEIGHT: f32 = 27.;
const AMBER: u32 = 0xe5c07b;
const BLUE: u32 = 0x8db7ff;

pub(crate) fn local_connection_warning(machine: &MachineView, desktop: &str) -> Option<String> {
    let ConnectionState::Connected { features, .. } = &machine.conn_state else {
        return None;
    };
    if !matches!(machine.profile.transport, HostTransport::Local { .. }) {
        return None;
    }

    let version = &machine.version;
    let desktop = ReleaseTag::parse(desktop).ok()?;
    let host = version.app_version.as_deref().and_then(|v| ReleaseTag::parse(v).ok());
    let core = version.terminal_server_version.as_deref().and_then(|v| ReleaseTag::parse(v).ok());
    if [&host, &core].into_iter().flatten().any(|v| v.version() != desktop.version()) {
        let host = host.as_ref().map_or("unknown", ReleaseTag::as_str);
        let core = core.as_ref().map_or("unknown", ReleaseTag::as_str);
        return Some(format!(
            "[{}] Running versions differ (Native {}, Host {host}, Core {core}). Use matching DDG builds; save sessions before restarting Host and Core.",
            display_error(&machine.profile.label),
            desktop.as_str(),
        ));
    }

    // Public Host features are advertised independently of local peer authorization.
    if host.is_some()
        && !features.iter().any(|f| f == FEATURE_BROWSER_TABS_V1 || f == FEATURE_BROWSER_LIVE_V1)
    {
        return Some(format!(
            "[{}] The running Host did not advertise browser tabs or live browser support. If rebuilt with the same version, save sessions and restart Host and Core from the matching build.",
            display_error(&machine.profile.label),
        ));
    }

    None
}

pub(crate) fn update_badge_status<H: UpdateHost>(host: &H) -> Option<(&'static str, u32)> {
    let rolled_back = |phase: &UpdatePhase| {
        matches!(phase, UpdatePhase::AutoRolledBack(_))
            || matches!(phase, UpdatePhase::Error(error) if error.code == Code::DaemonSwapFailedRolledBack)
    };
    let applying = |phase: &UpdatePhase| matches!(phase, UpdatePhase::Applying(_));
    if rolled_back(&host.update_state().controller.phase) {
        Some(("Rolled back", AMBER))
    } else if applying(&host.update_state().controller.phase) {
        Some(("Applying", AMBER))
    } else {
        let available = |phase: &UpdatePhase| {
            matches!(
                phase,
                UpdatePhase::UpdateAvailable(_) | UpdatePhase::PendingHolderRestart(_)
            )
        };
        (available(&host.update_state().controller.phase))
            .then_some(("Update", BLUE))
    }
}

pub(crate) fn show_update_banner<H: UpdateHost>(host: &H) -> bool {
    host.update_state().controller.banner().is_some()
}

pub(crate) fn update_banner_view<H: UpdateHost>(host: &H, cx: &mut Context<H>) -> Option<Div> {
    let slot = host.update_state().controller.banner()?;
    let text = if matches!(
        host.update_state().controller.phase,
        UpdatePhase::Applying(_)
    ) {
        format!(
            "{} The app will close when the update is ready.",
            phase_text(&host.update_state().controller.phase)
        )
    } else {
        phase_text(&host.update_state().controller.phase)
    };
    Some(
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(host.ui_scale().px(UPDATE_BANNER_HEIGHT)))
            .overflow_hidden()
            .px_1p5()
            .text_xs()
            .bg(rgb(if slot == Banner::Local {
                0x352a1b
            } else {
                0x222b3a
            }))
            .text_color(rgb(0xf2f2f2))
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(crate::widgets::action_button(
                cx,
                "update-banner-details",
                "Details",
                move |this, window, cx| {
                    open_update_modal(this, window, cx);
                },
            ))
            .when(
                slot == Banner::Available,
                |el| {
                    el.child(crate::widgets::action_button(
                        cx,
                        "update-dismiss",
                        "×",
                        move |this, _, _| {
                                this.update_state_mut().controller.dismiss_available();
                        },
                    ))
                },
            )
            .when(
                slot == Banner::Local
                    && matches!(
                        host.update_state().controller.phase,
                        UpdatePhase::AutoRolledBack(_)
                    ),
                |el| {
                    el.child(crate::widgets::action_button(
                        cx,
                        "update-ack",
                        "Confirm",
                        |this, _, _| acknowledge_update_rollback(this),
                    ))
                },
            ),
    )
}

pub(crate) fn render_update_error<H: UpdateHost>(
    error: &ErrorCard,
    retry: Option<Change>,
    cx: &mut Context<H>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_1()
        .rounded_sm()
        .bg(rgb(0x34262a))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(error.title))
        .child(error.message.clone())
        .when(error.code == Code::RateLimited, |el| {
            el.child(error.reset_at.map_or_else(
                || "Rate limit reset time: unknown".into(),
                |at| format!("Rate limit reset time (Unix UTC): {at}"),
            ))
        })
        .when_some(error.copy_hint, |el, hint| {
            el.child(crate::widgets::action_button(
                cx,
                "update-copy-hint",
                "Copy Command",
                move |this, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(hint.into()));
                    if let Some(modal) = this.active_update_modal_mut() {
                        modal.copied_hint = true;
                    }
                },
            ))
        })
        .when(error.can_retry, |el| {
            el.child(crate::widgets::action_button(
                cx,
                "update-retry",
                "Retry",
                move |this, _, _| {
                    if let Some(change) = &retry {
                        if matches!(change, Change::Rollback) {
                            request_rollback(this);
                        } else {
                            run_change(
                                this,
                                change.clone(),
                                ApplyPolicy::INTERACTIVE,
                            );
                        }
                    } else {
                        check_updates(this, false);
                    }
                },
            ))
        })
}

fn connection_status(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connecting => "Connecting",
        ConnectionState::Connected { .. } => "Connected",
        ConnectionState::Reconnecting { .. } => "Reconnecting",
        ConnectionState::HostKeyMismatch(_) => "Host key mismatch",
        ConnectionState::AuthRequired(_) => "Authentication required",
        ConnectionState::HostNotInstalled(_) => "Host not installed",
        ConnectionState::ProtocolIncompatible { .. } => "Protocol incompatible",
        ConnectionState::Disconnected(_) => "Disconnected",
    }
}

fn machine_skew(machine: &MachineView, desktop_version: &str) -> Option<bool> {
    // An incompatible host can still report its version in the handshake.
    if !matches!(
        machine.conn_state,
        ConnectionState::Connected { .. } | ConnectionState::ProtocolIncompatible { .. }
    ) {
        return None;
    }
    let installed =
        ReleaseTag::parse(machine.version.app_version.as_deref()?).ok()?;
    let desktop = ReleaseTag::parse(desktop_version).ok()?;
    Some(installed.version() != desktop.version())
}

fn machine_status_row(
    machine: &MachineView,
    desktop_version: &str,
    phase: &UpdatePhase,
    active: bool,
) -> Div {
    let version = &machine.version;
    let skew = machine_skew(machine, desktop_version);
    let phase = match phase {
        UpdatePhase::Idle => "Idle".into(),
        phase => phase_text(phase),
    };
    div()
        .flex()
        .flex_none()
        .flex_col()
        .gap_0p5()
        .px_2()
        .py_1p5()
        .border_b_1()
        .border_color(rgb(0x323740))
        .bg(rgb(0x1b1e23))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(display_error(&machine.profile.label)),
                )
                .when(active, |el| {
                    el.child(div().text_xs().text_color(rgb(BLUE)).child("Active"))
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .text_xs()
                .text_color(rgb(0xc9cdd4))
                .child(connection_status(&machine.conn_state))
                .child(format!(
                    "Host: {}",
                    display_error(version.app_version.as_deref().unwrap_or("Unknown"))
                ))
                .when_some(version.terminal_server_version.as_deref(), |el, version| {
                    el.child(format!("Terminal server: {}", display_error(version)))
                })
                .child(display_error(&phase))
                .child(
                    div()
                        .when(skew == Some(true), |el| el.text_color(rgb(AMBER)))
                        .child(match skew {
                            Some(true) => "Version differs from desktop",
                            Some(false) => "Matches desktop version",
                            None => "Version comparison unavailable",
                        }),
                ),
        )
}

pub(crate) fn version_info_body<H: UpdateHost>(
    host: &H,
    modal: &UpdateModal,
    cx: &mut Context<H>,
) -> (Stateful<Div>, Option<Div>) {
    let state = host.update_state();
    let controller = &state.controller;
    let busy = controller.active_req_id.is_some();
    let can_check_now =
        controller.can_check(false) && !state.schedule.on_quit;
    let config = &controller.config;
    let section = || div().flex().flex_none().flex_col().gap_1();
    let heading = |label| div().font_weight(FontWeight::SEMIBOLD).child(label);
    let detail = |label: String| div().text_xs().text_color(rgb(0xb6bbc1)).child(label);
    let row = || div().flex().flex_wrap().items_center().gap_2();
    let release =
        if let UpdatePhase::UpdateAvailable(release) = &host.update_state().controller.phase {
            Some(release)
        } else {
            None
        };
    let mut body = div()
        .id("update-modal-scroll")
        .debug_selector(|| "settings-version-body".into())
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_3();
    let local = section()
        .debug_selector(|| "settings-version-local".into())
        .child(
            row()
                .child(heading("Local App"))
                .child(detail(format!("v{}", controller.current_version))),
        )
        .child(match config.effective_repo() {
            Ok((repo, origin)) => {
                let source = match origin {
                    SourceOrigin::Default => "Default",
                    SourceOrigin::Config => "Custom · Settings",
                    SourceOrigin::Env => "Custom · Environment variable",
                };
                version_settings_row()
                    .debug_selector(|| "settings-update-source".into())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(heading("Update Source"))
                            .child(detail(format!("{} · {source}", repo.as_str()))),
                    )
                    .when(origin == SourceOrigin::Config && !busy, |e| {
                        e.child(version_action(
                            cx,
                            "update-reset-source",
                            "Restore Default Source",
                            true,
                            |this, _, _| configure_update(this, |c| c.repo = None, true),
                        ))
                    })
            }
            Err(error) => render_update_error(&card(&error), None, cx),
        });
    body = body.child(local);
    let local = section()
        .debug_selector(|| "settings-update-local-status".into())
        .child(heading("App Updates"))
        .when(!matches!(&controller.phase, UpdatePhase::Error(_)), |el| {
            el.child(detail(if busy && release.is_some() {
                if state.schedule.prepared.is_some() {
                    "Checking for updates…".into()
                } else {
                    "Downloading and verifying…".into()
                }
            } else {
                phase_text(&controller.phase)
            }))
        });
    let local =
        match &controller.phase {
            UpdatePhase::Error(error) => local.child(render_update_error(
                error,
                host.update_state().last_local_change.clone(),
                cx,
            )),
            UpdatePhase::AutoRolledBack(notice) => local
                .child(display_error(&notice.reason))
                .child(crate::widgets::action_button(
                    cx,
                    "update-modal-ack",
                    "Confirm",
                    |this, _, _| acknowledge_update_rollback(this),
                )),
            UpdatePhase::PendingHolderRestart(tag) => {
                let change = host
                    .update_state()
                    .last_local_change
                    .clone()
                    .unwrap_or_else(|| Change::LocalApply {
                        tag: tag.clone(),
                        repo: None,
                    });
                local.child(row().child(version_action(
                    cx,
                    "update-holder",
                    "Review Session Restart…",
                    !busy,
                    move |this, _, _| {
                        confirm_change(
                            this,
                            Confirmation {
                                change: change.clone(),
                                restart: true,
                                downgrade: false,
                                label: "Stop Sessions & Apply",
                            },
                        );
                    },
                )))
            }
            _ => local,
        };
    let local = local.when_some(release, |el, release| {
        let url = RepoSlug::parse(&release.repo)
            .and_then(|repo| {
                ReleaseTag::parse(&release.tag).map(|tag| build_release_web_url(&repo, &tag))
            })
            .ok();
        let change = Change::LocalApply {
            tag: release.tag.clone(),
            repo: Some(release.repo.clone()),
        };
        el.children(
            redact_sensitive_text(&sanitize_release_notes(&release.notes))
                .lines()
                .map(|line| div().text_sm().child(line.to_owned())),
        )
        .child(detail(
            "DDG restarts to finish installing. Stopping sessions requires separate confirmation."
                .into(),
        ))
        .child(
            row()
                .when_some(url, |el, url| {
                    el.child(crate::widgets::action_button(
                        cx,
                        "update-notes",
                        "Open Release Notes",
                        move |_, _, cx| {
                            if open_url(&url).is_ok() {
                                cx.open_url(&url);
                            }
                        },
                    ))
                })
                .child(version_action(
                    cx,
                    "update-apply",
                    if state.schedule.prepared.is_some() {
                        "Install & Restart"
                    } else {
                        "Apply Update"
                    },
                    !busy,
                    move |this, _, _| {
                        run_change(this, change.clone(), ApplyPolicy::INTERACTIVE)
                    },
                )),
        )
    });
    body = body.child(local.when(!busy || release.is_none(), |el| {
        el.child(super::schedule::controls(host, cx))
    }));
    body = body.child(
        section()
            .child(heading("Update Preferences"))
            .child(
                version_settings_row()
                    .child(div().flex_1().min_w_0().child("Auto-check"))
                    .child(version_action(
                        cx,
                        "update-auto",
                        if controller.auto_check() { "On" } else { "Off" },
                        !busy,
                        |this, _, _| {
                            configure_update(
                                this,
                                |c| {
                                    c.auto_check = if c.auto_check == AutoCheckPolicy::On {
                                        AutoCheckPolicy::Off
                                    } else {
                                        AutoCheckPolicy::On
                                    };
                                },
                                true,
                            )
                        },
                    )),
            )
            .child(
                version_settings_row()
                    .child(div().flex_1().min_w_0().child("Channel"))
                    .children(
                        [UpdateChannel::Stable, UpdateChannel::Prerelease].map(|channel| {
                            let label = config_channel(channel);
                            let selected = channel == config.channel;
                            crate::widgets::action_button_with_style(
                                cx,
                                label,
                                label,
                                !busy && !selected,
                                |b| {
                                    version_button_style(b, !busy && !selected)
                                        .when(selected, |b| {
                                            b.bg(rgb(0x30456b)).text_color(rgb(0xdef0ff))
                                        })
                                },
                                move |this, _, _| {
                                    if this.update_state().controller.config.channel != channel {
                                        configure_update(this, |c| c.channel = channel, true);
                                    }
                                },
                            )
                        }),
                    ),
            )
            .child(
                row()
                    .child(
                        version_action(
                            cx,
                            "update-check-now",
                            "Check Now",
                            can_check_now,
                            |this, _, _| check_updates(this, false),
                        )
                        .when(!can_check_now, |b| {
                            b.debug_selector(|| "update-check-now-disabled".into())
                        }),
                    )
                    .children(controller.rollback_version.as_ref().map(|version| {
                        crate::widgets::action_button_with_style(
                            cx,
                            "update-rollback",
                            format!("Roll Back to v{}", display_error(version)),
                            !busy,
                            |b| {
                                version_button_style(b, !busy)
                                    .debug_selector(|| "settings-update-rollback".into())
                            },
                            |this, _, _| request_rollback(this),
                        )
                    })),
            )
            .when(busy, |el| {
                el.child(detail(
                    "Preferences are unavailable while an update is in progress.".into(),
                ))
            }),
    );
    let confirmation = modal.inline_confirm.clone().map(|confirm| {
        let target_label = "Local App";
        let can_apply = !busy;
        div()
            .debug_selector(|| "settings-update-confirmation".into())
            .flex()
            .flex_none()
            .flex_col()
            .gap_2()
            .p_1p5()
            .rounded_sm()
            .bg(rgb(0x352a1b))
            .text_color(rgb(0xf1d6a8))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(if confirm.restart {
                "Running sessions will stop"
            } else {
                "Confirm version change"
            }))
            .child(div().debug_selector(|| format!("update-confirm-target:{target_label}")).text_xs().child(format!("Target: {target_label}")))
            .child(div().text_xs().child(if confirm.restart {
                "Save any work in running sessions before applying. Enter won’t confirm this action."
            } else {
                "Enter won’t confirm this action. Click the button to continue."
            }))
            .when(!can_apply, |el| el.child(div().text_xs().child("The update target is busy or no longer available.")))
            .child(
                row()
                    .child(crate::widgets::action_button(
                        cx,
                        "update-cancel",
                        "Cancel (Esc)",
                        |this, _, _| {
                            if let Some(modal) = this.active_update_modal_mut() {
                                modal.cancel_confirmation();
                            }
                        },
                    ))
                    .child(version_action(
                        cx,
                        "update-confirm",
                        confirm.label,
                        can_apply,
                        move |this, _, _| {
                            if this
                                .active_update_modal()
                                .is_some_and(UpdateModal::has_confirmation)
                            {
                                run_change(
                                    this,
                                    confirm.change.clone(),
                                    ApplyPolicy {
                                        restart: confirm.restart,
                                        downgrade: confirm.downgrade,
                                        ..ApplyPolicy::INTERACTIVE
                                    },
                                );
                            }
                        },
                    )),
            )
    });
    if modal.copied_hint {
        body = body.child(div().text_xs().child("Copied to clipboard."));
    }
    body = body.child(
        section()
            .debug_selector(|| "settings-machine-status".into())
            .child(heading("Machine Status"))
            .child(detail(
                "Compare installed host versions with the desktop app.".into(),
            ))
            .when(host.machines().is_empty(), |el| {
                el.child("No machine profiles.")
            })
            .children(host.machines().iter().map(|machine| {
                let phase = if machine.profile.id == "local"
                    && matches!(
                        machine.profile.transport,
                        HostTransport::Local { sock_path: None }
                    ) {
                    &controller.phase
                } else {
                    &UpdatePhase::Idle
                };
                machine_status_row(
                    machine,
                    &controller.current_version,
                    phase,
                    machine.profile.id == host.active_host_id(),
                )
            })),
    );
    (body, confirmation)
}
fn version_settings_row() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .flex_wrap()
        .gap_2()
        .px_2()
        .py_1p5()
        .bg(rgb(0x1b1e23))
        .border_b_1()
        .border_color(rgb(0x323740))
}

fn version_button_style(button: Stateful<Div>, enabled: bool) -> Stateful<Div> {
    button
        .flex_none()
        .px_2()
        .py_1()
        .bg(rgb(0x252a31))
        .when(enabled, |b| b.hover(|s| s.bg(rgb(0x394354))))
        .when(!enabled, |b| b.text_color(rgb(0x9298a0)))
}

fn version_action<H: UpdateHost>(
    cx: &mut Context<H>,
    id: &'static str,
    label: &'static str,
    enabled: bool,
    action: impl Fn(&mut H, &mut Window, &mut Context<H>) + 'static,
) -> Stateful<Div> {
    crate::widgets::action_button_with_style(
        cx,
        id,
        label,
        enabled,
        |b| version_button_style(b, enabled).debug_selector(|| id.into()),
        action,
    )
}

fn config_channel(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => "stable",
        UpdateChannel::Prerelease => "prerelease",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FEATURE_BROWSER_LIVE_V1, FEATURE_BROWSER_TABS_V1, connection_status,
        local_connection_warning, machine_skew,
    };
    use crate::{HostProfile, MachineView};
    use ddg_agents_transport::{ConnectionState, HostTransport};

    #[test]
    fn local_connection_checks_both_running_versions_but_not_remote() {
        let mut machine = MachineView::new(HostProfile::local_default());
        machine.conn_state = ConnectionState::Connected {
            host_id: "test-host".into(),
            conn_id: 1,
            features: vec![],
        };
        let warning = |m: &MachineView| local_connection_warning(m, "1.2.3");
        assert_eq!(warning(&machine), None);

        machine.version.app_version = Some("1.2.2".into());
        assert!(warning(&machine).unwrap().contains("Host 1.2.2"));
        machine.version.app_version = Some("v1.2.3".into());
        machine.version.terminal_server_version = Some("1.2.4".into());
        assert!(warning(&machine).unwrap().contains("Core 1.2.4"));

        machine.profile.transport = HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
        assert_eq!(warning(&machine), None);
    }

    #[test]
    fn same_version_rollback_host_without_public_browser_features_warns_without_view_control() {
        let mut machine = MachineView::new(HostProfile::local_default());
        machine.version.app_version = Some("1.2.3".into());
        machine.version.terminal_server_version = Some("1.2.3".into());

        let connected = |features| ConnectionState::Connected {
            host_id: "test-host".into(),
            conn_id: 1,
            features,
        };
        machine.conn_state = connected(vec!["credit_v1".into()]);
        let warning = local_connection_warning(&machine, "1.2.3").unwrap();
        assert!(warning.contains("did not advertise browser tabs or live browser support"));
        assert!(warning.contains("rebuilt with the same version"));

        // Either public feature rules out this diagnosis, even with no view-control grant.
        for public in [FEATURE_BROWSER_TABS_V1, FEATURE_BROWSER_LIVE_V1] {
            machine.conn_state = connected(vec![public.into()]);
            assert_eq!(local_connection_warning(&machine, "1.2.3"), None);
        }
    }

    #[test]
    fn machine_skew_compares_live_host_versions_to_the_desktop() {
        let mut machine = MachineView::new(HostProfile::local_default());
        machine.conn_state = ConnectionState::Connected {
            host_id: "test-host".into(),
            conn_id: 1,
            features: vec![],
        };
        assert_eq!(machine_skew(&machine, "1.2.3"), None);
        machine.version.app_version = Some("v1.2.3".into());
        assert_eq!(machine_skew(&machine, "1.2.3"), Some(false));
        assert_eq!(machine_skew(&machine, "1.2.4"), Some(true));
        machine.version.app_version = Some("not-semver".into());
        assert_eq!(machine_skew(&machine, "1.2.3"), None);
    }

    #[test]
    fn machine_skew_ignores_offline_versions_but_can_compare_rejected_handshakes() {
        let mut machine = MachineView::new(HostProfile::local_default());
        machine.version.app_version = Some("1.0.0".into());
        machine.conn_state = ConnectionState::Disconnected("lost connection".into());
        assert_eq!(machine_skew(&machine, "2.0.0"), None);
        assert_eq!(connection_status(&machine.conn_state), "Disconnected");
        machine.conn_state = ConnectionState::ProtocolIncompatible {
            local_protocol: 2,
            remote_protocol: 1,
            remote_version: Some("1.0.0".into()),
            message: String::new(),
        };
        assert_eq!(machine_skew(&machine, "2.0.0"), Some(true));
        assert_eq!(
            connection_status(&machine.conn_state),
            "Protocol incompatible"
        );
    }
}
