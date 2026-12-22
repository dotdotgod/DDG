mod tracker {
    use super::super::model::*;
    use crate::ui_scale::NotificationPrefs;
    use ddg_agents_proto::{
        host::{Catalog, TabActivity},
        terminal::{AgentState, AgentState::*, AgentStatus},
    };
    use ddg_agents_proto::{
        host::{RoomKind, RoomRecord, RoomVisibility, TabRecord, TabRuntimeState},
        terminal::{AgentStatusRecord, BlockedKind, ForegroundHint},
    };
    use std::time::Duration;

    const HOST: &str = "local";
    const IDENTITY: &str = "host1";
    const TAB: &str = "ses_00000000000000000000000001";
    const META: NotificationTab<'_> = NotificationTab {
        has_agent_profile: false,
        runtime_agent: None,
        legacy_activity: true,
        profile_label: None,
        alias: Some("Build"),
        host_label: "Local",
        room_label: Some("Work"),
        background: false,
    };

    fn catalog(generation: u64, hidden: bool) -> Catalog {
        let mut catalog = Catalog::empty(IDENTITY);
        catalog.rooms.push(RoomRecord {
            id: if hidden {
                "rm_bg_host1"
            } else {
                "rm_00000000000000000000000001"
            }
            .into(),
            kind: if hidden {
                RoomKind::Background
            } else {
                RoomKind::Standard
            },
            visibility: if hidden {
                RoomVisibility::Hidden
            } else {
                RoomVisibility::Visible
            },
            name: None,
            icon: None,
            repo: None,
            auto_name: String::new(),
            layout: None,
            tabs: vec![TabRecord {
                id: TAB.into(),
                run_generation: generation,
                parent_session_id: None,
                parent_host_id: None,
                agent_profile: None,
                space_cwd: None,
                last_cwd: None,
                name: None,
                title: String::new(),
                resume: None,
                executor: Default::default(),
                plugin_origin: None,
                worktree_scope: None,
                pty_id: Some(1),
                runtime: TabRuntimeState::Running { pty_id: 1, pid: 2 },
            }],
        });
        catalog
    }

    fn activity(seq: u64, state: Option<AgentState>, evidence: bool) -> TabActivity {
        TabActivity {
            tab_id: TAB.into(),
            run_generation: 1,
            agent_status: state.map(|state| AgentStatus {
                state,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: None,
                records: if evidence {
                    vec![AgentStatusRecord {
                        id: None,
                        state,
                        kind: None,
                        progress: None,
                        app: None,
                        title: None,
                        msg: None,
                        updated_ms: 0,
                    }]
                } else {
                    Vec::new()
                },
                status_ms: 0,
            }),
            foreground: None,
            activity_seq: seq,
            seen_seq: 0,
        }
    }

    fn seeded() -> NotificationTracker {
        let mut tracker = NotificationTracker::default();
        tracker.seed_subscription(HOST, IDENTITY, &catalog(1, false), &[]);
        tracker
    }

    #[test]
    fn u01_notification_transitions_are_new_states_only() {
        let mut tracker = seeded();
        let meta = NotificationTab {
            has_agent_profile: true,
            ..META
        };
        for (seq, state, expected) in [
            (0, Some(Idle), false),
            (1, Some(Working), false),
            (2, Some(Done), true),
            (2, Some(Blocked), false),
            (1, Some(Error), false),
            (3, Some(Done), false),
            (4, None, false),
            (5, Some(Error), true),
        ] {
            assert_eq!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &activity(seq, state, false))
                    .is_some(),
                expected,
                "{seq} {state:?}"
            );
        }
        let mut hint = activity(6, Some(Error), false);
        hint.foreground = Some(ForegroundHint {
            pid: 42,
            comm: "sh".into(),
            script_hint: None,
        });
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, meta, &hint)
                .is_none()
        );
        for (index, kind) in [
            BlockedKind::Permission,
            BlockedKind::Question,
            BlockedKind::Auth,
        ]
        .into_iter()
        .enumerate()
        {
            let seq = 7 + 2 * index as u64;
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &activity(seq, Some(Working), false))
                    .is_none()
            );
            let mut blocked = activity(seq + 1, Some(Blocked), false);
            blocked.agent_status.as_mut().unwrap().kind = Some(kind);
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, meta, &blocked)
                    .is_some(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn notifications_recognize_unprofiled_runtime_but_ignore_stale_osc_after_it_vanishes() {
        use ddg_agents_proto::terminal::ForegroundHint;
        let mut tracker = seeded();
        let runtime = NotificationTab { runtime_agent: Some("pi"), legacy_activity: false, ..META };
        let mut done = activity(1, Some(Done), false);
        let foreground = |comm: &str, script: Option<&str>| Some(ForegroundHint {
            pid: 42, comm: comm.into(), script_hint: script.map(str::to_owned),
        });
        done.foreground = foreground("node", Some("pi"));
        let candidate = tracker.on_activity_changed(HOST, IDENTITY, runtime, &done).unwrap();
        let NotificationEffect::Os(payload) = route_notification(candidate, false, false, NotificationPrefs::default()) else {
            panic!("OS notification expected");
        };
        assert_eq!(payload.title, "Done: Pi");
        let not_legacy = NotificationTab { legacy_activity: false, ..META };
        for (seq, foreground) in [(2, None), (3, foreground("node", None)), (4, foreground("zsh", None))] {
            let mut stale = activity(seq, Some(Blocked), true);
            stale.foreground = foreground;
            assert!(tracker.on_activity_changed(HOST, IDENTITY, not_legacy, &stale).is_none());
        }
    }

    #[test]
    fn u02_notification_evidence_is_learned_at_seq_zero_and_scoped_to_run() {
        let mut tracker = seeded();
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_none()
        );
        tracker = seeded();
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(0, Some(Idle), true))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_some()
        );
        tracker.seed_subscription(
            HOST,
            IDENTITY,
            &catalog(1, false),
            &[activity(2, None, false)],
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(2, Some(Error), false))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(3, Some(Error), false))
                .is_some()
        );
        tracker.reconcile_catalog(HOST, IDENTITY, &catalog(2, false));
        let mut done = activity(1, Some(Done), false);
        done.run_generation = 2;
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &done)
                .is_none()
        );
        tracker.seed_subscription(HOST, "replacement", &catalog(1, false), &[]);
        assert!(
            tracker
                .on_activity_changed(HOST, "replacement", META, &activity(1, Some(Done), false))
                .is_none()
        );
    }

    #[test]
    fn u02_notification_reconnect_evidence_is_bounded_and_pruned() {
        let mut tracker = NotificationTracker::default();
        let mut catalog = catalog(1, false);
        let template = catalog.rooms[0].tabs[0].clone();
        catalog.rooms = (1..=257)
            .map(|id| RoomRecord {
                id: format!("rm_{id:026}"),
                tabs: vec![TabRecord {
                    id: format!("ses_{id:026}"),
                    ..template.clone()
                }],
                ..catalog.rooms[0].clone()
            })
            .collect();
        tracker.seed_subscription(HOST, IDENTITY, &catalog, &[]);
        for tab in catalog.rooms.iter().flat_map(|room| &room.tabs) {
            let mut idle = activity(0, Some(Idle), true);
            idle.tab_id.clone_from(&tab.id);
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, META, &idle)
                    .is_none()
            );
        }
        assert_eq!(tracker.evidence.len(), 256);
        // The active tracker still knows about evicted evidence until the next subscription.
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_some()
        );
        tracker.seed_subscription(HOST, IDENTITY, &catalog, &[]);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(1, Some(Done), false))
                .is_none()
        );
        let mut retained = activity(1, Some(Done), false);
        retained.tab_id = format!("ses_{:026}", 257);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &retained)
                .is_some()
        );
        tracker.reconcile_catalog(HOST, IDENTITY, &Catalog::empty(IDENTITY));
        assert!(tracker.evidence.is_empty());
    }

    #[test]
    fn u03_notification_baseline_seen_and_catalog_are_independent() {
        let mut tracker = NotificationTracker::default();
        let mut snapshot = activity(3, Some(Blocked), true);
        snapshot.seen_seq = 1000;
        tracker.seed_subscription(HOST, IDENTITY, &catalog(1, true), &[snapshot.clone()]);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &snapshot)
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(4, Some(Done), false))
                .is_some()
        );
        if catalog_is_newer(Some(2), 1) {
            tracker.reconcile_catalog(HOST, IDENTITY, &Catalog::empty(IDENTITY));
        }
        assert!(catalog_is_newer(Some(2), 3));
        tracker.reconcile_catalog(HOST, IDENTITY, &catalog(1, false));
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(5, Some(Done), false))
                .is_none()
        );
        tracker.on_seen_changed(HOST, TAB, 1, 8);
        tracker.on_seen_changed(HOST, TAB, 1, 6);
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(7, Some(Blocked), false))
                .is_none()
        );
        assert!(
            tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity(9, Some(Error), false))
                .is_some()
        );
        let mut shell = seeded();
        shell.on_seen_changed(HOST, TAB, 1, 1);
        assert!(
            shell
                .on_activity_changed(HOST, IDENTITY, META, &activity(2, Some(Done), false))
                .is_none()
        );
    }

    fn candidate<'a>(
        tab: NotificationTab<'a>,
        activity: &'a TabActivity,
    ) -> NotificationCandidate<'a> {
        NotificationCandidate {
            host_id: HOST,
            host_identity: IDENTITY,
            tab,
            activity,
            status: activity.agent_status.as_ref().unwrap(),
        }
    }

    #[test]
    fn u04_notification_routing_truth_table_and_consumed_suppression() {
        let activity = activity(1, Some(Done), true);
        for mask in 0..32 {
            let [
                active,
                visible,
                background_os,
                foreground_in_app,
                sound_enabled,
            ] = [1, 2, 4, 8, 16].map(|bit| mask & bit != 0);
            let prefs = NotificationPrefs {
                background_os,
                foreground_in_app,
                sound_enabled,
            };
            let effect = route_notification(candidate(META, &activity), active, visible, prefs);
            let counts = match effect {
                NotificationEffect::None => (0, 0, 0, 0),
                NotificationEffect::Os(payload) => (1, 0, u8::from(payload.sound), 0),
                NotificationEffect::InApp { play_sound, .. } => (0, 1, 0, u8::from(play_sound)),
            };
            let os = !active && background_os;
            let toast = active && !visible && foreground_in_app;
            assert_eq!(
                counts,
                (
                    os.into(),
                    toast.into(),
                    (os && sound_enabled).into(),
                    (toast && sound_enabled).into()
                ),
                "{mask:05b}"
            );
            let mut tracker = seeded();
            let candidate = tracker
                .on_activity_changed(HOST, IDENTITY, META, &activity)
                .unwrap();
            assert_eq!(
                route_notification(candidate, true, true, prefs),
                NotificationEffect::None
            );
            assert!(
                tracker
                    .on_activity_changed(HOST, IDENTITY, META, &activity)
                    .is_none()
            );
        }
    }

    #[test]
    fn u05_notification_os_excludes_untrusted_text_and_preview() {
        let mut activity = activity(1, Some(Blocked), true);
        let status = activity.agent_status.as_mut().unwrap();
        status.app = Some("sh -c token".into());
        status.title = Some("hidden-title\u{202e}".into());
        status.msg = Some(format!("private\n\u{202e}\u{0007}{}", "가".repeat(110)));
        let unsafe_meta = NotificationTab {
            profile_label: Some("/Users/dotdot/secret"),
            alias: Some("foo\\bar"),
            host_label: "~private",
            room_label: Some("../vault\u{2066}"),
            ..META
        };
        let prefs = NotificationPrefs::default();
        let NotificationEffect::Os(os) =
            route_notification(candidate(unsafe_meta, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(os.title, "Blocked: Agent");
        assert_eq!(os.body, "Host · Room");
        assert_eq!(os.identifier, format!("ddg-agent:{HOST}:{TAB}"));
        let NotificationEffect::InApp { toast, .. } =
            route_notification(candidate(unsafe_meta, &activity), true, false, prefs)
        else {
            panic!("toast effect")
        };
        let preview = toast.preview.unwrap();
        assert_eq!(preview, format!("private{}", "가".repeat(89)));
        let long = "가".repeat(150);
        let safe = NotificationTab {
            profile_label: Some(&long),
            background: true,
            ..META
        };
        let NotificationEffect::Os(os) =
            route_notification(candidate(safe, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(os.title, format!("Blocked: {}", "가".repeat(71)));
        assert_eq!(os.body, "Local · Background");
    }

    #[test]
    fn notifications_keep_safe_alias_in_toast_only() {
        let mut activity = activity(1, Some(Blocked), true);
        activity.run_generation = 7;
        let prefs = NotificationPrefs::default();
        let NotificationEffect::InApp { toast, .. } =
            route_notification(candidate(META, &activity), true, false, prefs)
        else {
            panic!("toast effect")
        };
        let NotificationEffect::Os(os) =
            route_notification(candidate(META, &activity), false, false, prefs)
        else {
            panic!("OS effect")
        };
        assert_eq!(toast.agent_label, "Build");
        assert_eq!(os.title, "Blocked: Agent");
        assert_eq!(os.body, "Local · Work");
        assert_eq!(os.target, toast.target);
        assert_eq!(
            os.target,
            NotificationTarget {
                host_id: HOST.into(),
                host_identity: IDENTITY.into(),
                tab_id: TAB.into(),
                run_generation: 7,
            },
        );
    }

    #[test]
    fn u06_notification_toasts_expire_and_replace_by_token() {
        let mut stack = InAppNotifications::default();
        let toast = |id: &str, state| InAppToastPayload {
            state,
            agent_label: "Agent".into(),
            location: "Local".into(),
            preview: None,
            target: NotificationTarget {
                host_id: HOST.into(),
                host_identity: IDENTITY.into(),
                tab_id: id.into(),
                run_generation: 1,
            },
        };
        let blocked = toast("blocked", Blocked);
        let old = stack.insert(blocked.clone());
        stack.insert(toast("done", Done));
        stack.insert(toast("done-new", Done));
        let current = stack.insert(blocked.clone());
        assert!(old < current);
        assert!(!stack.dismiss(&blocked.target, old));
        stack.insert(toast("error", Error));
        let ids = |stack: &InAppNotifications| {
            stack
                .cards
                .iter()
                .map(|item| item.payload.target.tab_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&stack), ["blocked", "done-new", "error"]);
        stack.insert(toast("error-new", Error));
        stack.insert(toast("blocked-new", Blocked));
        assert_eq!(ids(&stack), ["error", "error-new", "blocked-new"]);
        let replacement = stack.insert(blocked.clone());
        assert!(replacement > current);
        assert!(!stack.dismiss(&blocked.target, current));
        assert!(stack.dismiss(&blocked.target, replacement));
        assert_eq!(
            [Done, Blocked, Error].map(toast_duration),
            [6, 10, 10].map(Duration::from_secs)
        );
    }
    #[derive(Default)]
    struct MockNotificationHost(super::super::NotificationState);
    impl super::super::NotificationHost for MockNotificationHost {
        fn notification_state(&self) -> &super::super::NotificationState {
            &self.0
        }
        fn notification_state_mut(&mut self) -> &mut super::super::NotificationState {
            &mut self.0
        }
        fn notification_prefs(&self) -> NotificationPrefs {
            NotificationPrefs {
                foreground_in_app: true,
                ..Default::default()
            }
        }
        fn notification_prefs_path(&self) -> Option<&std::path::Path> {
            None
        }
        fn apply_notification_prefs(&mut self, _: crate::UiPrefs) {
            unreachable!()
        }
        fn notification_notice(&self) -> Option<&str> {
            None
        }
        fn set_notification_notice(&mut self, _: Option<String>) {
            unreachable!()
        }
        fn ui_scale(&self) -> crate::UiScale {
            Default::default()
        }
        fn notification_top(&self) -> f32 {
            0.
        }
        fn window_active(&self) -> bool {
            true
        }
        fn is_tab_visible_and_active(&self, _: &str, _: &str) -> bool {
            false
        }
        fn resolve_notification_tab(
            &self,
            _: &str,
            _: &str,
            _: Option<&TabActivity>,
        ) -> Option<super::super::NotificationTabInfo> {
            None
        }
        fn open_notification_destination(
            &mut self,
            _: &NotificationTarget,
            _: String,
            _: bool,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) {
            panic!("missing catalog tab must not navigate")
        }
    }
    #[test]
    fn notification_controller_ignores_activity_without_catalog_metadata() {
        let mut host = MockNotificationHost::default();
        host.0.notification_tracker = seeded();
        assert!(matches!(
            super::super::controller::activity_effect(
                &mut host,
                HOST,
                &activity(2, Some(Done), true)
            ),
            NotificationEffect::None
        ));
        assert!(host.0.in_app_notifications.cards.is_empty());
    }
    #[test]
    fn catalog_sequence_never_rewinds_on_duplicate_or_stale_input() {
        assert!(catalog_is_newer(None, 0));
        assert!(!catalog_is_newer(Some(7), 7));
        assert!(!catalog_is_newer(Some(7), 6));
        assert!(catalog_is_newer(Some(7), 8));
    }
}
mod platform {
    use super::super::NotificationTarget;
    use super::super::platform::decode_response;
    use serde_json::{Value, json};

    fn user_info() -> Value {
        json!({
            "v": 1,
            "host_id": "local",
            "host_identity": "host-1",
            "tab_id": "ses_00000000000000000000000001",
            "run_generation": u64::MAX
        })
    }

    #[test]
    fn u08_notification_response_decodes_only_valid_default_clicks() {
        let info = user_info();
        let bytes = serde_json::to_vec(&info).unwrap();
        let target = decode_response(true, &bytes).expect("valid userInfo");
        assert_eq!(
            target,
            NotificationTarget {
                host_id: "local".into(),
                host_identity: "host-1".into(),
                tab_id: "ses_00000000000000000000000001".into(),
                run_generation: u64::MAX,
            }
        );
        assert!(decode_response(false, &bytes).is_none());
        assert!(decode_response(true, b"\xff").is_none());
        assert!(decode_response(true, &[]).is_none());
        let mut padded = bytes;
        padded.resize(2049, b' ');
        assert!(decode_response(true, &padded).is_none());
        for (key, value) in [
            ("v", json!(2)),
            ("v", json!(true)),
            ("v", json!(1.0)),
            ("host_id", json!("")),
            ("host_id", json!("../config")),
            ("host_id", json!("x".repeat(129))),
            ("host_identity", json!(7)),
            ("host_identity", json!("host\u{0000}identity")),
            ("host_identity", json!("x".repeat(129))),
            ("tab_id", json!("ses_bad")),
            ("tab_id", json!(false)),
            ("run_generation", json!(-1)),
            ("run_generation", json!(0)),
            ("run_generation", json!("1")),
            ("run_generation", json!(1.0)),
        ] {
            let mut bad = info.clone();
            bad[key] = value;
            assert!(
                decode_response(true, &serde_json::to_vec(&bad).unwrap()).is_none(),
                "{key}: {}",
                bad[key]
            );
        }
        let overflow = info
            .to_string()
            .replace("18446744073709551615", "18446744073709551616");
        assert!(decode_response(true, overflow.as_bytes()).is_none());
        let mut incomplete = info;
        incomplete.as_object_mut().unwrap().remove("tab_id");
        assert!(decode_response(true, &serde_json::to_vec(&incomplete).unwrap()).is_none());
    }
}
mod integration {
    use super::super::platform::fake::{FakeNotificationSink, FakeSoundSink};
    use super::super::{NotificationTarget, OsPermissionState, PlatformEvent};
    use crate::host_bridge::TestTerminalRequest;
    use crate::tests::headless::{click_settings_control, desktop, observe_input};
    use crate::tests::{room_rec, split_room_rec, tab_rec};
    use crate::{
        ActiveOverlay, AgentTooltip, BridgeEvent, BridgeMessage, Catalog, ConnectionState,
        ControlMode, Desktop, HostBridge, HostProfile, MachineView, RenameTarget,
        RoomKey, RoomKind, RoomRecord, RoomVisibility, SettingsModal, SettingsTab, TabActivity,
        TabRuntimeState, UiPrefs, Vt,
    };
    use ddg_agents_proto::terminal::{AgentState, AgentStatus};
    use gpui::{AppContext, Context, TestAppContext, Window};
    use std::rc::Rc;

    const HOST: &str = "local";
    const OTHER: &str = "other";
    const HIDDEN_ROOM: &str = "rm_bg_local";

    fn identity(host: &str) -> String {
        format!("{host}-identity")
    }

    fn tab_id(id: u32) -> String {
        tab_rec(id, true).id
    }

    fn target(host: &str, id: u32) -> NotificationTarget {
        NotificationTarget {
            host_id: host.into(),
            host_identity: identity(host),
            tab_id: tab_id(id),
            run_generation: 1,
        }
    }

    fn activity(id: u32, seq: u64, state: AgentState) -> TabActivity {
        TabActivity {
            tab_id: tab_id(id),
            run_generation: 1,
            agent_status: Some(AgentStatus {
                state,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: Some("test alert".into()),
                records: Vec::new(),
                status_ms: 0,
            }),
            foreground: None,
            activity_seq: seq,
            seen_seq: 0,
        }
    }

    fn local_catalog() -> Catalog {
        let mut hidden = room_rec(3, vec![tab_rec(5, true), tab_rec(9, true)]);
        hidden.id = HIDDEN_ROOM.into();
        hidden.kind = RoomKind::Background;
        hidden.visibility = RoomVisibility::Hidden;
        let mut exited = tab_rec(6, false);
        exited.runtime = TabRuntimeState::Exited {
            status: "Exited cleanly".into(),
        };
        catalog(
            HOST,
            vec![
                split_room_rec(),
                room_rec(2, vec![tab_rec(4, true), exited]),
                hidden,
            ],
        )
    }

    fn catalog(host: &str, mut rooms: Vec<RoomRecord>) -> Catalog {
        for tab in rooms.iter_mut().flat_map(|room| &mut room.tabs) {
            if tab.id != tab_id(9) {
                tab.agent_profile = Some("pi".into());
            }
        }
        Catalog {
            rooms,
            ..Catalog::empty(identity(host))
        }
    }

    fn send(d: &mut Desktop, cx: &mut Context<Desktop>, host: &str, event: BridgeEvent) {
        let mut bridge = HostBridge::new(&[]);
        let mut inbox = bridge.take_inbox();
        assert!(d.apply_bridge_message(
            BridgeMessage::Host(host.into(), None, event),
            &mut inbox,
            cx
        ));
        cx.notify();
    }

    fn subscribe(
        d: &mut Desktop,
        cx: &mut Context<Desktop>,
        host: &str,
        catalog: Catalog,
        activities: Vec<TabActivity>,
    ) {
        send(
            d,
            cx,
            host,
            BridgeEvent::StateChanged(ConnectionState::Connected {
                host_id: identity(host),
                conn_id: 1,
                features: Vec::new(),
            }),
        );
        send(
            d,
            cx,
            host,
            BridgeEvent::CatalogSubscribed {
                conn_id: 1,
                seq: 2,
                catalog,
                reset_notice: None,
                activities,
            },
        );
    }

    fn live(
        d: &mut Desktop,
        cx: &mut Context<Desktop>,
        host: &str,
        id: u32,
        seq: u64,
        state: AgentState,
    ) {
        send(
            d,
            cx,
            host,
            BridgeEvent::TabActivityChanged(activity(id, seq, state)),
        );
    }

    fn init(
        d: &mut Desktop,
        cx: &mut Context<Desktop>,
    ) -> (Rc<FakeNotificationSink>, Rc<FakeSoundSink>) {
        let os = Rc::new(FakeNotificationSink::default());
        let sound = Rc::new(FakeSoundSink::default());
        d.notifications.os_notification_sink = Box::new(os.clone());
        d.notifications.alert_sound_sink = Box::new(sound.clone());
        d.notifications.os_permission_state = OsPermissionState::Allowed;
        d.machines.push(MachineView::new(HostProfile {
            id: OTHER.into(),
            label: "Other".into(),
            ..HostProfile::local_default()
        }));
        d.machines[0].rooms.clear();
        subscribe(d, cx, HOST, local_catalog(), vec![]);
        assert!(d.room_mut().unwrap().select_tab_by_id(&tab_id(2)));
        let mut remote = split_room_rec();
        remote.id = room_rec(9, vec![]).id;
        subscribe(
            d,
            cx,
            OTHER,
            catalog(OTHER, vec![remote]),
            vec![activity(1, 4, AgentState::Done)],
        );
        (os, sound)
    }

    #[gpui::test]
    fn h01_notification_bridge_routes_using_activation_and_actual_visibility(
        cx: &mut TestAppContext,
    ) {
        use ddg_agents_proto::terminal::AgentState::*;
        let (view, cx) = desktop(cx);
        let (os, sound) = cx.update(|window, app| {
            window.activate_window();
            view.update(app, init)
        });
        cx.run_until_parked();
        assert_eq!(os.posts.borrow().len(), 0); // subscription baseline is silent
        let other_window = cx.update(|_, app| {
            app.open_window(Default::default(), |window, cx| {
                window.activate_window();
                cx.new(|_| AgentTooltip("activate other window".into(), 160.))
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                assert!(!d.focus_ctl.window_active);
                assert!(d.tab_is_visible(HOST, &tab_id(2)));
                live(d, cx, HOST, 2, 1, Done);
                assert_eq!(os.posts.borrow().len(), 1);
                assert!(os.posts.borrow()[0].sound);
                assert_eq!(sound.0.get(), 0);
            })
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert!(d.focus_ctl.window_active);
                send(
                    d,
                    cx,
                    HOST,
                    BridgeEvent::CatalogUpdated {
                        conn_id: 1,
                        seq: 1,
                        catalog: Catalog::empty(identity(HOST)),
                    },
                );
                live(d, cx, HOST, 3, 1, Done);
                assert_eq!(sound.0.get(), 0, "visible unfocused split");
                live(d, cx, HOST, 1, 1, Done);
                assert_eq!(sound.0.get(), 1, "other group");
                d.room_mut().unwrap().zoomed_tab_id = Some(tab_id(2));
                live(d, cx, HOST, 3, 2, Blocked);
                assert_eq!(sound.0.get(), 2, "zoom-hidden split");
                live(d, cx, HOST, 4, 1, Done);
                assert_eq!(sound.0.get(), 3, "other room");
                live(d, cx, OTHER, 1, 5, Done);
                assert_eq!(sound.0.get(), 3, "baseline already Done");
                live(d, cx, OTHER, 1, 6, Error);
                assert_eq!(sound.0.get(), 4, "other host");
                live(d, cx, HOST, 5, 1, Blocked);
                assert_eq!(sound.0.get(), 5, "live hidden agent");
                d.on_platform_notification(PlatformEvent::Clicked(target(HOST, 5)), window, cx);
                assert!(d.peek.is_some());
                live(d, cx, HOST, 2, 2, Error);
                assert_eq!(sound.0.get(), 6, "selected room is behind Peek");
                send(
                    d,
                    cx,
                    HOST,
                    BridgeEvent::SessionExited {
                        session_id: tab_id(9),
                        room_id: HIDDEN_ROOM.into(),
                        run_generation: 1,
                        exit_code: Some(0),
                    },
                );
                assert_eq!(sound.0.get(), 6, "hidden exit does not synthesize status");
                assert_eq!(os.posts.borrow().len(), 1);
                assert_eq!(d.notifications.in_app_notifications.cards.len(), 3);

                // Reloading prefs and pre-subscription events are not new transitions.
                let mut prefs = d.scale.ui_prefs.clone();
                prefs.notifications.sound_enabled = false;
                let mut bridge = HostBridge::new(&[]);
                d.apply_bridge_message(
                    BridgeMessage::UiPrefsReloaded(prefs),
                    &mut bridge.take_inbox(),
                    cx,
                );
                assert_eq!(d.notifications.in_app_notifications.cards.len(), 3);
                live(d, cx, HOST, 2, 2, Error);
                assert_eq!(d.notifications.in_app_notifications.cards.len(), 3);
                send(
                    d,
                    cx,
                    OTHER,
                    BridgeEvent::StateChanged(ConnectionState::Disconnected("test".into())),
                );
                send(
                    d,
                    cx,
                    OTHER,
                    BridgeEvent::StateChanged(ConnectionState::Connected {
                        host_id: identity(OTHER),
                        conn_id: 2,
                        features: Vec::new(),
                    }),
                );
                send(
                    d,
                    cx,
                    OTHER,
                    BridgeEvent::CatalogUpdated {
                        conn_id: 2,
                        seq: 1,
                        catalog: catalog(OTHER, vec![room_rec(9, vec![tab_rec(1, true)])]),
                    },
                );
                live(d, cx, OTHER, 1, 7, Blocked);
                assert!(
                    d.notifications
                        .in_app_notifications
                        .cards
                        .iter()
                        .all(|card| {
                            card.payload.target.host_id != OTHER || card.payload.state != Blocked
                        })
                );
            })
        });
        cx.update(|_, app| {
            other_window
                .update(app, |_, window, _| window.remove_window())
                .unwrap()
        });
    }

    #[gpui::test]
    fn h02_notification_toast_click_dismiss_and_visibility_preserve_input(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let input = cx.update(|window, app| {
            view.update(app, |d, cx| {
                init(d, cx);
                let tab = &mut d.room_mut().unwrap().tabs[1];
                tab.channel = Some(11);
                tab.mode = ControlMode::Control;
                tab.vt = Some(Vt::new(80, 24).unwrap());
                d.focus.focus(window);
                let input = observe_input(d);
                live(d, cx, OTHER, 2, 1, AgentState::Done);
                assert!(d.focus.is_focused(window));
                input
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("in-app-notif-card").is_some());
        cx.simulate_keystrokes("a");
        assert_eq!(&*input.borrow(), &[b"a".to_vec()]);
        click_settings_control(cx, "in-app-notif-dismiss");
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                assert!(d.notifications.in_app_notifications.cards.is_empty());
                assert_eq!(d.active_host_id, HOST);
                live(d, cx, OTHER, 2, 2, AgentState::Error);
            })
        });
        cx.run_until_parked();
        click_settings_control(cx, "in-app-notif-card");
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert_eq!(d.active_host_id, OTHER);
                assert_eq!(
                    d.active_room_id.as_deref(),
                    Some(room_rec(9, vec![]).id.as_str())
                );
                assert_eq!(d.room().unwrap().focused_tab().unwrap().id, tab_id(2));
                assert!(d.notifications.in_app_notifications.cards.is_empty());
                live(d, cx, OTHER, 1, 5, AgentState::Error);
                assert_eq!(d.notifications.in_app_notifications.cards.len(), 1);
                assert!(d.focus_pane(&tab_id(1), window));
                assert!(d.notifications.in_app_notifications.cards.is_empty());
                live(d, cx, HOST, 3, 1, AgentState::Done);
                send(
                    d,
                    cx,
                    HOST,
                    BridgeEvent::CatalogUpdated {
                        conn_id: 1,
                        seq: 3,
                        catalog: Catalog::empty(identity(HOST)),
                    },
                );
                d.notice = None;
            })
        });
        cx.run_until_parked();
        click_settings_control(cx, "in-app-notif-card");
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.notifications.in_app_notifications.cards.is_empty());
            assert!(d.notice.is_some());
            assert_eq!(d.active_host_id, OTHER);
            assert_eq!(d.room().unwrap().id, room_rec(9, vec![]).id);
            assert_eq!(d.room().unwrap().focused_tab().unwrap().id, tab_id(1));
        });
    }

    #[gpui::test]
    fn h03_notification_click_checks_current_target_before_changing_drafts(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            init(d, cx);
            let click = |d: &mut Desktop, t, window: &mut Window, cx: &mut Context<Desktop>| {
                d.on_platform_notification(PlatformEvent::Clicked(t), window, cx);
            };
            d.bridge.test_attach_requests = Some(Default::default());
            click(d, target(HOST, 5), window, cx);
            assert!(matches!(d.bridge.test_attach_requests.as_ref().unwrap().borrow().as_slice(),
                [TestTerminalRequest::Attach(host, tab, _, false, _)] if host == HOST && *tab == tab_id(5)));
            let peek = d.peek.as_ref().expect("hidden target opens Peek");
            assert_eq!((peek.room.as_str(), peek.tab.mode, peek.claim.is_none()), (HIDDEN_ROOM, ControlMode::Readonly, true));
            assert!(d.machine(HOST).unwrap().background.iter().any(|(_, t)| t.id == tab_id(5)));
            let selection = (d.active_host_id.clone(), d.active_room_id.clone());
            let settings = SettingsModal::new(SettingsTab::Machines);
            d.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(settings)));
            d.notice = None;
            click(d, target(HOST, 404), window, cx);
            assert!(d.notice.is_some());
            assert!(d.settings_modal().is_some());
            d.active_overlay = None;
            let room = d.active_room_id.clone().unwrap();
            d.open_rename(RenameTarget::Room(RoomKey { host_id: HOST.into(), room_id: room }), "unsaved rename".into(), window, cx);
            let old = target(OTHER, 2);
            let connection = d.machine(OTHER).unwrap().conn_state.clone();
            let mut identities = vec![(ConnectionState::Connecting, Some(2), old.clone()), (connection.clone(), None, old.clone())];
            identities.push((ConnectionState::Connected { host_id: "replaced".into(), conn_id: 2, features: vec![] }, Some(2), old.clone()));
            identities.push((connection.clone(), Some(2), target(OTHER, 404)));
            identities.push((connection.clone(), Some(2), NotificationTarget { run_generation: 2, ..old.clone() }));
            d.machine_mut(OTHER).unwrap().rooms[0].tabs[1].closing = true;
            identities.push((connection, Some(2), old));
            for (state, seq, target) in identities {
                let machine = d.machine_mut(OTHER).unwrap();
                machine.conn_state = state;
                machine.catalog_seq = seq;
                d.notice = None;
                click(d, target, window, cx);
                assert!(d.notice.is_some());
                assert_eq!(d.rename_input.as_ref().unwrap().read(cx).value(), "unsaved rename");
                assert_eq!((d.active_host_id.clone(), d.active_room_id.clone()), selection);
                assert_eq!(d.peek.as_ref().unwrap().tab.id, tab_id(5));
            }
            let mut promoted = local_catalog();
            let background = promoted.rooms.pop().unwrap();
            promoted.rooms[1].tabs.extend(background.tabs.into_iter().filter(|t| t.id == tab_id(5)));
            send(d, cx, HOST, BridgeEvent::CatalogUpdated { conn_id: 1, seq: 3, catalog: promoted });
            click(d, target(HOST, 5), window, cx);
            assert!(d.active_overlay.is_none() && d.peek.is_none());
            assert_eq!(d.room().unwrap().focused_tab().unwrap().id, tab_id(5));
            d.test_tab_requests.clear();
            click(d, target(HOST, 6), window, cx);
            let tab = d.room().unwrap().focused_tab().unwrap();
            assert_eq!(tab.id, tab_id(6));
            assert!(!tab.is_running());
            assert!(d.test_tab_requests.is_empty());
        }));
    }

    #[gpui::test]
    fn h04_notification_settings_commit_before_request_and_show_unavailable(
        cx: &mut TestAppContext,
    ) {
        struct UnavailableSound;
        impl super::super::platform::AlertSoundSink for UnavailableSound {
            fn play(&self) {
                panic!("sound must not play from Settings");
            }
            fn supported(&self) -> bool {
                false
            }
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ui.json");
        let (view, cx) = desktop(cx);
        let os = cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (os, _) = init(d, cx);
                d.notifications.os_permission_state = OsPermissionState::NotDetermined;
                d.scale.ui_prefs = UiPrefs::update_notifications(Some(&path), |prefs| {
                    prefs.background_os = false;
                })
                .unwrap();
                d.open_settings_modal(SettingsTab::Version, window, cx);
                os
            })
        });
        cx.run_until_parked();
        click_settings_control(cx, "settings-tab-notifications");
        assert!(os.refreshes.get() >= 1);
        cx.simulate_resize(gpui::size(gpui::px(720.), gpui::px(600.)));
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.apply_ui_scale(crate::UiScale::from_percent(150), window, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
        let aligned = cx.debug_bounds("settings-notif-os-toggle-choices").unwrap();
        for id in [
            "settings-notif-inapp-toggle-choices",
            "settings-notif-sound-toggle-choices",
        ] {
            let choices = cx.debug_bounds(id).unwrap();
            assert_eq!(
                (choices.left(), choices.right()),
                (aligned.left(), aligned.right())
            );
        }
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.on_platform_notification(
                    PlatformEvent::Permission(OsPermissionState::NotDetermined),
                    window,
                    cx,
                );
            })
        });
        click_settings_control(cx, "settings-notif-os-toggle");
        assert_eq!(os.requests.get(), 0);
        assert!(cx.debug_bounds("settings-notif-save-notice").is_some());
        cx.update(|_, app| {
            view.update(app, |d, _| {
                assert!(!d.scale.ui_prefs.notifications.background_os && d.notice.is_some());
                d.scale.ui_prefs_path = Some(path.clone());
            })
        });
        let lock = ddg_agents_os::lock::FileLock::try_lock_exclusive(&path.with_extension("lock"))
            .unwrap();
        click_settings_control(cx, "settings-notif-os-toggle");
        assert_eq!(os.requests.get(), 0);
        assert!(!UiPrefs::load(&path).unwrap().notifications.background_os);
        drop(lock);
        click_settings_control(cx, "settings-notif-os-toggle");
        assert!(UiPrefs::load(&path).unwrap().notifications.background_os);
        assert_eq!(os.requests.get(), 1);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.on_platform_notification(
                    PlatformEvent::Permission(OsPermissionState::UnavailableUnbundled),
                    window,
                    cx,
                );
                assert!(d.scale.ui_prefs.notifications.background_os);
                d.notifications.alert_sound_sink = Box::new(UnavailableSound);
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("settings-notif-os-status").is_some());
        assert!(
            cx.debug_bounds("settings-notif-sound-unavailable")
                .is_some()
        );
        assert!(
            cx.debug_bounds("settings-notif-permission-action")
                .is_none()
        );
        click_settings_control(cx, "settings-notif-inapp-toggle");
        click_settings_control(cx, "settings-notif-sound-toggle");
        let saved = UiPrefs::load(&path).unwrap().notifications;
        assert!(saved.background_os && !saved.foreground_in_app && !saved.sound_enabled);
        assert_eq!(os.requests.get(), 1);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.on_platform_notification(
                    PlatformEvent::Permission(OsPermissionState::Denied),
                    window,
                    cx,
                );
            })
        });
        cx.run_until_parked();
        click_settings_control(cx, "settings-notif-permission-action");
        assert_eq!(os.opens.get(), 1);
        assert_eq!(os.requests.get(), 1);
    }
}
