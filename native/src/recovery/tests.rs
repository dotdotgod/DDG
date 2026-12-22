use super::{
    COUNTDOWN,
    controller::{confirm_presentation, live_recovery, mutate_recovery},
    model::{Mutation, automatic_allowed, recovery_targets, target},
};
use crate::host_bridge::TestRecovery;
use crate::host_bridge::{RecoveryCommand as Command, RecoveryConnection, RecoveryReply as Reply};
use crate::tests::{headless::desktop, room_rec, tab_rec};
use crate::{ConnectionState, Desktop, RoomView, TabActivity, TabRuntimeState, TabView};
use ddg_agents_proto::host::RecoveryCancelResult;
use ddg_agents_proto::host::RecoveryStartIntent;
use ddg_agents_proto::host::{
    RecoveryCandidate, RecoverySnapshotResult, ResumeAvailability, ResumeHookProviderStatus,
    ResumeHookState, ResumeHooksStatusResult, ResumePolicy, ResumePolicyGetResult, ResumeTrigger,
    TabResumeSummary, TabSetResumeExcludedParams,
};
use gpui::{Context, Entity, Window};
use gpui::{TestAppContext, VisualTestContext};
use std::time::Duration;

fn session(
    policy: ResumePolicy,
    cx: &mut TestAppContext,
) -> (Entity<Desktop>, &mut VisualTestContext) {
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            window.activate_window();
            d.focus_ctl.window_active = true;
            let conn = RecoveryConnection::fixture();
            d.bridge.test_recovery = Some(TestRecovery {
                conn: conn.clone(),
                requests: Default::default(),
            });
            let state = ConnectionState::Connected {
                host_id: conn.host_id().into(),
                conn_id: 1,
                features: vec![ddg_agents_proto::host::FEATURE_AGENT_RESUME_V1.into()],
            };
            d.machines[0].conn_state = state.clone();
            d.recovery_connection_changed("local", &state);
            let s = d.recovery.hosts.get_mut("local").unwrap();
            let initial = d.bridge.test_recovery.as_ref().unwrap().requests.take();
            assert_eq!(initial.len(), 3);
            assert!(initial.iter().all(|(_, c)| matches!(
                c,
                Command::Policy(_) | Command::Snapshot(_) | Command::Hooks(_)
            )));
            let mut tab = tab_rec(1, false);
            tab.resume = Some(TabResumeSummary {
                provider: "opencode".into(),
                availability: ResumeAvailability::Ready,
                binding_rev: 7,
                auto_resume_excluded: false,
                reason: None,
            });
            let record = room_rec(1, vec![tab.clone()]);
            d.active_room_id = Some(record.id.clone());
            d.machines[0].rooms = vec![RoomView::from_record(
                &record,
                vec![TabView::from_record(&tab, (80, 24))],
            )];
            s.snapshot = Some(RecoverySnapshotResult {
                host_id: conn.host_id().into(),
                recovery_epoch: Some("e1".into()),
                cancelled: false,
                policy,
                candidates: vec![RecoveryCandidate {
                    tab_id: tab.id,
                    room_id: record.id,
                    run_generation: 1,
                    resume: tab.resume,
                }],
            });
            s.policy = Some(ResumePolicyGetResult {
                policy,
                hook_consent: Default::default(),
                remote_auto_resume_approved: false,
            });
            s.snapshot_req = None;
            s.policy_req = None;
            cx.notify();
        })
    });
    (view, cx)
}

fn present(d: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>) {
    let s = live_recovery(d, "local").unwrap();
    confirm_presentation(
        d,
        "local".into(),
        s.conn.clone(),
        "e1".into(),
        recovery_targets(d.machine("local"), s),
        window,
        cx,
    );
}

fn requests(d: &Desktop) -> Vec<(u64, Command)> {
    d.bridge.test_recovery.as_ref().unwrap().requests.take()
}

#[gpui::test]
fn countdown_starts_after_display_and_never_fires_after_blur(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::DefaultNativeBatch, cx);
    let clock = cx.executor();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            assert!(d.recovery.presentation.is_none());
            assert!(requests(d).is_empty());
            present(d, window, cx);
            assert_eq!(
                d.recovery.presentation.as_ref().unwrap().deadline,
                Some(clock.now() + COUNTDOWN)
            );
        })
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_secs(9));
    cx.run_until_parked();
    cx.update(|_, app| assert!(requests(view.read(app)).is_empty()));
    cx.deactivate_window();
    clock.advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.recovery.hosts["local"].batch.paused);
        assert!(requests(d).is_empty());
    });
}

