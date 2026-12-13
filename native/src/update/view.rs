use super::{
    UpdateHost,
    controller::{
        acknowledge_update_rollback, check_updates, configure_update, confirm_change,
        open_update_modal, request_rollback, run_change,
    },
    model::{
        Banner, Change, Confirmation, ErrorCard, UpdateModal, UpdatePhase, card,
        container_update_command, display_error, open_url, phase_text,
    },
};
use crate::MachineView;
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

struct UpdateBannerState<'a> {
    slot: Banner,
    remote: Option<&'a MachineView>,
    skew: Option<String>,
    remote_rolled_back: bool,
    progress: bool,
}

fn remote_skew(machine: &MachineView, local: &str) -> Option<String> {
    let remote = ReleaseTag::parse(machine.remote_update.version.app_version.as_deref()?).ok()?;
    let local = ReleaseTag::parse(local).ok()?;
    (machine.is_connected()
        && !matches!(machine.profile.transport, HostTransport::Local { .. })
        && remote.version() != local.version())
    .then(|| remote.version().to_string())
}

pub(crate) fn update_badge_status<H: UpdateHost>(host: &H) -> Option<(&'static str, u32)> {
    let remote = host.active_machine().map(|m| &m.remote_update.phase);
    let rolled_back = |phase: &UpdatePhase| {
        matches!(phase, UpdatePhase::AutoRolledBack(_))
            || matches!(phase, UpdatePhase::Error(error) if error.code == Code::DaemonSwapFailedRolledBack)
    };
    let applying = |phase: &UpdatePhase| matches!(phase, UpdatePhase::Applying(_));
    if rolled_back(&host.update_state().controller.phase) || remote.is_some_and(rolled_back) {
        Some(("Rolled back", AMBER))
    } else if applying(&host.update_state().controller.phase) || remote.is_some_and(applying) {
        Some(("Applying", AMBER))
    } else {
        let available = |phase: &UpdatePhase| {
            matches!(
                phase,
                UpdatePhase::UpdateAvailable(_) | UpdatePhase::PendingHolderRestart(_)
            )
        };
        (available(&host.update_state().controller.phase) || remote.is_some_and(available))
            .then_some(("Update", BLUE))
    }
}

fn update_banner_state<H: UpdateHost>(host: &H) -> Option<UpdateBannerState<'_>> {
    let remote = host
        .active_machine()
        .filter(|m| !matches!(m.profile.transport, HostTransport::Local { .. }));
    let skew = remote
        .and_then(|m| remote_skew(m, &host.update_state().controller.current_version))
        .filter(|v| remote.is_some_and(|m| m.remote_update.dismissed_skew.as_ref() != Some(v)));
    let remote_rolled_back = remote.is_some_and(|m| {
        matches!(
            &m.remote_update.phase,
            UpdatePhase::AutoRolledBack(_)
                | UpdatePhase::Error(ErrorCard {
                    code: Code::DaemonSwapFailedRolledBack,
                    ..
                })
        )
    });
    let progress = remote.is_some_and(|m| m.remote_update.req_id.is_some()) || remote_rolled_back;
    let blocked = host
        .active_machine()
        .is_some_and(|m| matches!(m.conn_state, ConnectionState::ProtocolIncompatible { .. }));
    let slot = host
        .update_state()
        .controller
        .banner(progress || skew.is_some(), blocked)?;
    Some(UpdateBannerState {
        slot,
        remote,
        skew,
        remote_rolled_back,
        progress,
    })
}

pub(crate) fn show_update_banner<H: UpdateHost>(host: &H) -> bool {
    update_banner_state(host).is_some()
}

