use super::*;
use crate::host_bridge::{RecoveryCommand as Command, RecoveryConnection, RecoveryReply as Reply};
use ddg_agents_proto::host::{
    RecoveryCancelParams, RecoveryCandidate, RecoverySnapshotParams, RecoverySnapshotResult,
    RecoveryStartIntent, RecoveryStartParams, RecoveryTarget, ResumeAvailability, ResumeHookProviderStatus,
    ResumeHookState, ResumeHooksInstallParams, ResumeHooksStatusParams, ResumeHooksStatusResult,
    ResumeHooksUninstallParams, ResumePolicy, ResumePolicyGetParams, ResumePolicyGetResult,
    ResumePolicySetParams, ResumeTrigger, TabResumeParams,
    TabSetResumeExcludedParams,
};
use ddg_agents_transport::presets::BUILTIN_AGENT_PRESETS;

const COUNTDOWN: Duration = Duration::from_secs(10);

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod recovery_tests;

#[derive(Default)]
pub(super) struct RecoveryUi {
    hosts: HashMap<String, HostRecovery>,
    presentation: Option<Presentation>,
    close: Option<bool>, // true: quit the application; false: close the window
}

struct HostRecovery {
    conn: RecoveryConnection,
    snapshot: Option<RecoverySnapshotResult>,
    policy: Option<ResumePolicyGetResult>,
    hooks: Option<ResumeHooksStatusResult>,
    snapshot_req: Option<u64>,
    snapshot_dirty: bool,
    policy_req: Option<u64>,
    hooks_req: Option<u64>,
    mutation: Option<(u64, Mutation)>,
    cancel_req: Option<u64>,
    error: Option<String>,
    batch: Batch,
    lazy: HashSet<(TabId, u64, u64)>,
    detected: Vec<String>,
    jit_attempted: HashSet<(TabId, u64, String)>,
    dismissed: HashSet<(TabId, u64, String)>,
}

#[derive(Clone, Copy)]
enum Mutation {
    Start,
    Resume,
    Exclude,
    Policy,
    Hooks,
}

#[derive(Default)]
struct Batch {
    skipped: HashSet<TabId>,
    displayed: bool,
    presented_any: bool,
    paused: bool,
    submitted: bool,
    cancelled: bool,
}

impl Batch {
    fn displayed_for_review(&self) -> bool {
        self.displayed && !self.cancelled && !self.submitted
    }
}

struct Presentation {
    host: String,
    conn: RecoveryConnection,
    epoch: String,
    targets: Vec<RecoveryTarget>,
    deadline: Option<Instant>,
    _tick: Option<Task<()>>,
}

impl HostRecovery {
    fn new(conn: RecoveryConnection) -> Self {
        Self {
            conn,
            snapshot: None,
            policy: None,
            hooks: None,
            snapshot_req: None,
            snapshot_dirty: false,
            policy_req: None,
            hooks_req: None,
            mutation: None,
            cancel_req: None,
            error: None,
            batch: Batch::default(),
            lazy: HashSet::new(),
            detected: vec![],
            jit_attempted: HashSet::new(),
            dismissed: HashSet::new(),
        }
    }

    fn epoch(&self) -> Option<&str> {
        self.snapshot.as_ref()?.recovery_epoch.as_deref()
    }

    fn active_epoch(&self, policy: ResumePolicy) -> Option<&str> {
        let snapshot = self.snapshot.as_ref()?;
        if snapshot.cancelled
            || self.batch.cancelled
            || snapshot.policy != policy
            || self.policy.as_ref()?.policy != policy
        {
            return None;
        }
        self.epoch()
    }

    fn hook(&self, provider: &str) -> Option<&ResumeHookProviderStatus> {
        self.hooks
            .as_ref()?
            .providers
            .iter()
            .find(|p| p.provider == provider)
    }
}

fn target(candidate: &RecoveryCandidate) -> Option<RecoveryTarget> {
    let summary = candidate.resume.as_ref()?;
    (summary.availability == ResumeAvailability::Ready && !summary.auto_resume_excluded).then(
        || RecoveryTarget {
            tab_id: candidate.tab_id.clone(),
            expected_run_generation: candidate.run_generation,
            expected_binding_rev: summary.binding_rev,
        },
    )
}

fn automatic_allowed(remote: bool, approved: bool) -> bool {
    !remote || approved
}

