use super::{
    COUNTDOWN, RecoveryHost,
    model::{
        HostRecovery, Mutation, Presentation, ReplyEffect, automatic_allowed, can_link,
        recovery_tab, recovery_targets, shell_candidate,
    },
};
use crate::{
    TabRuntimeState,
    host_bridge::{RecoveryCommand as Command, RecoveryConnection, RecoveryReply as Reply},
};
use ddg_agents_proto::host::{
    RecoveryCancelParams, RecoverySnapshotParams, RecoveryStartIntent, RecoveryStartParams,
    RecoveryTarget, ResumeAvailability, ResumeHooksInstallParams, ResumeHooksStatusParams,
    ResumePolicy, ResumePolicyGetParams, ResumeTrigger, TabResumeParams,
};
use gpui::{Context, Window, px};
use std::time::Duration;

use ddg_agents_transport::{ConnectionState, HostTransport};
#[cfg(all(target_os = "macos", not(test)))]
fn unlocked() -> bool {
    unsafe extern "C" {
        fn ddg_recovery_window_unlocked() -> bool;
    }
    // SAFETY: the platform helper reads the current console session; no retained pointers.
    unsafe { ddg_recovery_window_unlocked() }
}

#[cfg(test)]
fn unlocked() -> bool {
    true
}

// Native has no portable lock-state API. Fail closed rather than start on a locked session.
#[cfg(all(not(target_os = "macos"), not(test)))]
fn unlocked() -> bool {
    false
}

pub(super) fn recovery_foreground<H: RecoveryHost>(app: &H, window: &Window) -> bool {
    app.window_active()
        && (cfg!(test) || window.is_window_active())
        && unlocked()
        && window.viewport_size().width > px(0.)
        && window.viewport_size().height > px(0.)
        && app.recovery_state().close.is_none()
        && !app.has_blocking_overlay()
        && !app.has_peek_or_plugin_overlay()
}

pub(crate) fn pause_recovery<H: RecoveryHost>(app: &mut H) {
    let presentation = app.recovery_state_mut().presentation.take();
    if let Some(p) = presentation
        && let Some(host) = app.recovery_state_mut().hosts.get_mut(&p.host)
        && host.conn == p.conn
        && host.epoch() == Some(&p.epoch)
    {
        host.batch.paused = true;
    }
    app.recovery_state_mut().tick = None;
}

pub(super) fn live_recovery<'a, H: RecoveryHost>(
    app: &'a H,
    host: &str,
) -> Option<&'a HostRecovery> {
    let state = app.recovery_state().hosts.get(host)?;
    (app.recovery_connection(host).as_ref() == Some(&state.conn)).then_some(state)
}

pub(crate) fn recovery_connection_changed<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    state: &ConnectionState,
) {
    let conn = match state {
        ConnectionState::Connected { host_id, .. } => app
            .recovery_connection(host)
            .filter(|c| c.host_id() == host_id),
        _ => None,
    };
    if conn.as_ref() == app.recovery_state().hosts.get(host).map(|s| &s.conn) {
        return;
    }
    if app.recovery_state_mut().close.take().is_some() {
        app.set_recovery_notice(Some(
            "Connection changed before cancellation was confirmed. Reconnect and retry closing."
                .into(),
        ));
    }
    if app
        .recovery_state()
        .presentation
        .as_ref()
        .is_some_and(|p| p.host == host)
    {
        pause_recovery(app);
    }
    let old = app.recovery_state_mut().hosts.remove(host);
    let Some(conn) = conn else {
        // Keep the previous epoch's local cancel/one-shot state across a reconnect.
        if let Some(mut old) = old {
            old.cancel_req = None;
            app.recovery_state_mut().hosts.insert(host.into(), old);
        }
        return;
    };
    let mut s = HostRecovery::new(conn.clone());
    if let Some(old) = old.filter(|s| s.conn.host_id() == conn.host_id()) {
        s.batch = old.batch;
        s.batch.paused |= s.batch.presented_any;
        s.batch.displayed = false;
        s.snapshot = old.snapshot.map(|mut snapshot| {
            snapshot.candidates.clear();
            snapshot
        });
        s.batch.cancelled = s.snapshot.as_ref().is_some_and(|snap| snap.cancelled);
        s.lazy = old.lazy;
    }
    s.policy_req = app.send_recovery(host, &conn, Command::Policy(ResumePolicyGetParams {}));
    s.hooks_req = app.send_recovery(host, &conn, Command::Hooks(ResumeHooksStatusParams {}));
    app.recovery_state_mut().hosts.insert(host.into(), s);
    refresh_recovery_snapshot(app, host);
}