#[gpui::test]
fn skip_is_local_and_exclusion_and_cancel_are_typed_requests(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::DefaultNativeBatch, cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            present(d, window, cx);
            let s = live_recovery(d, "local").unwrap();
            let t = recovery_targets(d.machine("local"), s).pop().unwrap();
            let conn = s.conn.clone();
            d.pause_recovery();
            d.recovery
                .hosts
                .get_mut("local")
                .unwrap()
                .batch
                .skipped
                .insert(t.tab_id.clone());
            assert!(recovery_targets(d.machine("local"), &d.recovery.hosts["local"]).is_empty());
            assert!(requests(d).is_empty());
            assert!(mutate_recovery(
                d,
                "local",
                &conn,
                Mutation::Exclude,
                Command::Exclude(TabSetResumeExcludedParams {
                    tab_id: t.tab_id,
                    expected_run_generation: t.expected_run_generation,
                    expected_binding_rev: t.expected_binding_rev,
                    auto_resume_excluded: true,
                })
            ));
            assert!(matches!(requests(d)[0].1, Command::Exclude(_)));
            assert!(d.hold_recovery_close(false));
            let sent = requests(d);
            assert!(matches!(sent[0].1, Command::Cancel(_)));
            d.recovery_reply(
                "local",
                conn,
                sent[0].0,
                Ok(Reply::Cancel(RecoveryCancelResult { cancelled: true })),
            );
            assert!(
                d.recovery.hosts["local"]
                    .active_epoch(ResumePolicy::DefaultNativeBatch)
                    .is_none()
            );
            assert!(!d.hold_recovery_close(false));
        })
    });
}

#[gpui::test]
fn lazy_only_on_explicit_selection_and_only_once(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::LazyOnSelect, cx);
    cx.update(|window, app| view.update(app, |d, cx| {
        let id = d.room().unwrap().focused_tab_id().unwrap().to_owned();
        let conn = live_recovery(d, "local").unwrap().conn.clone();
        d.focus_pane(&id, window);
        assert!(d.recovery_view(window, cx).is_none());
        assert!(requests(d).is_empty());
        assert!(d.try_lazy_resume(&id, window));
        let sent = requests(d);
        assert!(matches!(&sent[0].1, Command::Resume(p) if p.trigger == ResumeTrigger::LazyOnSelect && p.recovery_epoch.as_deref() == Some("e1")));
        d.recovery_reply("local", conn, sent[0].0, Err("fixture rejection".into()));
        assert!(!d.try_lazy_resume(&id, window));
        assert!(requests(d).iter().all(|(_, c)| !matches!(c, Command::Resume(_))));
    }));
}

#[gpui::test]
fn countdown_and_remote_resume_now_emit_distinct_intents(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::DefaultNativeBatch, cx);
    let clock = cx.executor();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            present(d, window, cx);
            assert!(requests(d).is_empty());
        })
    });
    cx.run_until_parked();
    clock.advance_clock(Duration::from_secs(11));
    cx.run_until_parked();
    cx.update(|window, app| view.update(app, |d, cx| {
        let sent = requests(d);
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].1, Command::Start(p) if p.intent == RecoveryStartIntent::Countdown && p.targets.len() == 1 && p.recovery_epoch == "e1"));
        let s = d.recovery.hosts.get_mut("local").unwrap();
        s.batch = Default::default();
        s.mutation = None;
        d.machines[0].profile.transport = ddg_agents_transport::HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
        present(d, window, cx);
        assert!(d.recovery.presentation.as_ref().unwrap().deadline.is_none());
    }));
    clock.advance_clock(Duration::from_secs(11));
    cx.run_until_parked();
    cx.update(|_, app| assert!(requests(view.read(app)).is_empty()));
    let button = cx.debug_bounds("recovery-now").expect("Resume Now visible");
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        let sent = requests(view.read(app));
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].1, Command::Start(p)
            if p.intent == RecoveryStartIntent::OperatorClick
                && p.targets.len() == 1 && p.recovery_epoch == "e1"));
    });
}