pub(crate) fn update_banner_view<H: UpdateHost>(host: &H, cx: &mut Context<H>) -> Option<Div> {
    let UpdateBannerState {
        slot,
        remote,
        skew,
        remote_rolled_back,
        progress,
    } = update_banner_state(host)?;
    let text = if slot == Banner::Remote {
        let machine = remote?;
        let status = match &machine.remote_update.phase {
            UpdatePhase::Error(error) if remote_rolled_back => {
                format!("{} · {}", error.title, error.message)
            }
            phase if progress => phase_text(phase),
            _ => format!(
                "Version mismatch (remote v{} / local v{})",
                skew.as_deref().unwrap_or_default(),
                host.update_state().controller.current_version
            ),
        };
        format!("[{}] {status}", display_error(&machine.profile.label))
    } else if matches!(
        host.update_state().controller.phase,
        UpdatePhase::Applying(_)
    ) {
        format!(
            "{} The app will restart automatically when the update finishes.",
            phase_text(&host.update_state().controller.phase)
        )
    } else {
        phase_text(&host.update_state().controller.phase)
    };
    let guide = slot == Banner::Remote
        && remote.is_some_and(|m| {
            matches!(
                m.profile.transport,
                HostTransport::DockerExec { .. } | HostTransport::ContainerSsh { .. }
            )
        });
    let action = if guide {
        "View Guide"
    } else if slot == Banner::Remote && !progress {
        "Update Remote Host"
    } else {
        "Details"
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
            .bg(rgb(if slot == Banner::Local || remote_rolled_back {
                0x352a1b
            } else {
                0x222b3a
            }))
            .text_color(rgb(0xf2f2f2))
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(crate::widgets::action_button(
                cx,
                "update-banner-details",
                action,
                move |this, window, cx| {
                    open_update_modal(this, guide, window, cx);
                },
            ))
            .when(
                slot == Banner::Available || (slot == Banner::Remote && !progress),
                |el| {
                    el.child(crate::widgets::action_button(
                        cx,
                        "update-dismiss",
                        "×",
                        move |this, _, _| {
                            if slot == Banner::Available {
                                this.update_state_mut().controller.dismiss_available();
                            } else if let Some(machine) = {
                                let id = this.active_host_id().to_owned();
                                this.machine_mut(&id)
                            } {
                                machine.remote_update.dismissed_skew = skew.clone();
                            }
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
    target: Option<String>,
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
                            request_rollback(this, target.clone());
                        } else {
                            run_change(this, target.clone(), change.clone(), false, false);
                        }
                    } else {
                        check_updates(this, false);
                    }
                },
            ))
        })
}

