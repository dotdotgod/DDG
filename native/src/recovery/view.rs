use super::{
    RecoveryHost,
    model::{
        Mutation, can_link, candidate_tab, hook_state, policy_patch, provider_label, recovery_tab,
        recovery_targets, shell_candidate,
    },
};
use crate::{TabRuntimeState, host_bridge::RecoveryCommand as Command, stable_elem_id};
use ddg_agents_proto::{
    host::{
        RecoveryStartIntent, ResumeAvailability, ResumeHookState, ResumeHooksUninstallParams,
        ResumePolicy, ResumePolicySetParams, ResumeTrigger, TabSetResumeExcludedParams,
    },
    id::sanitize_display_text,
};
use gpui::{prelude::*, *};

use super::controller::{
    cancel_recovery, confirm_presentation, install_links, live_recovery, mutate_recovery,
    pause_recovery, recovery_foreground, remote_automatic, request_tab_resume, start_recovery,
};
use ddg_agents_transport::{HostTransport, presets::BUILTIN_AGENT_PRESETS};

pub(crate) fn recovery_view<H: RecoveryHost>(
    app: &mut H,
    window: &Window,
    cx: &mut Context<H>,
) -> Option<Div> {
    let host = app.active_host_id().to_owned();
    if app.recovery_state().presentation.as_ref().is_some_and(|p| {
        !recovery_foreground(app, window)
            || p.host != host
            || live_recovery(app, &host).is_none_or(|s| {
                s.conn != p.conn
                    || s.mutation.is_some()
                    || s.active_epoch(ResumePolicy::DefaultNativeBatch) != Some(&p.epoch)
                    || recovery_targets(app.machine(&host), s) != p.targets
            })
    }) {
        pause_recovery(app);
    }
    if !recovery_foreground(app, window) {
        return None;
    }
    let s = live_recovery(app, &host)?;
    let epoch = s.active_epoch(ResumePolicy::DefaultNativeBatch)?.to_owned();
    let conn = s.conn.clone();
    let targets = recovery_targets(app.machine(&host), s);
    let mut eligible = Vec::new();
    let mut manual = Vec::new();
    let mut has_ready = false;
    for c in &s.snapshot.as_ref()?.candidates {
        let Some((room, tab)) = candidate_tab(app.machine(&host), c) else {
            continue;
        };
        let summary = c.resume.as_ref();
        let title = format!(
            "{} / {}",
            room.name.as_deref().unwrap_or(&room.auto_name),
            tab.display_title(80)
        );
        let detail = format!(
            "{} · {}",
            summary.map_or("Unbound", |r| provider_label(&r.provider)),
            sanitize_display_text(tab.cwd.as_deref().unwrap_or("Unknown folder"), 180)
        );
        let row = div()
            .flex()
            .flex_col()
            .gap_1()
            .py_1()
            .child(div().truncate().child(title))
            .child(div().text_color(rgb(0xb6c3d5)).truncate().child(detail));
        let Some(r) = summary.filter(|r| r.availability == ResumeAvailability::Ready) else {
            manual.push(row.child(
                summary.map_or("No saved binding", |r| match r.availability {
                    ResumeAvailability::ManualPickerOnly => "Use the provider’s session picker",
                    ResumeAvailability::Stale => "Saved binding is stale",
                    _ => "Saved conversation is unavailable",
                }),
            ));
            continue;
        };
        has_ready |= !r.auto_resume_excluded;
        let excluded = r.auto_resume_excluded;
        let skipped = s.batch.skipped.contains(&c.tab_id);
        let skip = (host.clone(), conn.clone(), epoch.clone(), c.tab_id.clone());
        let exclude = (
            host.clone(),
            conn.clone(),
            epoch.clone(),
            TabSetResumeExcludedParams {
                tab_id: c.tab_id.clone(),
                expected_run_generation: c.run_generation,
                expected_binding_rev: r.binding_rev,
                auto_resume_excluded: !excluded,
            },
        );
        eligible.push(
            row.child(
                div()
                    .flex()
                    .gap_2()
                    .when(!excluded, |row| {
                        row.child(crate::widgets::action_button(
                            cx,
                            stable_elem_id("recovery-skip", &[&c.tab_id]),
                            if skipped {
                                "Include this time"
                            } else {
                                "Skip this time"
                            },
                            move |this, _, _| {
                                pause_recovery(this);
                                if let Some(s) = this
                                    .recovery_state_mut()
                                    .hosts
                                    .get_mut(&skip.0)
                                    .filter(|s| s.conn == skip.1 && s.epoch() == Some(&skip.2))
                                    && !s.batch.skipped.remove(&skip.3)
                                {
                                    s.batch.skipped.insert(skip.3.clone());
                                }
                            },
                        ))
                    })
                    .child(crate::widgets::action_button(
                        cx,
                        stable_elem_id("recovery-exclude", &[&c.tab_id]),
                        if excluded {
                            "Remove permanent exclusion"
                        } else {
                            "Exclude from automatic recovery"
                        },
                        move |this, _, _| {
                            pause_recovery(this);
                            if live_recovery(this, &exclude.0).is_some_and(|s| {
                                s.conn == exclude.1 && s.epoch() == Some(&exclude.2)
                            }) {
                                mutate_recovery(
                                    this,
                                    &exclude.0,
                                    &exclude.1,
                                    Mutation::Exclude,
                                    Command::Exclude(exclude.3.clone()),
                                );
                            }
                        },
                    )),
            ),
        );
    }
    // Keep controls available after the operator skips all rows or submits the queue.
    if targets.is_empty() && (!s.batch.presented_any || s.batch.submitted) {
        return None;
    }
    if !has_ready && !s.batch.presented_any && !s.batch.submitted {
        return None;
    }
    let label = app.machine(&host)?.profile.label.clone();
    let pending = s.mutation.is_some() || s.snapshot_req.is_some();
    let submitted = s.batch.submitted;
    let displayed = s.batch.displayed;
    let status = if submitted {
        "Batch submitted. Cancel stops only unstarted conversations.".into()
    } else if targets.is_empty() {
        "No conversations selected".into()
    } else if !remote_automatic(app, &host, s) {
        "This host requires an explicit click".into()
    } else if let Some(deadline) = app
        .recovery_state()
        .presentation
        .as_ref()
        .and_then(|p| p.deadline)
    {
        format!(
            "Opening in {}s",
            deadline
                .saturating_duration_since(cx.background_executor().now())
                .as_millis()
                .div_ceil(1_000)
        )
    } else if displayed {
        "Countdown paused".into()
    } else {
        "10 seconds to review".into()
    };
    let n = targets.len();
    if !displayed && !pending {
        let entity = cx.weak_entity();
        let args = (host.clone(), conn.clone(), epoch.clone(), targets.clone());
        window.on_next_frame(move |window, app| {
            let _ = entity.update(app, |this, cx| {
                confirm_presentation(this, args.0, args.1, args.2, args.3, window, cx);
            });
        });
    }
    let cancel = (host.clone(), conn.clone(), epoch.clone());
    Some(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x0d1118cc))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("recovery-dialog")
                    .w(relative(0.90))
                    .max_w(px(620.))
                    .max_h(relative(0.85))
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x3e4d64))
                    .bg(rgb(0x222832))
                    .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                        pause_recovery(this);
                        cx.notify();
                    }))
                    .capture_key_down(cx.listener(|this, _, _, cx| {
                        pause_recovery(this);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xb6c3d5))
                            .child(format!("Recovery on {label}")),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("Reopen {n} saved conversations")),
                    )
                    .child(div().text_xs().child(status))
                    .children(s.error.as_ref().map(|error| {
                        div()
                            .text_xs()
                            .text_color(rgb(0xffd18b))
                            .child(error.clone())
                    }))
                    .child(
                        div()
                            .id("recovery-list")
                            .min_h_0()
                            .overflow_y_scroll()
                            .text_xs()
                            .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                                pause_recovery(this);
                                cx.notify();
                            }))
                            .children(eligible)
                            .when(!manual.is_empty(), |list| {
                                list.child(
                                    div()
                                        .mt_2()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child("Manual selection needed"),
                                )
                                .children(manual)
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(crate::widgets::action_button_with_style(
                                cx,
                                "recovery-now",
                                "Resume Now",
                                displayed && n > 0 && !pending && !submitted,
                                |b| {
                                    b.debug_selector(|| "recovery-now".into())
                                        .bg(rgb(0x30456b))
                                        .hover(|s| s.bg(rgb(0x394f7a)))
                                },
                                move |this, window, _| {
                                    start_recovery(
                                        this,
                                        &host,
                                        &conn,
                                        &epoch,
                                        window,
                                        &targets,
                                        RecoveryStartIntent::OperatorClick,
                                    )
                                },
                            ))
                            .child(crate::widgets::action_button(
                                cx,
                                "recovery-pause",
                                "Pause",
                                |this, _, _| pause_recovery(this),
                            ))
                            .child(crate::widgets::action_button(
                                cx,
                                "recovery-cancel",
                                "Cancel Recovery",
                                move |this, _, _| {
                                    cancel_recovery(this, &cancel.0, &cancel.1, &cancel.2);
                                },
                            )),
                    ),
            ),
    )
}