#[gpui::test]
fn older_host_has_no_recovery_ui_or_requests(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.recovery_connection_changed(
                "local",
                &ConnectionState::Connected {
                    host_id: "old-fixture".into(),
                    conn_id: 1,
                    features: vec![],
                },
            );
            assert!(d.recovery.hosts.is_empty());
            assert!(!d.recovery_settings_visible());
            assert!(d.recovery_view(window, cx).is_none());
        })
    });
}

#[gpui::test]
fn settings_recovery_remote_opt_in_waits_for_host_ack(cx: &mut TestAppContext) {
    use crate::{HostTransport, SettingsTab};
    let (view, cx) = session(ResumePolicy::DefaultNativeBatch, cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            assert!(d.open_settings_modal(SettingsTab::Recovery, window, cx));
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("recovery-settings-host").is_some());
    assert!(cx.debug_bounds("recovery-settings-hooks").is_some());
    assert!(cx.debug_bounds("recovery-remote-approval").is_none());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.machines[0].profile.transport = HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
            cx.notify();
        })
    });
    click(cx, "recovery-remote-approval");
    assert!(cx.debug_bounds("recovery-settings-waiting").is_some());
    cx.update(|_, app| {
        let d = view.read(app);
        let sent = requests(d);
        assert!(matches!(sent.as_slice(), [(_, Command::SetPolicy(p))]
            if p.remote_auto_resume_approved == Some(true) && p.policy.is_none()));
        assert!(
            !live_recovery(d, "local")
                .unwrap()
                .policy
                .as_ref()
                .unwrap()
                .remote_auto_resume_approved
        );
    });
    click(cx, "recovery-remote-approval");
    cx.update(|_, app| assert!(requests(view.read(app)).is_empty()));
}

#[test]
fn remote_gate_and_legacy_manual_picker_still_exclude_automatic_recovery() {
    assert!(automatic_allowed(false, false));
    assert!(!automatic_allowed(true, false));
    assert!(automatic_allowed(true, true));
    let r = TabResumeSummary {
        provider: "opencode".into(),
        availability: ResumeAvailability::ManualPickerOnly,
        binding_rev: 1,
        auto_resume_excluded: false,
        reason: None,
    };
    assert!(
        target(&RecoveryCandidate {
            tab_id: "tab".into(),
            room_id: "room".into(),
            run_generation: 1,
            resume: Some(r)
        })
        .is_none()
    );
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.update(|window, app| {
        window.refresh();
        window.draw(app).clear();
    });
    let button = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn stopped_opencode_banner_resumes_the_saved_binding(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::Off, cx);
    click(cx, "Resume OpenCode");
    cx.update(|_, app| {
        let d = view.read(app);
        let sent = requests(d);
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].1, Command::Resume(p)
            if p.tab_id == d.room().unwrap().focused_tab_id().unwrap()
                && p.expected_run_generation == 1 && p.expected_binding_rev == 7
                && p.trigger == ResumeTrigger::Manual && p.recovery_epoch.is_none()));
    });
}

#[gpui::test]
fn stopped_recovery_fallbacks_keep_their_banners(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::Off, cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let id = d.room().unwrap().focused_tab_id().unwrap().to_owned();
            for availability in [
                ResumeAvailability::ManualPickerOnly,
                ResumeAvailability::Stale,
                ResumeAvailability::Unavailable,
            ] {
                d.find_tab_mut("local", &id)
                    .unwrap()
                    .resume
                    .as_mut()
                    .unwrap()
                    .availability = availability;
                assert!(
                    d.tab_recovery_banner("local", &id, cx).is_some(),
                    "missing stopped banner for {availability:?}"
                );
            }
        })
    });
}