fn provider_label(id: &str) -> &str {
    BUILTIN_AGENT_PRESETS
        .iter()
        .find(|preset| preset.id == id)
        .map_or(id, |preset| preset.label)
}

fn hook_state(status: ResumeHookState) -> &'static str {
    match status {
        ResumeHookState::Installed => "Installed",
        ResumeHookState::NotInstalled => "Not installed",
        ResumeHookState::Conflict => "Conflict or unsupported version",
        ResumeHookState::BinaryNotFound => "Binary not found",
        ResumeHookState::ManualPickerOnly => "Manual picker only",
    }
}

fn can_link(status: &ResumeHookProviderStatus) -> bool {
    status.state == ResumeHookState::NotInstalled
}

fn policy_patch() -> ResumePolicySetParams {
    ResumePolicySetParams {
        policy: None,
        hook_consent: None,
        remote_auto_resume_approved: None,
    }
}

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

impl Desktop {
    fn recovery_foreground(&self, window: &Window) -> bool {
        self.window_active
            && (cfg!(test) || window.is_window_active())
            && unlocked()
            && window.viewport_size().width > px(0.)
            && window.viewport_size().height > px(0.)
            && self.recovery.close.is_none()
            && self.active_overlay.is_none()
            && self.peek.is_none()
            && self.plugin_tui_overlay.is_none()
    }

    pub(super) fn pause_recovery(&mut self) {
        if let Some(p) = self.recovery.presentation.take()
            && let Some(host) = self.recovery.hosts.get_mut(&p.host)
            && host.conn == p.conn
            && host.epoch() == Some(&p.epoch)
        {
            host.batch.paused = true;
        }
    }

    fn live_recovery(&self, host: &str) -> Option<&HostRecovery> {
        let state = self.recovery.hosts.get(host)?;
        (self.bridge.recovery_connection(host).as_ref() == Some(&state.conn)).then_some(state)
    }