pub(crate) fn refresh_recovery_snapshot<H: RecoveryHost>(app: &mut H, host: &str) {
    let Some(s) = app.recovery_state_mut().hosts.get_mut(host) else {
        return;
    };
    if s.snapshot_req.is_some() || s.mutation.is_some() || s.cancel_req.is_some() {
        s.snapshot_dirty = true;
        return;
    }
    let conn = s.conn.clone();
    let id = app.send_recovery(host, &conn, Command::Snapshot(RecoverySnapshotParams {}));
    app.recovery_state_mut()
        .hosts
        .get_mut(host)
        .unwrap()
        .snapshot_req = id;
}

pub(super) fn mutate_recovery<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: &RecoveryConnection,
    kind: Mutation,
    cmd: Command,
) -> bool {
    let Some(s) = app
        .recovery_state_mut()
        .hosts
        .get_mut(host)
        .filter(|s| s.conn == *conn)
    else {
        return false;
    };
    if s.mutation.is_some() || s.cancel_req.is_some() {
        return false;
    }
    let Some(id) = app.send_recovery(host, conn, cmd) else {
        return false;
    };
    let s = app.recovery_state_mut().hosts.get_mut(host).unwrap();
    s.mutation = Some((id, kind));
    s.error = None;
    // Reads initiated before writes cannot overwrite the new state.
    s.snapshot_req = None;
    s.snapshot_dirty = false;
    s.policy_req = None;
    s.hooks_req = None;
    true
}

pub(crate) fn recovery_reply<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: RecoveryConnection,
    id: u64,
    reply: Result<Reply, String>,
) {
    let effects = app
        .recovery_state_mut()
        .accept_reply(host, &conn, id, reply);
    for effect in effects {
        match effect {
            ReplyEffect::Notice(message) => app.set_recovery_notice(Some(message)),
            ReplyEffect::FetchPolicy => fetch_policy(app, host, &conn),
            ReplyEffect::FetchHooks => fetch_hooks(app, host, &conn),
            ReplyEffect::FillMissingReads => {
                let state = &app.recovery_state().hosts[host];
                let need_policy = state.policy.is_none() && state.policy_req.is_none();
                let need_hooks = state.hooks.is_none() && state.hooks_req.is_none();
                if need_policy {
                    fetch_policy(app, host, &conn);
                }
                if need_hooks {
                    fetch_hooks(app, host, &conn);
                }
            }
            ReplyEffect::RefreshSnapshot => refresh_recovery_snapshot(app, host),
        }
    }
}

fn fetch_policy<H: RecoveryHost>(app: &mut H, host: &str, conn: &RecoveryConnection) {
    let id = app.send_recovery(host, conn, Command::Policy(ResumePolicyGetParams {}));
    app.recovery_state_mut()
        .hosts
        .get_mut(host)
        .unwrap()
        .policy_req = id;
}

fn fetch_hooks<H: RecoveryHost>(app: &mut H, host: &str, conn: &RecoveryConnection) {
    let id = app.send_recovery(host, conn, Command::Hooks(ResumeHooksStatusParams {}));
    app.recovery_state_mut()
        .hosts
        .get_mut(host)
        .unwrap()
        .hooks_req = id;
}

pub(super) fn remote_automatic<H: RecoveryHost>(app: &H, host: &str, s: &HostRecovery) -> bool {
    let remote = app
        .machine(host)
        .is_none_or(|m| !matches!(m.profile.transport, HostTransport::Local { .. }));
    automatic_allowed(
        remote,
        s.policy
            .as_ref()
            .is_some_and(|p| p.remote_auto_resume_approved),
    )
}

pub(super) fn start_recovery<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: &RecoveryConnection,
    epoch: &str,
    window: &Window,
    displayed: &[RecoveryTarget],
    intent: RecoveryStartIntent,
) {
    if !recovery_foreground(app, window) || app.active_host_id() != host {
        return;
    }
    let Some(s) = live_recovery(app, host).filter(|s| {
        s.conn == *conn
            && s.batch.displayed
            && !s.batch.submitted
            && s.mutation.is_none()
            && s.snapshot_req.is_none()
            && s.active_epoch(ResumePolicy::DefaultNativeBatch) == Some(epoch)
    }) else {
        return;
    };
    if intent == RecoveryStartIntent::Countdown
        && (s.batch.paused || !remote_automatic(app, host, s))
    {
        return;
    }
    let targets = recovery_targets(app.machine(host), s);
    if targets.is_empty() || targets != displayed {
        return;
    }
    pause_recovery(app);
    let (cols, rows) = app.viewport_grid();
    if mutate_recovery(
        app,
        host,
        conn,
        Mutation::Start,
        Command::Start(RecoveryStartParams {
            recovery_epoch: epoch.into(),
            intent,
            targets,
            cols,
            rows,
            default_size: false,
        }),
    ) {
        app.recovery_state_mut()
            .hosts
            .get_mut(host)
            .unwrap()
            .batch
            .submitted = true;
    }
}