#[gpui::test]
fn opencode_settings_installs_and_uninstalls_from_host_status(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::Off, cx);
    let status = ResumeHookProviderStatus {
        provider: "opencode".into(),
        approved: false,
        state: ResumeHookState::NotInstalled,
        supports_auto_resume: true,
        reason: None,
    };
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.recovery.hosts.get_mut("local").unwrap().hooks = Some(ResumeHooksStatusResult {
                auto_link_future_detected: false,
                providers: vec![status.clone()],
            });
            assert!(d.open_settings_modal(crate::SettingsTab::Recovery, window, cx));
        })
    });
    click(cx, "recovery-hook:opencode");
    cx.update(|_, app| view.update(app, |d, _| {
        let sent = requests(d);
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].1, Command::Install(p)
            if p.providers == ["opencode"] && p.grant_consent && p.auto_link_future_detected.is_none()));
        let conn = live_recovery(d, "local").unwrap().conn.clone();
        d.recovery_reply("local", conn, sent[0].0, Ok(Reply::Install(ResumeHooksStatusResult {
            auto_link_future_detected: false,
            providers: vec![ResumeHookProviderStatus { state: ResumeHookState::Installed, approved: true, ..status }],
        })));
        requests(d);
    }));
    click(cx, "recovery-hook:opencode");
    cx.update(|_, app| {
        let sent = requests(view.read(app));
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0].1, Command::Uninstall(p)
            if p.providers == ["opencode"] && p.revoke_consent));
    });
}

#[gpui::test]
fn opencode_link_offer_and_one_shot_jit_do_not_create_a_binding(cx: &mut TestAppContext) {
    let (view, cx) = session(ResumePolicy::Off, cx);
    cx.update(|window, app| view.update(app, |d, cx| {
        let id = d.room().unwrap().focused_tab_id().unwrap().to_owned();
        let tab = d.find_tab_mut("local", &id).unwrap();
        tab.runtime = TabRuntimeState::Running { pty_id: 1, pid: 1 };
        tab.activity = Some(TabActivity { tab_id: id.clone(), run_generation: 1, agent_status: None,
            foreground: Some(ddg_agents_proto::terminal::ForegroundHint { pid: 1, comm: "opencode".into(), script_hint: None }), activity_seq: 1, seen_seq: 0 });
        let status = ResumeHookProviderStatus { provider: "opencode".into(), approved: false,
            state: ResumeHookState::NotInstalled, supports_auto_resume: true, reason: None };
        let s = d.recovery.hosts.get_mut("local").unwrap();
        s.hooks = Some(ResumeHooksStatusResult { auto_link_future_detected: false, providers: vec![status.clone()] });
        s.detected = vec!["opencode".into()];
        assert!(d.tab_recovery_banner("local", &id, cx).is_none(), "linked");
        d.find_tab_mut("local", &id).unwrap().resume = None;
        assert!(d.recovery_link_offer(window, cx).is_some());
        assert!(d.tab_recovery_banner("local", &id, cx).is_some());
        d.maybe_auto_link(window);
        assert!(requests(d).is_empty());
        let s = d.recovery.hosts.get_mut("local").unwrap();
        s.hooks.as_mut().unwrap().auto_link_future_detected = true;
        let conn = s.conn.clone();
        d.maybe_auto_link(window);
        let sent = requests(d);
        assert!(matches!(&sent[0].1, Command::Install(p) if !p.grant_consent && p.providers == ["opencode"]));
        d.recovery_reply("local", conn, sent[0].0, Ok(Reply::Install(ResumeHooksStatusResult {
            auto_link_future_detected: true, providers: vec![ResumeHookProviderStatus { state: ResumeHookState::Installed, ..status }],
        })));
        assert!(d.find_tab_mut("local", &id).unwrap().resume.is_none());
        assert!(d.tab_recovery_banner("local", &id, cx).is_none(), "installed");
        requests(d);
        d.maybe_auto_link(window);
        assert!(requests(d).is_empty());

        let s = d.recovery.hosts.get_mut("local").unwrap();
        s.hooks.as_mut().unwrap().providers[0].state = ResumeHookState::ManualPickerOnly;
        assert!(d.tab_recovery_banner("local", &id, cx).is_none(), "manual picker only");
    }));
}