    pub(super) fn recovery_connection_changed(&mut self, host: &str, state: &ConnectionState) {
        let conn = match state {
            ConnectionState::Connected { host_id, .. } => self
                .bridge
                .recovery_connection(host)
                .filter(|c| c.host_id() == host_id),
            _ => None,
        };
        if conn.as_ref() == self.recovery.hosts.get(host).map(|s| &s.conn) {
            return;
        }
        if self.recovery.close.take().is_some() {
            self.notice = Some("Connection changed before cancellation was confirmed. Reconnect and retry closing.".into());
        }
        if self
            .recovery
            .presentation
            .as_ref()
            .is_some_and(|p| p.host == host)
        {
            self.pause_recovery();
        }
        let old = self.recovery.hosts.remove(host);
        let Some(conn) = conn else {
            // Keep the previous epoch's local cancel/one-shot state across a reconnect.
            if let Some(mut old) = old {
                old.cancel_req = None;
                self.recovery.hosts.insert(host.into(), old);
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
        s.policy_req = self
            .bridge
            .recovery(host, &conn, Command::Policy(ResumePolicyGetParams {}));
        s.hooks_req = self
            .bridge
            .recovery(host, &conn, Command::Hooks(ResumeHooksStatusParams {}));
        self.recovery.hosts.insert(host.into(), s);
        self.refresh_recovery_snapshot(host);
    }

    pub(super) fn refresh_recovery_snapshot(&mut self, host: &str) {
        let Some(s) = self.recovery.hosts.get_mut(host) else {
            return;
        };
        if s.snapshot_req.is_some() || s.mutation.is_some() || s.cancel_req.is_some() {
            s.snapshot_dirty = true;
            return;
        }
        s.snapshot_req =
            self.bridge
                .recovery(host, &s.conn, Command::Snapshot(RecoverySnapshotParams {}));
    }

    fn mutate_recovery(
        &mut self,
        host: &str,
        conn: &RecoveryConnection,
        kind: Mutation,
        cmd: Command,
    ) -> bool {
        let Some(s) = self
            .recovery
            .hosts
            .get_mut(host)
            .filter(|s| s.conn == *conn)
        else {
            return false;
        };
        if s.mutation.is_some() || s.cancel_req.is_some() {
            return false;
        }
        let Some(id) = self.bridge.recovery(host, conn, cmd) else {
            return false;
        };
        s.mutation = Some((id, kind));
        s.error = None;
        // Reads initiated before writes cannot overwrite the new state.
        s.snapshot_req = None;
        s.snapshot_dirty = false;
        s.policy_req = None;
        s.hooks_req = None;
        true
    }

    pub(super) fn recovery_reply(
        &mut self,
        host: &str,
        conn: RecoveryConnection,
        id: u64,
        reply: Result<Reply, String>,
    ) {
        let Some(s) = self.recovery.hosts.get_mut(host).filter(|s| s.conn == conn) else {
            return;
        };
        if s.snapshot_req == Some(id) {
            s.snapshot_req = None;
            if std::mem::take(&mut s.snapshot_dirty) {
                self.refresh_recovery_snapshot(host);
                return;
            }
            if let Ok(Reply::Snapshot(next)) = reply
                && next.host_id == conn.host_id()
            {
                if s.epoch() != next.recovery_epoch.as_deref() {
                    s.batch = Batch::default();
                    s.lazy.clear();
                }
                s.batch.cancelled |= next.cancelled;
                s.snapshot = Some(next);
            } else {
                s.snapshot = None;
            }
            return;
        }
        if s.policy_req == Some(id) {
            s.policy_req = None;
            s.policy = match reply {
                Ok(Reply::Policy(p)) => Some(p),
                _ => None,
            };
            return;
        }
        if s.hooks_req == Some(id) {
            s.hooks_req = None;
            s.hooks = match reply {
                Ok(Reply::Hooks(h)) => Some(h),
                _ => None,
            };
            return;
        }
        if s.cancel_req == Some(id) {
            s.cancel_req = None;
            if !matches!(reply, Ok(Reply::Cancel(r)) if r.cancelled) {
                self.recovery.close = None;
                let message =
                    "The host did not confirm cancellation. Retry Cancel Recovery before closing.";
                s.error = Some(message.into());
                self.notice = Some(message.into());
                s.batch.cancelled = s.snapshot.as_ref().is_some_and(|snap| snap.cancelled);
            } else if let Some(snapshot) = &mut s.snapshot {
                snapshot.cancelled = true;
            }
            self.refresh_recovery_snapshot(host);
            return;
        }
        let Some((_, kind)) = s.mutation.take_if(|(request, _)| *request == id) else {
            return;
        };
        match reply {
            Ok(Reply::Start(result)) => {
                self.notice = Some(format!(
                    "Queued {} saved conversations. Unstarted conversations can still be cancelled.",
                    result.queued_tab_ids.len()
                ))
            }
            Ok(Reply::Resume(result)) => {
                let _ = result.tab;
            }
            Ok(Reply::Exclude(result)) => {
                let _ = result.resume;
            }
            Ok(Reply::SetPolicy(policy)) => s.policy = Some(policy),
            Ok(Reply::Install(hooks) | Reply::Uninstall(hooks)) => {
                s.hooks = Some(hooks);
                s.policy_req =
                    self.bridge
                        .recovery(host, &conn, Command::Policy(ResumePolicyGetParams {}));
            }
            Err(err) => {
                let message = format!(
                    "Recovery on this host: {}",
                    sanitize_display_text(&err, 180)
                );
                s.error = Some(message.clone());
                self.notice = Some(message);
            }
            _ => unreachable!("matched recovery command and reply"),
        }
        if matches!(kind, Mutation::Policy) {
            s.hooks_req =
                self.bridge
                    .recovery(host, &conn, Command::Hooks(ResumeHooksStatusParams {}));
        }
        if s.policy.is_none() && s.policy_req.is_none() {
            s.policy_req =
                self.bridge
                    .recovery(host, &conn, Command::Policy(ResumePolicyGetParams {}));
        }
        if s.hooks.is_none() && s.hooks_req.is_none() {
            s.hooks_req =
                self.bridge
                    .recovery(host, &conn, Command::Hooks(ResumeHooksStatusParams {}));
        }
        self.refresh_recovery_snapshot(host);
    }

    fn recovery_tab(&self, host: &str, id: &str) -> Option<(&RoomView, &TabView)> {
        self.machine(host)?
            .rooms
            .iter()
            .filter(|r| r.standard)
            .find_map(|r| {
                let tab = r
                    .tabs
                    .iter()
                    .find(|t| t.id == id && !t.plugin_owned && !t.closing)?;
                Some((r, tab))
            })
    }

    fn candidate_tab(&self, host: &str, c: &RecoveryCandidate) -> Option<(&RoomView, &TabView)> {
        let (room, tab) = self.recovery_tab(host, &c.tab_id)?;
        (room.id == c.room_id
            && tab.run_generation == c.run_generation
            && tab.runtime == TabRuntimeState::StoppedAfterReboot
            && c.resume.as_ref().map(|r| r.binding_rev)
                == tab.resume.as_ref().map(|r| r.binding_rev))
        .then_some((room, tab))
    }

    fn recovery_targets(&self, host: &str, s: &HostRecovery) -> Vec<RecoveryTarget> {
        s.snapshot
            .iter()
            .flat_map(|s| &s.candidates)
            .filter_map(|c| {
                let (_, tab) = self.candidate_tab(host, c)?;
                if s.batch.skipped.contains(&c.tab_id)
                    || tab.resume.as_ref().is_some_and(|r| r.auto_resume_excluded)
                {
                    return None;
                }
                if tab
                    .resume
                    .as_ref()
                    .is_none_or(|r| r.availability != ResumeAvailability::Ready)
                {
                    return None;
                }
                target(c)
            })
            .collect()
    }

    fn remote_automatic(&self, host: &str, s: &HostRecovery) -> bool {
        let remote = self
            .machine(host)
            .is_none_or(|m| !matches!(m.profile.transport, HostTransport::Local { .. }));
        automatic_allowed(
            remote,
            s.policy
                .as_ref()
                .is_some_and(|p| p.remote_auto_resume_approved),
        )
    }

    fn start_recovery(
        &mut self,
        host: &str,
        conn: &RecoveryConnection,
        epoch: &str,
        window: &Window,
        displayed: &[RecoveryTarget],
        intent: RecoveryStartIntent,
    ) {
        if !self.recovery_foreground(window) || self.active_host_id != host {
            return;
        }
        let Some(s) = self.live_recovery(host).filter(|s| {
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
            && (s.batch.paused || !self.remote_automatic(host, s))
        {
            return;
        }
        let targets = self.recovery_targets(host, s);
        if targets.is_empty() || targets != displayed {
            return;
        }
        self.pause_recovery();
        let (cols, rows) = self.viewport_grid;
        if self.mutate_recovery(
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
            self.recovery.hosts.get_mut(host).unwrap().batch.submitted = true;
        }
    }

    fn cancel_recovery(&mut self, host: &str, conn: &RecoveryConnection, epoch: &str) -> bool {
        self.pause_recovery();
        let Some(s) = self
            .recovery
            .hosts
            .get_mut(host)
            .filter(|s| s.conn == *conn && s.epoch() == Some(epoch))
        else {
            return false;
        };
        if s.cancel_req.is_some() {
            return true;
        }
        let Some(id) = self.bridge.recovery(
            host,
            conn,
            Command::Cancel(RecoveryCancelParams {
                recovery_epoch: epoch.into(),
            }),
        ) else {
            return false;
        };
        s.cancel_req = Some(id);
        s.snapshot_req = None;
        s.batch.cancelled = true;
        true
    }

    pub(super) fn hold_recovery_close(&mut self, quit: bool) -> bool {
        self.pause_recovery();
        let targets: Vec<_> = self
            .recovery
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
                ok &= self.cancel_recovery(&host, &conn, &epoch);
            }
        }
        if ok {
            self.recovery.close = Some(quit);
        } else {
            self.notice =
                Some("Reconnect to confirm cancellation of recovery before closing.".into());
        }
        true
    }

    pub(super) fn finish_recovery_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.recovery.hosts.values().any(|s| s.cancel_req.is_some()) {
            return;
        }
        if let Some(quit) = self.recovery.close.take() {
            if quit {
                cx.quit();
            } else {
                window.remove_window();
            }
        }
    }

    fn confirm_presentation(
        &mut self,
        host: String,
        conn: RecoveryConnection,
        epoch: String,
        targets: Vec<RecoveryTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.recovery_foreground(window) || self.active_host_id != host {
            return;
        }
        let Some(s) = self.live_recovery(&host).filter(|s| {
            s.conn == conn
                && !s.batch.displayed
                && s.active_epoch(ResumePolicy::DefaultNativeBatch) == Some(&epoch)
        }) else {
            return;
        };
        if targets.is_empty()
            || self.recovery_targets(&host, s) != targets
            || s.mutation.is_some()
            || s.snapshot_req.is_some()
        {
            return;
        }
        let deadline = (!s.batch.paused && self.remote_automatic(&host, s))
            .then(|| cx.background_executor().now() + COUNTDOWN);
        let batch = &mut self.recovery.hosts.get_mut(&host).unwrap().batch;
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
                                let valid = this.recovery_foreground(window)
                                    && this.active_host_id == host
                                    && this.live_recovery(&host).is_some_and(|s| {
                                        s.conn == conn
                                            && !s.batch.paused
                                            && s.mutation.is_none()
                                            && s.active_epoch(ResumePolicy::DefaultNativeBatch)
                                                == Some(&epoch)
                                            && this.remote_automatic(&host, s)
                                            && this.recovery_targets(&host, s) == targets
                                    });
                                if !valid {
                                    this.pause_recovery();
                                } else if cx.background_executor().now() >= deadline {
                                    this.start_recovery(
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
        self.recovery.presentation = Some(Presentation {
            host,
            conn,
            epoch,
            targets,
            deadline,
            _tick: tick,
        });
        cx.notify();
    }

    pub(super) fn recovery_view(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let host = self.active_host_id.clone();
        if self.recovery.presentation.as_ref().is_some_and(|p| {
            !self.recovery_foreground(window)
                || p.host != host
                || self.live_recovery(&host).is_none_or(|s| {
                    s.conn != p.conn
                        || s.mutation.is_some()
                        || s.active_epoch(ResumePolicy::DefaultNativeBatch) != Some(&p.epoch)
                        || self.recovery_targets(&host, s) != p.targets
                })
        }) {
            self.pause_recovery();
        }
        if !self.recovery_foreground(window) {
            return None;
        }
        let s = self.live_recovery(&host)?;
        let epoch = s.active_epoch(ResumePolicy::DefaultNativeBatch)?.to_owned();
        let conn = s.conn.clone();
        let targets = self.recovery_targets(&host, s);
        let mut eligible = Vec::new();
        let mut manual = Vec::new();
        let mut has_ready = false;
        for c in &s.snapshot.as_ref()?.candidates {
            let Some((room, tab)) = self.candidate_tab(&host, c) else {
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
                manual.push(row.child(summary.map_or(
                    "No saved binding",
                    |r| match r.availability {
                        ResumeAvailability::ManualPickerOnly => "Use the provider’s session picker",
                        ResumeAvailability::Stale => "Saved binding is stale",
                        _ => "Saved conversation is unavailable",
                    },
                )));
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
                            row.child(Self::action_button(
                                cx,
                                stable_elem_id("recovery-skip", &[&c.tab_id]),
                                if skipped {
                                    "Include this time"
                                } else {
                                    "Skip this time"
                                },
                                move |this, _, _| {
                                    this.pause_recovery();
                                    if let Some(s) =
                                        this.recovery.hosts.get_mut(&skip.0).filter(|s| {
                                            s.conn == skip.1 && s.epoch() == Some(&skip.2)
                                        })
                                    {
                                        if !s.batch.skipped.remove(&skip.3) {
                                            s.batch.skipped.insert(skip.3.clone());
                                        }
                                    }
                                },
                            ))
                        })
                        .child(Self::action_button(
                            cx,
                            stable_elem_id("recovery-exclude", &[&c.tab_id]),
                            if excluded {
                                "Remove permanent exclusion"
                            } else {
                                "Exclude from automatic recovery"
                            },
                            move |this, _, _| {
                                this.pause_recovery();
                                if this.live_recovery(&exclude.0).is_some_and(|s| {
                                    s.conn == exclude.1 && s.epoch() == Some(&exclude.2)
                                }) {
                                    this.mutate_recovery(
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
        let label = self.machine(&host)?.profile.label.clone();
        let pending = s.mutation.is_some() || s.snapshot_req.is_some();
        let submitted = s.batch.submitted;
        let displayed = s.batch.displayed;
        let status = if submitted {
            "Batch submitted. Cancel stops only unstarted conversations.".into()
        } else if targets.is_empty() {
            "No conversations selected".into()
        } else if !self.remote_automatic(&host, s) {
            "This host requires an explicit click".into()
        } else if let Some(deadline) = self.recovery.presentation.as_ref().and_then(|p| p.deadline)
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
                    this.confirm_presentation(args.0, args.1, args.2, args.3, window, cx);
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
                            this.pause_recovery();
                            cx.notify();
                        }))
                        .capture_key_down(cx.listener(|this, _, _, cx| {
                            this.pause_recovery();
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
                                    this.pause_recovery();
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
                                .child(Self::action_button_with_style(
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
                                        this.start_recovery(
                                            &host,
                                            &conn,
                                            &epoch,
                                            window,
                                            &targets,
                                            RecoveryStartIntent::OperatorClick,
                                        )
                                    },
                                ))
                                .child(Self::action_button(
                                    cx,
                                    "recovery-pause",
                                    "Pause",
                                    |this, _, _| this.pause_recovery(),
                                ))
                                .child(Self::action_button(
                                    cx,
                                    "recovery-cancel",
                                    "Cancel Recovery",
                                    move |this, _, _| {
                                        this.cancel_recovery(&cancel.0, &cancel.1, &cancel.2);
                                    },
                                )),
                        ),
                ),
        )
    }

    fn request_tab_resume(
        &mut self,
        host: &str,
        tab_id: &str,
        window: &Window,
        trigger: ResumeTrigger,
        shown: Option<(&RecoveryConnection, u64, u64)>,
    ) -> bool {
        if !self.recovery_foreground(window) || host != self.active_host_id {
            return false;
        }
        let Some(s) = self
            .live_recovery(host)
            .filter(|s| s.policy.is_some() && !s.batch.displayed_for_review())
        else {
            return false;
        };
        let Some((_, tab)) = self
            .recovery_tab(host, tab_id)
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
            if !self.remote_automatic(host, s)
                || s.lazy.contains(&key)
                || summary.auto_resume_excluded
                || !self
                    .recovery_targets(host, s)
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
        let started = self.mutate_recovery(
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
            self.recovery.hosts.get_mut(host).unwrap().lazy.insert(key);
        }
        started
    }

    pub(super) fn recovery_review_has_input(&self) -> bool {
        self.live_recovery(&self.active_host_id).is_some_and(|s| {
            s.batch.displayed_for_review()
                && s.active_epoch(ResumePolicy::DefaultNativeBatch).is_some()
        }) && self.active_overlay.is_none()
    }

    pub(super) fn try_lazy_resume(&mut self, id: &str, window: &Window) -> bool {
        self.request_tab_resume(
            &self.active_host_id.clone(),
            id,
            window,
            ResumeTrigger::LazyOnSelect,
            None,
        )
    }

    pub(super) fn recovery_presets(
        &mut self,
        host: &str,
        conn: &RecoveryConnection,
        found: Vec<String>,
    ) {
        if let Some(s) = self
            .recovery
            .hosts
            .get_mut(host)
            .filter(|s| s.conn == *conn)
        {
            s.detected = found;
        }
    }

    fn install_links(
        &mut self,
        host: &str,
        conn: &RecoveryConnection,
        providers: Vec<String>,
        grant: bool,
        auto: bool,
    ) -> bool {
        !providers.is_empty()
            && self.mutate_recovery(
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

    pub(super) fn recovery_link_offer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.recovery_foreground(window) {
            return None;
        }
        let host = &self.active_host_id;
        let s = self.live_recovery(host)?;
        let identity = s.conn.host_id().to_owned();
        if self.ui_prefs.dismissed_link_offers.contains(&identity)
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
            let (host, conn, providers) = (host.clone(), s.conn.clone(), providers.clone());
            row = row.child(Self::action_button(
                cx,
                id,
                label,
                move |this, window, _| {
                    if this.recovery_foreground(window)
                        && this.active_host_id == host
                        && this.install_links(&host, &conn, providers.clone(), true, auto)
                    {
                        this.ui_prefs
                            .dismissed_link_offers
                            .insert(conn.host_id().to_owned());
                        this.save_ui_prefs();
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
                    self.machine(host)?.profile.label
                ))
                .child(format!(
                    "Adds DDG capture to {details}. Records conversation IDs for future recovery."
                ))
                .child(row.child(Self::action_button(
                    cx,
                    "link-later",
                    "Later",
                    move |this, _, _| {
                        this.ui_prefs.dismissed_link_offers.insert(identity.clone());
                        this.save_ui_prefs();
                    },
                ))),
        )
    }

    fn shell_candidate(&self, host: &str, id: &str) -> Option<(TabId, u64, String)> {
        let (_, tab) = self.recovery_tab(host, id)?;
        if !tab.is_running() || tab.resume.is_some() || tab.argv0.is_some() {
            return None;
        }
        let fg = tab.activity.as_ref()?.foreground.as_ref()?;
        let preset = BUILTIN_AGENT_PRESETS.iter().find(|p| {
            p.detect_bin == fg.comm
                || fg
                    .script_hint
                    .as_deref()
                    .and_then(|x| std::path::Path::new(x).file_name())
                    .is_some_and(|name| name == p.detect_bin)
        })?;
        Some((tab.id.clone(), tab.run_generation, preset.id.into()))
    }

    pub(super) fn maybe_auto_link(&mut self, window: &Window) {
        if !self.recovery_foreground(window) || self.recovery_review_has_input() {
            return;
        }
        let host = self.active_host_id.clone();
        let Some(id) = self.room().and_then(RoomView::focused_tab_id) else {
            return;
        };
        let Some(key) = self.shell_candidate(&host, id) else {
            return;
        };
        let Some(s) = self.live_recovery(&host).filter(|s| {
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
        if self.install_links(&host, &conn, vec![key.2.clone()], false, false) {
            self.recovery
                .hosts
                .get_mut(&host)
                .unwrap()
                .jit_attempted
                .insert(key);
        }
    }

    pub(super) fn tab_recovery_banner(
        &self,
        host: &str,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let s = self.live_recovery(host).filter(|s| s.policy.is_some())?;
        let (_, tab) = self.recovery_tab(host, id)?;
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
                    banner.child(Self::action_button_with_style(
                        cx,
                        "tab-resume-saved",
                        label.clone(),
                        s.mutation.is_none(),
                        |b| b.bg(rgb(0x30456b)).hover(|s| s.bg(rgb(0x394f7a)))
                            .debug_selector(|| label),
                        move |this, window, _| {
                            this.request_tab_resume(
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
                ResumeAvailability::Stale => banner
                    .child("The saved binding is stale. Select the conversation in the provider."),
                ResumeAvailability::Unavailable => {
                    banner.child("The saved conversation is unavailable on this host.")
                }
            });
        }
        if tab.is_running() && tab.resume.is_some() {
            return Some(banner.child("Conversation linked"));
        }
        let key = self.shell_candidate(host, id)?;
        if s.dismissed.contains(&key) {
            return None;
        }
        let status = s.hook(&key.2)?;
        if status.state == ResumeHookState::Installed {
            return Some(banner.child("Installed · Applies on next run"));
        }
        if status.state == ResumeHookState::ManualPickerOnly {
            return Some(banner.child("Use the provider’s session picker."));
        }
        if !can_link(status) {
            return None;
        }
        let mut row = banner.child(format!("Link {} on this host?", provider_label(&key.2)));
        for (button, label, auto) in [
            ("hook-link", "Link", false),
            ("hook-auto-link", "Auto-link", true),
        ] {
            let (host, conn, key) = (host.to_owned(), s.conn.clone(), key.clone());
            row = row.child(Self::action_button(
                cx,
                button,
                label,
                move |this, window, _| {
                    if this.recovery_foreground(window)
                        && this.active_host_id == host
                        && this.shell_candidate(&host, &key.0).as_ref() == Some(&key)
                    {
                        this.install_links(&host, &conn, vec![key.2.clone()], true, auto);
                    }
                },
            ));
        }
        let (host, conn) = (host.to_owned(), s.conn.clone());
        Some(row.child(Self::action_button(
            cx,
            "hook-dismiss",
            "Dismiss",
            move |this, _, _| {
                if let Some(s) = this
                    .recovery
                    .hosts
                    .get_mut(&host)
                    .filter(|s| s.conn == conn)
                {
                    s.dismissed.insert(key.clone());
                }
            },
        )))
    }

    pub(super) fn recovery_settings_visible(&self) -> bool {
        self.live_recovery(&self.active_host_id)
            .is_some_and(|s| s.policy.is_some())
    }

    pub(super) fn recovery_settings(&self, cx: &mut Context<Self>) -> Div {
        let host = &self.active_host_id;
        let mut body = div()
            .id("recovery-settings")
            .overflow_y_scroll()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_2();
        let Some(s) = self.live_recovery(host) else {
            return div().child("Recovery is not available on the current host.");
        };
        let Some(policy) = &s.policy else {
            return div().child("Waiting for this host’s recovery policy.");
        };
        let label = self
            .machine(host)
            .map_or(host.as_str(), |m| m.profile.label.as_str());
        let enabled = s.mutation.is_none();
        body = body.child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("Recovery on {label}")),
        );
        for (id, option, label) in [
            (
                "batch",
                ResumePolicy::DefaultNativeBatch,
                "Native batch review (default)",
            ),
            (
                "lazy",
                ResumePolicy::LazyOnSelect,
                "Resume on intentional tab click",
            ),
            ("off", ResumePolicy::Off, "Manual only"),
        ] {
            let (host, conn) = (host.clone(), s.conn.clone());
            body = body.child(Self::action_button_with_style(
                cx,
                stable_elem_id("recovery-policy", &[id]),
                label,
                enabled && policy.policy != option,
                |b| {
                    b.when(policy.policy == option, |b| b.bg(rgb(0x30456b)))
                        .hover(|s| s.bg(rgb(0x394354)))
                },
                move |this, _, _| {
                    if this.active_host_id == host {
                        this.mutate_recovery(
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
        if self
            .machine(host)
            .is_some_and(|m| !matches!(m.profile.transport, HostTransport::Local { .. }))
        {
            let (host, conn) = (host.clone(), s.conn.clone());
            let approved = policy.remote_auto_resume_approved;
            body = body.child(Self::action_button_with_style(
                cx,
                "recovery-remote-approval",
                if approved {
                    "Require explicit click on this remote host"
                } else {
                    "Allow automatic recovery on this remote host"
                },
                enabled,
                |b| b.hover(|s| s.bg(rgb(0x394354))),
                move |this, _, _| {
                    if this.active_host_id == host {
                        this.mutate_recovery(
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
            ));
        }
        let (host_key, conn) = (host.clone(), s.conn.clone());
        body = body.child(Self::action_button_with_style(
            cx,
            "recovery-autolink",
            if policy.hook_consent.auto_link_future_detected {
                "Disable auto-link on detection"
            } else {
                "Enable auto-link on detection"
            },
            enabled && s.policy_req.is_none(),
            |b| b.hover(|s| s.bg(rgb(0x394354))),
            move |this, _, _| {
                if this.active_host_id != host_key {
                    return;
                }
                if let Some(mut consent) = this
                    .live_recovery(&host_key)
                    .filter(|s| s.conn == conn)
                    .and_then(|s| s.policy.as_ref())
                    .map(|p| p.hook_consent.clone())
                {
                    consent.auto_link_future_detected = !consent.auto_link_future_detected;
                    this.mutate_recovery(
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
        ));
        for preset in &BUILTIN_AGENT_PRESETS {
            let state = s.hook(preset.id).map(|p| p.state);
            let mut row = div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(format!(
                    "{} · {}",
                    preset.label,
                    state.map_or("Status unavailable", hook_state)
                ));
            if let Some(state) = state.filter(|state| *state != ResumeHookState::ManualPickerOnly) {
                let (host, conn, provider) = (host.clone(), s.conn.clone(), preset.id.to_owned());
                let installed = state == ResumeHookState::Installed;
                row = row.child(Self::action_button_with_style(
                    cx,
                    stable_elem_id("recovery-hook", &[preset.id]),
                    if installed { "Uninstall" } else { "Install" },
                    enabled
                        && matches!(
                            state,
                            ResumeHookState::Installed
                                | ResumeHookState::NotInstalled
                                | ResumeHookState::Conflict
                        ),
                    |b| b.hover(|s| s.bg(rgb(0x394354)))
                        .debug_selector(|| format!("recovery-hook:{}", preset.id)),
                    move |this, _, _| {
                        if this.active_host_id != host {
                            return;
                        }
                        if installed {
                            this.mutate_recovery(
                                &host,
                                &conn,
                                Mutation::Hooks,
                                Command::Uninstall(ResumeHooksUninstallParams {
                                    providers: vec![provider.clone()],
                                    revoke_consent: true,
                                }),
                            );
                        } else {
                            this.install_links(&host, &conn, vec![provider.clone()], true, false);
                        }
                    },
                ));
            }
            body = body.child(row);
        }
        div().flex().flex_col().min_h_0().child(body)
    }
}