pub(super) fn cancel_recovery<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: &RecoveryConnection,
    epoch: &str,
) -> bool {
    pause_recovery(app);
    let Some(s) = app
        .recovery_state_mut()
        .hosts
        .get_mut(host)
        .filter(|s| s.conn == *conn && s.epoch() == Some(epoch))
    else {
        return false;
    };
    if s.cancel_req.is_some() {
        return true;
    }
    let Some(id) = app.send_recovery(
        host,
        conn,
        Command::Cancel(RecoveryCancelParams {
            recovery_epoch: epoch.into(),
        }),
    ) else {
        return false;
    };
    let s = app.recovery_state_mut().hosts.get_mut(host).unwrap();
    s.cancel_req = Some(id);
    s.snapshot_req = None;
    s.batch.cancelled = true;
    true
}

pub(crate) fn hold_recovery_close<H: RecoveryHost>(app: &mut H, quit: bool) -> bool {
    pause_recovery(app);
    let targets: Vec<_> = app
        .recovery_state()
        .hosts
        .iter()
        .filter_map(|(host, s)| {
            let snapshot = s.snapshot.as_ref()?;
            ((s.batch.presented_any || s.batch.submitted) && !snapshot.cancelled).then(|| {
                (
                    host.clone(),
                    s.conn.clone(),
                    snapshot.recovery_epoch.clone(),
                )
            })
        })
        .collect();
    if targets.is_empty() {
        return false;
    }
    let mut ok = true;
    for (host, conn, epoch) in targets {
        if let Some(epoch) = epoch {
            ok &= cancel_recovery(app, &host, &conn, &epoch);
        }
    }
    if ok {
        app.recovery_state_mut().close = Some(quit);
    } else {
        app.set_recovery_notice(Some(
            "Reconnect to confirm cancellation of recovery before closing.".into(),
        ));
    }
    true
}

pub(crate) fn finish_recovery_close<H: RecoveryHost>(
    app: &mut H,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if app
        .recovery_state()
        .hosts
        .values()
        .any(|s| s.cancel_req.is_some())
    {
        return;
    }
    if let Some(quit) = app.recovery_state_mut().close.take() {
        app.close_window_or_quit(quit, window, cx);
    }
}

pub(super) fn confirm_presentation<H: RecoveryHost>(
    app: &mut H,
    host: String,
    conn: RecoveryConnection,
    epoch: String,
    targets: Vec<RecoveryTarget>,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    if !recovery_foreground(app, window) || app.active_host_id() != host {
        return;
    }
    let Some(s) = live_recovery(app, &host).filter(|s| {
        s.conn == conn
            && !s.batch.displayed
            && s.active_epoch(ResumePolicy::DefaultNativeBatch) == Some(&epoch)
    }) else {
        return;
    };
    if targets.is_empty()
        || recovery_targets(app.machine(&host), s) != targets
        || s.mutation.is_some()
        || s.snapshot_req.is_some()
    {
        return;
    }
    let deadline = (!s.batch.paused && remote_automatic(app, &host, s))
        .then(|| cx.background_executor().now() + COUNTDOWN);
    let batch = &mut app.recovery_state_mut().hosts.get_mut(&host).unwrap().batch;
    batch.displayed = true;
    batch.presented_any = true;
    let tick = deadline.map(|deadline| {
        cx.spawn_in(window, {
            let host = host.clone();
            let conn = conn.clone();
            let epoch = epoch.clone();
            let targets = targets.clone();
            async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    let keep = this
                        .update_in(cx, |this, window, cx| {
                            let valid = recovery_foreground(this, window)
                                && this.active_host_id() == host
                                && live_recovery(this, &host).is_some_and(|s| {
                                    s.conn == conn
                                        && !s.batch.paused
                                        && s.mutation.is_none()
                                        && s.active_epoch(ResumePolicy::DefaultNativeBatch)
                                            == Some(&epoch)
                                        && remote_automatic(this, &host, s)
                                        && recovery_targets(this.machine(&host), s) == targets
                                });
                            if !valid {
                                pause_recovery(this);
                            } else if cx.background_executor().now() >= deadline {
                                start_recovery(
                                    this,
                                    &host,
                                    &conn,
                                    &epoch,
                                    window,
                                    &targets,
                                    RecoveryStartIntent::Countdown,
                                );
                            }
                            cx.notify();
                            valid && cx.background_executor().now() < deadline
                        })
                        .unwrap_or(false);
                    if !keep {
                        break;
                    }
                }
            }
        })
    });
    app.recovery_state_mut().presentation = Some(Presentation {
        host,
        conn,
        epoch,
        targets,
        deadline,
    });
    app.recovery_state_mut().tick = tick;
    cx.notify();
}