#[test]
fn dirty_snapshot_reply_cannot_replace_the_active_epoch() {
    use super::{
        RecoveryState,
        model::{HostRecovery, ReplyEffect},
    };
    let conn = RecoveryConnection::fixture();
    let mut state = RecoveryState::default();
    let mut host = HostRecovery::new(conn.clone());
    let snapshot = |epoch: &str| RecoverySnapshotResult {
        host_id: conn.host_id().into(),
        recovery_epoch: Some(epoch.into()),
        cancelled: false,
        policy: ResumePolicy::DefaultNativeBatch,
        candidates: vec![],
    };
    host.snapshot = Some(snapshot("shown"));
    host.batch.displayed = true;
    host.snapshot_req = Some(21);
    host.snapshot_dirty = true;
    state.hosts.insert("local".into(), host);

    assert!(
        state
            .accept_reply("local", &conn, 20, Ok(Reply::Snapshot(snapshot("stale"))))
            .is_empty()
    );
    assert_eq!(
        state.accept_reply("local", &conn, 21, Ok(Reply::Snapshot(snapshot("stale")))),
        [ReplyEffect::RefreshSnapshot]
    );
    assert_eq!(state.hosts["local"].epoch(), Some("shown"));
    assert!(state.hosts["local"].batch.displayed);
    state.hosts.get_mut("local").unwrap().snapshot_req = Some(22);
    assert!(
        state
            .accept_reply("local", &conn, 22, Ok(Reply::Snapshot(snapshot("new"))))
            .is_empty()
    );
    assert_eq!(state.hosts["local"].epoch(), Some("new"));
    assert!(!state.hosts["local"].batch.displayed);
}

#[derive(Default)]
struct MockRecoveryHost {
    state: super::RecoveryState,
    prefs: crate::UiPrefs,
    requests: std::cell::RefCell<Vec<Command>>,
    notice: Option<String>,
}

impl super::RecoveryHost for MockRecoveryHost {
    fn recovery_state(&self) -> &super::RecoveryState {
        &self.state
    }
    fn recovery_state_mut(&mut self) -> &mut super::RecoveryState {
        &mut self.state
    }
    fn active_host_id(&self) -> &str {
        "local"
    }
    fn window_active(&self) -> bool {
        true
    }
    fn viewport_grid(&self) -> (u16, u16) {
        (80, 24)
    }
    fn ui_prefs(&self) -> &crate::UiPrefs {
        &self.prefs
    }
    fn has_blocking_overlay(&self) -> bool {
        false
    }
    fn has_peek_or_plugin_overlay(&self) -> bool {
        false
    }
    fn machine(&self, _: &str) -> Option<&crate::MachineView> {
        None
    }
    fn focused_tab_id(&self) -> Option<&str> {
        None
    }
    fn recovery_connection(&self, _: &str) -> Option<RecoveryConnection> {
        Some(RecoveryConnection::fixture())
    }
    fn send_recovery(
        &self,
        host: &str,
        conn: &RecoveryConnection,
        command: Command,
    ) -> Option<u64> {
        assert_eq!(host, "local");
        assert_eq!(conn, &RecoveryConnection::fixture());
        let mut requests = self.requests.borrow_mut();
        requests.push(command);
        Some(requests.len() as u64)
    }
    fn set_recovery_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }
    fn dismiss_link_offer(&mut self, _: String) {
        panic!("unrelated to cancellation")
    }
    fn close_window_or_quit(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) {
        panic!("must not close without confirmation")
    }
}

#[test]
fn cancellation_failure_clears_deferred_close_and_requests_a_fresh_snapshot() {
    let mut host = MockRecoveryHost::default();
    let conn = RecoveryConnection::fixture();
    let mut state = super::model::HostRecovery::new(conn.clone());
    state.snapshot = Some(RecoverySnapshotResult {
        host_id: conn.host_id().into(),
        recovery_epoch: Some("e1".into()),
        cancelled: false,
        policy: ResumePolicy::DefaultNativeBatch,
        candidates: vec![],
    });
    state.batch.presented_any = true;
    host.state.hosts.insert("local".into(), state);
    assert!(super::hold_recovery_close(&mut host, true));
    assert_eq!(host.state.close, Some(true));
    assert!(
        matches!(host.requests.borrow().as_slice(), [Command::Cancel(p)] if p.recovery_epoch == "e1")
    );
    super::recovery_reply(&mut host, "local", conn, 1, Err("disconnected".into()));
    assert_eq!(host.state.close, None);
    assert!(!host.state.hosts["local"].batch.cancelled);
    assert!(
        host.notice
            .as_deref()
            .unwrap()
            .contains("did not confirm cancellation")
    );
    assert!(matches!(
        host.requests.borrow().as_slice(),
        [Command::Cancel(_), Command::Snapshot(_)]
    ));
}