pub(crate) fn recovery_link_offer<H: RecoveryHost>(
    app: &H,
    window: &Window,
    cx: &mut Context<H>,
) -> Option<Div> {
    if !recovery_foreground(app, window) {
        return None;
    }
    let host = app.active_host_id();
    let s = live_recovery(app, host)?;
    let identity = s.conn.host_id().to_owned();
    if app.ui_prefs().dismissed_link_offers.contains(&identity)
        || s.mutation.is_some()
        || s.hooks
            .as_ref()
            .is_some_and(|h| h.auto_link_future_detected)
    {
        return None;
    }
    let providers: Vec<_> = s
        .detected
        .iter()
        .filter(|id| s.hook(id).is_some_and(|p| can_link(p) && !p.approved))
        .cloned()
        .collect();
    if providers.is_empty() {
        return None;
    }
    let details = providers
        .iter()
        .map(|id| match id.as_str() {
            "pi" => "Pi extensions",
            "antigravity" => "Antigravity hooks.json",
            "codex" => "Codex hooks.json",
            "claude-code" => "Claude Code settings.json",
            "opencode" => "OpenCode plugins",
            _ => provider_label(id),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut row = div().flex().flex_wrap().items_center().gap_2();
    for (id, label, auto) in [
        ("link-allow", "Allow Linking", false),
        ("link-auto", "Allow & Auto-link", true),
    ] {
        let (host, conn, providers) = (host.to_owned(), s.conn.clone(), providers.clone());
        row = row.child(crate::widgets::action_button(
            cx,
            id,
            label,
            move |this, window, _| {
                if recovery_foreground(this, window)
                    && this.active_host_id() == host
                    && install_links(this, &host, &conn, providers.clone(), true, auto)
                {
                    this.dismiss_link_offer(conn.host_id().to_owned());
                }
            },
        ));
    }
    Some(
        div()
            .absolute()
            .left_3()
            .bottom_3()
            .max_w(relative(0.8))
            .p_2()
            .rounded_md()
            .occlude()
            .bg(rgb(0x222832))
            .border_1()
            .border_color(rgb(0x3e4d64))
            .text_xs()
            .child(format!(
                "Link conversations on {}?",
                app.machine(host)?.profile.label
            ))
            .child(format!(
                "Adds DDG capture to {details}. Records conversation IDs for future recovery."
            ))
            .child(row.child(crate::widgets::action_button(
                cx,
                "link-later",
                "Later",
                move |this, _, _| {
                    this.dismiss_link_offer(identity.clone());
                },
            ))),
    )
}

pub(crate) fn tab_recovery_banner<H: RecoveryHost>(
    app: &H,
    host: &str,
    id: &str,
    cx: &mut Context<H>,
) -> Option<Div> {
    let s = live_recovery(app, host).filter(|s| s.policy.is_some())?;
    let (_, tab) = recovery_tab(app.machine(host), id)?;
    let banner = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .bg(rgb(0x222832))
        .text_xs();
    if tab.runtime == TabRuntimeState::StoppedAfterReboot {
        let r = tab.resume.as_ref()?;
        return Some(match r.availability {
            ResumeAvailability::Ready => {
                let (host, id, conn, generation, rev) = (
                    host.to_owned(),
                    id.to_owned(),
                    s.conn.clone(),
                    tab.run_generation,
                    r.binding_rev,
                );
                let label = format!("Resume {}", provider_label(&r.provider));
                banner.child(crate::widgets::action_button_with_style(
                    cx,
                    "tab-resume-saved",
                    label.clone(),
                    s.mutation.is_none(),
                    |b| {
                        b.bg(rgb(0x30456b))
                            .hover(|s| s.bg(rgb(0x394f7a)))
                            .debug_selector(|| label)
                    },
                    move |this, window, _| {
                        request_tab_resume(
                            this,
                            &host,
                            &id,
                            window,
                            ResumeTrigger::Manual,
                            Some((&conn, generation, rev)),
                        );
                    },
                ))
            }
            ResumeAvailability::ManualPickerOnly => {
                banner.child("Use the provider’s session picker.")
            }
            ResumeAvailability::Stale => {
                banner.child("The saved binding is stale. Select the conversation in the provider.")
            }
            ResumeAvailability::Unavailable => {
                banner.child("The saved conversation is unavailable on this host.")
            }
        });
    }
    let key = shell_candidate(app.machine(host), id)?;
    if s.dismissed.contains(&key) {
        return None;
    }
    let status = s.hook(&key.2)?;
    if !can_link(status) {
        return None;
    }
    let mut row = banner.child(format!("Link {} on this host?", provider_label(&key.2)));
    for (button, label, auto) in [
        ("hook-link", "Link", false),
        ("hook-auto-link", "Auto-link", true),
    ] {
        let (host, conn, key) = (host.to_owned(), s.conn.clone(), key.clone());
        row = row.child(crate::widgets::action_button(
            cx,
            button,
            label,
            move |this, window, _| {
                if recovery_foreground(this, window)
                    && this.active_host_id() == host
                    && shell_candidate(this.machine(&host), &key.0).as_ref() == Some(&key)
                {
                    install_links(this, &host, &conn, vec![key.2.clone()], true, auto);
                }
            },
        ));
    }
    let (host, conn) = (host.to_owned(), s.conn.clone());
    Some(row.child(crate::widgets::action_button(
        cx,
        "hook-dismiss",
        "Dismiss",
        move |this, _, _| {
            if let Some(s) = this
                .recovery_state_mut()
                .hosts
                .get_mut(&host)
                .filter(|s| s.conn == conn)
            {
                s.dismissed.insert(key.clone());
            }
        },
    )))
}

pub(crate) fn recovery_settings_visible<H: RecoveryHost>(app: &H) -> bool {
    live_recovery(app, app.active_host_id()).is_some_and(|s| s.policy.is_some())
}

pub(crate) fn recovery_settings<H: RecoveryHost>(app: &H, cx: &mut Context<H>) -> Div {
    let host = app.active_host_id();
    let machine = app.machine(host);
    let label = machine.map_or(host, |m| m.profile.label.as_str());
    let remote =
        machine.is_some_and(|m| !matches!(m.profile.transport, HostTransport::Local { .. }));
    let heading = |label: &'static str| div().font_weight(FontWeight::SEMIBOLD).child(label);
    let help = |text: &'static str| div().text_xs().text_color(rgb(0xb6bbc1)).child(text);
    let body = div()
        .id("recovery-settings")
        .debug_selector(|| "recovery-settings".into())
        .overflow_y_scroll()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            recovery_settings_row()
                .debug_selector(|| "recovery-settings-host".into())
                .bg(rgb(0x1b1e23))
                .child(heading(if remote { "Remote host" } else { "Host" }))
                .child(sanitize_display_text(label, 100)),
        );
    let wrap = |body: Stateful<Div>| {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(body)
    };
    let Some(s) = live_recovery(app, host) else {
        return wrap(body.child(help("Recovery is not available on the current host.")));
    };
    let Some(policy) = &s.policy else {
        return wrap(body.child(help("Waiting for this host’s recovery policy…")));
    };
    let enabled = s.mutation.is_none();
    let mut policy_section = div()
        .flex()
        .flex_none()
        .flex_col()
        .gap_1()
        .child(heading("Recovery Policy"))
        .child(help(
            "Choose how saved conversations resume after the host restarts.",
        ));
    for (id, option, label, description) in [
        (
            "batch",
            ResumePolicy::DefaultNativeBatch,
            "Native batch review (default)",
            "Review saved conversations together, then resume eligible tabs.",
        ),
        (
            "lazy",
            ResumePolicy::LazyOnSelect,
            "Resume on intentional tab click",
            "Resume a saved conversation only when you select its stopped tab.",
        ),
        (
            "off",
            ResumePolicy::Off,
            "Manual only",
            "Leave stopped tabs for manual recovery.",
        ),
    ] {
        let (host, conn) = (host.to_owned(), s.conn.clone());
        let selected = policy.policy == option;
        policy_section = policy_section.child(crate::widgets::action_button_with_style(
            cx,
            stable_elem_id("recovery-policy", &[id]),
            div()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(heading(label))
                .child(help(description)),
            enabled && !selected,
            |b| {
                b.debug_selector(|| format!("recovery-policy:{id}"))
                    .flex_none()
                    .px_2()
                    .py_1p5()
                    .text_sm()
                    .bg(rgb(if selected { 0x30456b } else { 0x1b1e23 }))
                    .when(selected, |b| b.text_color(rgb(0xdef0ff)))
                    .when(enabled && !selected, |b| b.hover(|s| s.bg(rgb(0x394354))))
                    .when(!enabled && !selected, |b| b.text_color(rgb(0xb6bbc1)))
            },
            move |this, _, _| {
                if this.active_host_id() == host {
                    mutate_recovery(
                        this,
                        &host,
                        &conn,
                        Mutation::Policy,
                        Command::SetPolicy(ResumePolicySetParams {
                            policy: Some(option),
                            ..policy_patch()
                        }),
                    );
                }
            },
        ));
    }
    let mut body = body
        .child(policy_section)
        .when(!enabled || s.policy_req.is_some(), |b| {
            b.child(
                help(if !enabled {
                    "Saving changes…"
                } else {
                    "Refreshing host policy…"
                })
                .debug_selector(|| "recovery-settings-waiting".into())
                .flex_none(),
            )
        });
    if remote {
        let (host, conn) = (host.to_owned(), s.conn.clone());
        let approved = policy.remote_auto_resume_approved;
        let action = crate::widgets::action_button_with_style(
            cx,
            "recovery-remote-approval",
            if approved {
                "Require Explicit Click"
            } else {
                "Allow Automatic Recovery"
            },
            enabled,
            |b| {
                recovery_settings_action(b, enabled)
                    .debug_selector(|| "recovery-remote-approval".into())
            },
            move |this, _, _| {
                if this.active_host_id() == host {
                    mutate_recovery(
                        this,
                        &host,
                        &conn,
                        Mutation::Policy,
                        Command::SetPolicy(ResumePolicySetParams {
                            remote_auto_resume_approved: Some(!approved),
                            ..policy_patch()
                        }),
                    );
                }
            },
        );
        body = body.child(
            recovery_settings_row()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(heading("Automatic Recovery"))
                        .child(help(if approved {
                            "Allowed on this remote host."
                        } else {
                            "Requires explicit action on this remote host."
                        })),
                )
                .child(action),
        );
    }
    let (host_key, conn) = (host.to_owned(), s.conn.clone());
    let can_change_auto_link = enabled && s.policy_req.is_none();
    let auto_link = crate::widgets::action_button_with_style(
        cx,
        "recovery-autolink",
        if policy.hook_consent.auto_link_future_detected {
            "Disable"
        } else {
            "Enable"
        },
        can_change_auto_link,
        |b| {
            recovery_settings_action(b, can_change_auto_link)
                .debug_selector(|| "recovery-autolink".into())
        },
        move |this, _, _| {
            if this.active_host_id() != host_key {
                return;
            }
            if let Some(mut consent) = live_recovery(this, &host_key)
                .filter(|s| s.conn == conn)
                .and_then(|s| s.policy.as_ref())
                .map(|p| p.hook_consent.clone())
            {
                consent.auto_link_future_detected = !consent.auto_link_future_detected;
                mutate_recovery(
                    this,
                    &host_key,
                    &conn,
                    Mutation::Policy,
                    Command::SetPolicy(ResumePolicySetParams {
                        hook_consent: Some(consent),
                        ..policy_patch()
                    }),
                );
            }
        },
    );
    body = body.child(
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading("Resume Hooks"))
            .child(help(
                "Hooks let DDG reopen saved conversations for each provider.",
            ))
            .child(
                recovery_settings_row()
                    .bg(rgb(0x1b1e23))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(heading("Auto-link on Detection"))
                            .child(help(if policy.hook_consent.auto_link_future_detected {
                                "On"
                            } else {
                                "Off"
                            })),
                    )
                    .child(auto_link),
            ),
    );
    let mut hooks = div()
        .flex()
        .flex_none()
        .flex_col()
        .debug_selector(|| "recovery-settings-hooks".into());
    for preset in &BUILTIN_AGENT_PRESETS {
        let state = s.hook(preset.id).map(|p| p.state);
        let mut row = recovery_settings_row().child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .gap_2()
                .child(heading(preset.label))
                .child(help(state.map_or("Status unavailable", hook_state))),
        );
        if let Some(state) = state.filter(|state| *state != ResumeHookState::ManualPickerOnly) {
            let (host, conn, provider) = (host.to_owned(), s.conn.clone(), preset.id.to_owned());
            let installed = state == ResumeHookState::Installed;
            let can_change = enabled
                && matches!(
                    state,
                    ResumeHookState::Installed
                        | ResumeHookState::NotInstalled
                        | ResumeHookState::Conflict
                );
            row = row.child(crate::widgets::action_button_with_style(
                cx,
                stable_elem_id("recovery-hook", &[preset.id]),
                if installed { "Uninstall" } else { "Install" },
                can_change,
                |b| {
                    recovery_settings_action(b, can_change)
                        .debug_selector(|| format!("recovery-hook:{}", preset.id))
                },
                move |this, _, _| {
                    if this.active_host_id() != host {
                        return;
                    }
                    if installed {
                        mutate_recovery(
                            this,
                            &host,
                            &conn,
                            Mutation::Hooks,
                            Command::Uninstall(ResumeHooksUninstallParams {
                                providers: vec![provider.clone()],
                                revoke_consent: true,
                            }),
                        );
                    } else {
                        install_links(this, &host, &conn, vec![provider.clone()], true, false);
                    }
                },
            ));
        }
        hooks = hooks.child(row);
    }
    wrap(body.child(hooks))
}

fn recovery_settings_row() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_2()
        .py_1p5()
        .border_b_1()
        .border_color(rgb(0x323740))
}

fn recovery_settings_action(button: Stateful<Div>, enabled: bool) -> Stateful<Div> {
    button
        .flex_none()
        .px_2()
        .py_1()
        .bg(rgb(0x252a31))
        .when(enabled, |b| b.hover(|s| s.bg(rgb(0x394354))))
        .when(!enabled, |b| b.text_color(rgb(0x9298a0)))
}