pub(super) fn request_tab_resume<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    tab_id: &str,
    window: &Window,
    trigger: ResumeTrigger,
    shown: Option<(&RecoveryConnection, u64, u64)>,
) -> bool {
    if !recovery_foreground(app, window) || host != app.active_host_id() {
        return false;
    }
    let Some(s) =
        live_recovery(app, host).filter(|s| s.policy.is_some() && !s.batch.displayed_for_review())
    else {
        return false;
    };
    let Some((_, tab)) = recovery_tab(app.machine(host), tab_id)
        .filter(|(_, t)| t.runtime == TabRuntimeState::StoppedAfterReboot)
    else {
        return false;
    };
    let Some(summary) = tab
        .resume
        .as_ref()
        .filter(|r| r.availability == ResumeAvailability::Ready)
    else {
        return false;
    };
    let key = (tab.id.clone(), tab.run_generation, summary.binding_rev);
    if shown.is_some_and(|(conn, generation, rev)| {
        *conn != s.conn || generation != key.1 || rev != key.2
    }) {
        return false;
    }
    let epoch = if trigger == ResumeTrigger::LazyOnSelect {
        let Some(epoch) = s.active_epoch(ResumePolicy::LazyOnSelect) else {
            return false;
        };
        if !remote_automatic(app, host, s)
            || s.lazy.contains(&key)
            || summary.auto_resume_excluded
            || !recovery_targets(app.machine(host), s)
                .iter()
                .any(|t| t.tab_id == tab_id)
        {
            return false;
        }
        Some(epoch.to_owned())
    } else {
        None
    };
    let conn = s.conn.clone();
    let (cols, rows) = tab.size;
    let started = mutate_recovery(
        app,
        host,
        &conn,
        Mutation::Resume,
        Command::Resume(TabResumeParams {
            tab_id: key.0.clone(),
            expected_run_generation: key.1,
            expected_binding_rev: key.2,
            cols,
            rows,
            default_size: false,
            trigger,
            recovery_epoch: epoch,
        }),
    );
    if started && trigger == ResumeTrigger::LazyOnSelect {
        app.recovery_state_mut()
            .hosts
            .get_mut(host)
            .unwrap()
            .lazy
            .insert(key);
    }
    started
}

pub(crate) fn recovery_review_has_input<H: RecoveryHost>(app: &H) -> bool {
    live_recovery(app, app.active_host_id()).is_some_and(|s| {
        s.batch.displayed_for_review() && s.active_epoch(ResumePolicy::DefaultNativeBatch).is_some()
    }) && !app.has_blocking_overlay()
}

pub(crate) fn try_lazy_resume<H: RecoveryHost>(app: &mut H, id: &str, window: &Window) -> bool {
    let host = app.active_host_id().to_owned();
    request_tab_resume(app, &host, id, window, ResumeTrigger::LazyOnSelect, None)
}

pub(crate) fn recovery_presets<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: &RecoveryConnection,
    found: Vec<String>,
) {
    if let Some(s) = app
        .recovery_state_mut()
        .hosts
        .get_mut(host)
        .filter(|s| s.conn == *conn)
    {
        s.detected = found;
    }
}

pub(super) fn install_links<H: RecoveryHost>(
    app: &mut H,
    host: &str,
    conn: &RecoveryConnection,
    providers: Vec<String>,
    grant: bool,
    auto: bool,
) -> bool {
    !providers.is_empty()
        && mutate_recovery(
            app,
            host,
            conn,
            Mutation::Hooks,
            Command::Install(ResumeHooksInstallParams {
                providers,
                grant_consent: grant,
                auto_link_future_detected: auto.then_some(true),
            }),
        )
}

pub(crate) fn maybe_auto_link<H: RecoveryHost>(app: &mut H, window: &Window) {
    if !recovery_foreground(app, window) || recovery_review_has_input(app) {
        return;
    }
    let host = app.active_host_id().to_owned();
    let Some(id) = app.focused_tab_id() else {
        return;
    };
    let Some(key) = shell_candidate(app.machine(&host), id) else {
        return;
    };
    let Some(s) = live_recovery(app, &host).filter(|s| {
        !s.jit_attempted.contains(&key)
            && !s.dismissed.contains(&key)
            && s.hooks
                .as_ref()
                .is_some_and(|hooks| hooks.auto_link_future_detected)
            && s.hook(&key.2).is_some_and(can_link)
    }) else {
        return;
    };
    let conn = s.conn.clone();
    // The host verifies the executable and version before any config merge.
    if install_links(app, &host, &conn, vec![key.2.clone()], false, false) {
        app.recovery_state_mut()
            .hosts
            .get_mut(&host)
            .unwrap()
            .jit_attempted
            .insert(key);
    }
}