pub(crate) fn version_info_body<H: UpdateHost>(
    host: &H,
    modal: &UpdateModal,
    cx: &mut Context<H>,
) -> (Stateful<Div>, Option<Div>) {
    let busy = host.update_state().controller.active_req_id.is_some();
    let config = &host.update_state().controller.config;
    let section = || {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(rgb(0x424851))
            .pt_1p5()
    };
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
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_3();
    match config.effective_repo() {
        Ok((repo, origin @ (SourceOrigin::Config | SourceOrigin::Env))) => {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1()
                    .rounded_sm()
                    .bg(rgb(0x352a1b))
                    .text_color(rgb(0xf1d6a8))
                    .child(format!(
                        "[Custom Source] {} · Source: {}",
                        repo.as_str(),
                        if origin == SourceOrigin::Config {
                            "Settings"
                        } else {
                            "Environment variable"
                        }
                    ))
                    .when(origin == SourceOrigin::Config && !busy, |e| {
                        e.child(crate::widgets::action_button(
                            cx,
                            "update-reset-source",
                            "Restore Default Source",
                            |this, _, _| configure_update(this, |c| c.repo = None, true),
                        ))
                    }),
            );
        }
        Err(error) => body = body.child(render_update_error(&card(&error), None, None, cx)),
        Ok(_) => {}
    }
    let local = section().child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
        "Local app · v{} · {}",
        host.update_state().controller.current_version,
        phase_text(&host.update_state().controller.phase)
    )));
    let local =
        match &host.update_state().controller.phase {
            UpdatePhase::Error(error) => local.child(render_update_error(
                error,
                None,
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
                local.child(crate::widgets::action_button(
                    cx,
                    "update-holder",
                    "Confirm Session Restart",
                    move |this, _, _| {
                        confirm_change(
                            this,
                            Confirmation {
                                target: None,
                                change: change.clone(),
                                restart: true,
                                downgrade: false,
                                label: "Stop Sessions & Apply",
                            },
                        );
                    },
                ))
            }
            _ => local,
        };
    body = body.child(local.when_some(release, |el, release| {
        let url = RepoSlug::parse(&release.repo)
            .and_then(|repo| {
                ReleaseTag::parse(&release.tag).map(|tag| build_release_web_url(&repo, &tag))
            })
            .ok();
        let change = Change::LocalApply {
            tag: release.tag.clone(),
            repo: Some(release.repo.clone()),
        };
        el.child(
            div()
                .text_xs()
                .text_color(rgb(0xc9cdd4))
                .child(config_channel(config.channel)),
        )
        .children(
            redact_sensitive_text(&sanitize_release_notes(&release.notes))
                .lines()
                .map(|line| div().text_sm().child(line.to_owned())),
        )
        .child(
            div()
                .text_sm()
                .child("The app restarts automatically after download and verification."),
        )
        .child(
            row()
                .when_some(url, |el, url| {
                    el.child(crate::widgets::action_button(
                        cx,
                        "update-notes",
                        "Open Release Notes ↗",
                        move |_, _, cx| {
                            if open_url(&url).is_ok() {
                                cx.open_url(&url);
                            }
                        },
                    ))
                })
                .child(crate::widgets::action_button(
                    cx,
                    "update-apply",
                    "Apply Update",
                    move |this, _, _| run_change(this, None, change.clone(), false, false),
                )),
        )
    }));
    body = body.child(
        section()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Settings"))
            .when(!busy, |el| {
                el.child(
                    row()
                        .child("Auto-check")
                        .child(crate::widgets::action_button(
                            cx,
                            "update-auto",
                            if host.update_state().controller.auto_check() {
                                "● On"
                            } else {
                                "Off"
                            },
                            |this, _, _| {
                                configure_update(
                                    this,
                                    |c| {
                                        c.auto_check = if c.auto_check == AutoCheckPolicy::On {
                                            AutoCheckPolicy::Off
                                        } else {
                                            AutoCheckPolicy::On
                                        }
                                    },
                                    true,
                                );
                            },
                        ))
                        .child("Channel")
                        .children([UpdateChannel::Stable, UpdateChannel::Prerelease].map(
                            |channel| {
                                let label = config_channel(channel);
                                crate::widgets::action_button(
                                    cx,
                                    label,
                                    if channel == config.channel {
                                        format!("● {label}")
                                    } else {
                                        label.into()
                                    },
                                    move |this, _, _| {
                                        if this.update_state_mut().controller.config.channel
                                            != channel
                                        {
                                            configure_update(this, |c| c.channel = channel, true);
                                        }
                                    },
                                )
                            },
                        ))
                        .when(host.update_state().controller.can_check(false), |el| {
                            el.child(crate::widgets::action_button(
                                cx,
                                "update-check-now",
                                "Check Now",
                                |this, _, _| check_updates(this, false),
                            ))
                        }),
                )
                .when_some(
                    host.update_state().controller.rollback_version.as_ref(),
                    |el, version| {
                        el.child(crate::widgets::action_button_with_style(
                            cx,
                            "update-rollback",
                            format!("Roll Back to v{}", display_error(version)),
                            true,
                            |b| {
                                b.debug_selector(|| "settings-update-rollback".into())
                                    .hover(|s| s.bg(rgb(0x394354)))
                            },
                            |this, _, _| request_rollback(this, None),
                        ))
                    },
                )
            })
            .when(busy, |el| {
                el.child("Update settings cannot be changed while an update is in progress.")
            }),
    );
    if let Some(machine) = host.active_machine() {
        let remote = &machine.remote_update;
        let id = &machine.profile.id;
        match &machine.profile.transport {
            HostTransport::CloudMesh { .. } => {}
            HostTransport::Ssh { .. } => {
                let apply_id = id.clone();
                let rollback_id = id.clone();
                let version = remote.version.app_version.as_deref().unwrap_or("Unknown");
                let mut part =
                    section().child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
                        "Remote Host · {} · {}",
                        display_error(&machine.profile.label),
                        display_error(version)
                    )));
                if let Some(runtime) = remote
                    .version
                    .platform
                    .as_ref()
                    .or(remote.version.terminal_server_version.as_ref())
                {
                    part = part.child(div().text_xs().child(display_error(runtime)));
                }
                if let Some(rollback) = &remote.version.rollback_version {
                    part = part.child(
                        div()
                            .text_xs()
                            .child(format!("Previous backup: v{}", display_error(rollback))),
                    );
                }
                body = body.child(
                    part.when(
                        machine.install_req_id.is_none() && remote.req_id.is_none(),
                        |el| {
                            el.child(
                                row()
                                    .child(crate::widgets::action_button(
                                        cx,
                                        "update-remote",
                                        "Update Remote Host",
                                        move |this, _, _| {
                                            run_change(
                                                this,
                                                Some(apply_id.clone()),
                                                Change::ApplyRemote,
                                                false,
                                                false,
                                            )
                                        },
                                    ))
                                    .child(crate::widgets::action_button(
                                        cx,
                                        "rollback-remote",
                                        "Roll Back Remote Host",
                                        move |this, _, _| {
                                            request_rollback(this, Some(rollback_id.clone()))
                                        },
                                    )),
                            )
                        },
                    )
                    .when_some(
                        match &remote.phase {
                            UpdatePhase::Idle | UpdatePhase::Error(_) => None,
                            phase => Some(phase_text(phase)),
                        },
                        |el, text| el.child(text),
                    )
                    .when_some(
                        if let UpdatePhase::Error(error) = &remote.phase {
                            Some(error)
                        } else {
                            None
                        },
                        |el, error| {
                            el.child(render_update_error(
                                error,
                                Some(id.clone()),
                                remote.last_change.clone(),
                                cx,
                            ))
                        },
                    ),
                );
            }
            HostTransport::DockerExec { .. } | HostTransport::ContainerSsh { .. } => {
                let command = container_update_command(
                    "<image>",
                    release.map_or("<tag>", |r| r.tag.as_str()),
                );
                body = body.child(
                    section()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
                            "Container · {} · {}",
                            display_error(&machine.profile.label),
                            display_error(
                                remote.version.app_version.as_deref().unwrap_or("Unknown")
                            )
                        )))
                        .child("Update the container image, then recreate the container.")
                        .child(crate::widgets::action_button(
                            cx,
                            "update-container-guide",
                            if modal.container_guide_expanded {
                                "▴ Hide Guide"
                            } else {
                                "▾ View Guide"
                            },
                            |this, _, _| {
                                if let Some(modal) = this.active_update_modal_mut() {
                                    modal.container_guide_expanded =
                                        !modal.container_guide_expanded;
                                }
                            },
                        ))
                        .when(modal.container_guide_expanded, |el| {
                            el.child(
                                div()
                                    .id("container-update-command")
                                    .overflow_x_scroll()
                                    .whitespace_nowrap()
                                    .text_sm()
                                    .p_1()
                                    .bg(rgb(0x15181c))
                                    .child(command.clone()),
                            )
                            .child(crate::widgets::action_button(
                                cx,
                                "update-container-copy",
                                "Copy",
                                move |this, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        command.clone(),
                                    ));
                                    if let Some(modal) = this.active_update_modal_mut() {
                                        modal.copied_hint = true;
                                    }
                                },
                            ))
                        }),
                );
            }
            HostTransport::Local { .. } => {}
        }
    }
    let confirmation = modal.inline_confirm.clone().map(|confirm| {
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
            .child("⚠ Confirmation required · Enter will not run this. Click the button.")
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
                    .child(crate::widgets::action_button(
                        cx,
                        "update-confirm",
                        confirm.label,
                        move |this, _, _| {
                            if this
                                .active_update_modal()
                                .is_some_and(UpdateModal::has_confirmation)
                            {
                                run_change(
                                    this,
                                    confirm.target.clone(),
                                    confirm.change.clone(),
                                    confirm.restart,
                                    confirm.downgrade,
                                );
                            }
                        },
                    )),
            )
    });
    if modal.copied_hint {
        body = body.child(div().text_xs().child("Copied to clipboard."));
    }
    (body, confirmation)
}
fn config_channel(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => "stable",
        UpdateChannel::Prerelease => "prerelease",
    }
}
