use super::{controller::parse_shortcut, model::*};
use crate::host_bridge::TestPlugins;
use crate::host_bridge::{BridgeInbox, PluginConnection};
use crate::tests::{
    headless::{connected_terminals, desktop},
    tab_rec,
};
use crate::{
    ActiveOverlay, BridgeEvent, BridgeMessage, ControlMode, Desktop, HostBridge, RoomView,
    TabStreamHandle, TabView,
};
use crate::{AgentState, TERMINAL_CHILD_COUNTS, TabActivity};
use core::prelude::v1::test;
use ddg_agents_proto::{
    host::{PluginActionRunResult, PluginOverlayPromoteResult, PluginStreamEvent},
    plugin::{
        PluginActionScope, PluginActionSpec, PluginBadge, PluginInfo, PluginStatus, PluginTuiMode,
    },
};
use gpui::{TestAppContext, VisualTestContext};
use gpui::{prelude::*, *};
use std::sync::Arc;

fn rpc(scope: PluginActionScope, shortcut: Option<&str>) -> PluginActionSpec {
    PluginActionSpec::Rpc {
        id: "inspect".into(),
        label: "Review changes".into(),
        scope,
        default_shortcut: shortcut.map(str::to_owned),
        method: "ext.demo.inspect".into(),
        default_params: None,
    }
}

fn inventory(
    rev: u64,
    action: PluginActionSpec,
    badges: Vec<PluginBadge>,
) -> Arc<PluginStreamEvent> {
    Arc::new(PluginStreamEvent::Snapshot {
        plugins_rev: rev,
        plugins: vec![PluginInfo {
            name: "demo".into(),
            version: "2".into(),
            status: PluginStatus::Running,
            source: ddg_agents_proto::plugin::PluginSource::LocalLink {
                canonical_dir: "/fixture".into(),
            },
            capabilities: vec![],
            methods: vec![],
            actions: vec![action],
            action_rev: Some(rev),
            error: None,
        }],
        badges,
    })
}

fn setup(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext) {
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            connected_terminals(d);
            d.focus_ctl.window_active = true;
            d.bridge.test_plugins = Some(TestPlugins {
                connection: Some(PluginConnection::fixture(0)),
                ..Default::default()
            });
            d.plugins.overrides.clear();
            d.plugins.snapshot(
                "local",
                PluginConnection::fixture(0),
                inventory(7, rpc(PluginActionScope::Tab, None), vec![]),
            );
            d.focus.focus(window);
            cx.notify();
        })
    });
    (view, cx)
}

#[gpui::test]
fn settings_plugin_revoke_is_explicit_and_remote_is_read_only(cx: &mut TestAppContext) {
    use crate::{HostTransport, SettingsTab, tests::headless::click_settings_control};

    let (view, cx) = setup(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            assert!(d.open_settings_modal(SettingsTab::Plugins, window, cx))
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("plugin-settings-host-scope").is_some());
    assert!(cx.debug_bounds("plugin-settings-refresh").is_some());
    assert!(cx.debug_bounds("plugin-settings-reload:demo").is_some());
    assert!(cx.debug_bounds("plugin-revoke-confirm:demo").is_none());

    click_settings_control(cx, "plugin-settings-revoke:demo");
    assert!(cx.debug_bounds("plugin-settings-revoke-warning").is_some());
    assert!(cx.debug_bounds("plugin-revoke-confirm:demo").is_some());
    cx.update(|_, app| assert!(view.read(app).plugins.revoke.is_some()));
    click_settings_control(cx, "plugin-revoke-cancel:demo");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert!(d.plugins.revoke.is_none());
            d.machines[0].profile.transport = HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
            cx.notify();
        })
    });
    cx.run_until_parked();
    click_settings_control(cx, "plugin-settings-copy:demo");
    cx.update(|_, app| {
        let command = app.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(command.as_deref(), Some("ddg plugin inspect demo -H=local"));
        assert!(view.read(app).plugins.revoke.is_none());
    });

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.bridge.test_plugins.as_mut().unwrap().connection = None;
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("plugin-settings-status").is_some());
    cx.update(|_, app| {
        assert!(super::controller::plugin_snapshot(view.read(app), "local").is_none())
    });
}

#[test]
fn ut08_conflicts_cover_global_modal_tab_peek_and_terminal_owners() {
    for (mac, primary) in [(true, "cmd"), (false, "ctrl")] {
        for key in [
            "p", "l", "a", "t", "n", "k", "w", "r", "u", "enter", "left", "up", "tab",
        ] {
            assert!(
                matches!(
                    parse_shortcut(&format!("{primary}+shift+{key}"), mac),
                    Shortcut::Conflict
                ),
                "{key}"
            );
        }
        for key in [
            "enter",
            "escape",
            "shift+escape",
            "ctrl+]",
            "ctrl+c",
            "a",
            "n",
            "cmd+w",
            "ctrl+t",
        ] {
            assert!(
                matches!(parse_shortcut(key, mac), Shortcut::Conflict),
                "{key}"
            );
        }
        assert!(matches!(
            parse_shortcut(&format!("{primary}+shift+g"), mac),
            Shortcut::Bound(..)
        ));
        assert_eq!(
            matches!(
                parse_shortcut(&format!("{primary}+g"), mac),
                Shortcut::Bound(..)
            ),
            mac
        );
    }
}

#[gpui::test]
fn ut08_palette_keyboard_filter_conflict_and_stale_ime(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx);
    cx.simulate_keystrokes("secondary-shift-p");
    cx.update(|_, app| {
        assert!(matches!(
            view.read(app).active_overlay,
            Some(ActiveOverlay::AgentLauncher(_))
        ))
    });
    cx.simulate_keystrokes("escape");
    let previous_focus = cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.plugins.overrides.insert(
                "demo.inspect".into(),
                Some(if cfg!(target_os = "macos") {
                    "cmd+shift+p".into()
                } else {
                    "ctrl+shift+p".into()
                }),
            );
            let previous_focus = cx.focus_handle();
            previous_focus.focus(window);
            previous_focus
        })
    });
    // Route through the root event handler while a previous focus zone owns focus.
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.key(
                &KeyDownEvent {
                    keystroke: Keystroke::parse("secondary-shift-k").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
        })
    });
    let input = cx.update(|_, app| {
        let Some(ActiveOverlay::PluginCommandPalette(palette)) = &view.read(app).active_overlay
        else {
            panic!("palette not open")
        };
        assert!(matches!(palette.rows[0].shortcut, Shortcut::Conflict));
        palette.input.clone()
    });
    cx.simulate_input("review");
    cx.update(|window, app| {
        assert_eq!(input.read(app).draft.value(), "review");
        input.update(app, |input, cx| {
            input.replace_and_mark_text_in_range(None, "한", None, window, cx)
        });
        assert_eq!(input.read(app).draft.marked, "한");
    });
    cx.simulate_keystrokes("enter");
    cx.update(|window, app| {
        assert!(matches!(
            view.read(app).active_overlay,
            Some(ActiveOverlay::PluginCommandPalette(_))
        ));
        input.update(app, |input, cx| {
            input.replace_text_in_range(None, "글", window, cx)
        });
    });
    cx.simulate_keystrokes("escape");
    cx.update(|window, app| {
        assert!(previous_focus.is_focused(window));
        assert!(view.read(app).active_overlay.is_none());
        input.update(app, |input, cx| {
            input.replace_text_in_range(None, "stale", window, cx)
        });
        assert_eq!(input.read(app).draft.value(), "review글");
        assert!(
            view.read(app)
                .bridge
                .test_plugins
                .as_ref()
                .unwrap()
                .requests
                .borrow()
                .is_empty()
        );
    });
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.open_tab_add_menu(window, cx);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("tab-add-plugins").is_some());
    cx.simulate_keystrokes("secondary-shift-k");
    cx.update(|_, app| {
        assert!(matches!(
            view.read(app).active_overlay,
            Some(ActiveOverlay::PluginCommandPalette(_))
        ))
    });
}

#[gpui::test]
fn ut08_actions_target_cas_aba_replacement_and_connection(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx);
    let mut inbox = HostBridge::new(&[]).take_inbox();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.plugins.observe(d.plugin_context());
            let row = d.plugin_actions("").remove(0);
            let (tab, run) = row.target.context.tab.clone().unwrap();
            let room_id = row.target.context.room.clone().unwrap();
            let params = row.target.params((80, 24)).unwrap();
            assert_eq!(
                (
                    params.scope_room_id,
                    params.scope_tab_id,
                    params.expected_tab_gen,
                    params.expected_action_rev
                ),
                (Some(room_id), Some(tab.clone()), Some(run), 7)
            );
            d.dispatch_plugin_action(row.target.clone(), window.focused(cx));
            let req = d.plugins.request.as_ref().unwrap().req_id;
            let other = d
                .room()
                .unwrap()
                .tabs
                .iter()
                .find(|t| t.id != tab)
                .unwrap()
                .id
                .clone();
            assert!(d.focus_pane(&other, window));
            assert!(d.focus_pane(&tab, window));
            d.notice = None;
            d.plugin_event(
                "local",
                PluginConnection::fixture(0),
                req,
                Ok(PluginReply::Action(PluginActionRunResult::Rpc {
                    result: serde_json::json!("stale"),
                })),
                None,
                &mut inbox,
            );
            assert!(d.notice.is_none());
            d.dispatch_plugin_action(row.target, None);
            assert!(d.plugins.request.is_none());
            let before_restart = d.plugin_actions("").remove(0).target;
            d.room_mut()
                .unwrap()
                .focused_tab_mut()
                .unwrap()
                .run_generation += 1;
            d.dispatch_plugin_action(before_restart, None);
            assert!(d.plugins.request.is_none());

            let current = d.plugin_actions("").remove(0).target;
            d.plugins.snapshot(
                "local",
                PluginConnection::fixture(0),
                inventory(8, rpc(PluginActionScope::Tab, None), vec![]),
            );
            d.dispatch_plugin_action(current, None);
            assert!(d.plugins.request.is_none());

            let current = d.plugin_actions("").remove(0).target;
            d.dispatch_plugin_action(current.clone(), None);
            let req = d.plugins.request.as_ref().unwrap().req_id;
            d.bridge.test_plugins.as_mut().unwrap().connection = Some(PluginConnection::fixture(1));
            let stale = BridgeMessage::Host(
                "local".into(),
                None,
                BridgeEvent::PluginReply(
                    current.connection,
                    req,
                    Ok(PluginReply::Action(PluginActionRunResult::Rpc {
                        result: serde_json::json!("old boot"),
                    })),
                ),
            );
            assert!(!d.bridge.is_current(&stale));
            assert!(d.plugin_actions("").is_empty());
            d.plugins.invalidate_host("local");
            d.plugins.snapshot(
                "local",
                PluginConnection::fixture(1),
                inventory(1, rpc(PluginActionScope::Tab, None), vec![]),
            );
            d.plugins.snapshot(
                "local",
                PluginConnection::fixture(1),
                inventory(0, rpc(PluginActionScope::Tab, None), vec![]),
            );
            assert_eq!(d.plugin_actions("")[0].target.rev, 1);
        })
    });
}

#[gpui::test]
fn ut08_host_scope_visits_actual_returned_tab_without_room_scope(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx);
    let mut inbox = HostBridge::new(&[]).take_inbox();
    cx.update(|_, app| {
        view.update(app, |d, _| {
            let connection = PluginConnection::fixture(0);
            d.plugins.snapshot(
                "local",
                connection.clone(),
                inventory(8, rpc(PluginActionScope::Host, None), vec![]),
            );
            d.plugins.observe(d.plugin_context());
            let action = d.plugin_actions("").remove(0).target;
            let params = action.params((80, 24)).unwrap();
            assert_eq!(
                (
                    params.scope_room_id,
                    params.scope_tab_id,
                    params.expected_tab_gen
                ),
                (None, None, None)
            );
            d.dispatch_plugin_action(action, None);
            let req = d.plugins.request.as_ref().unwrap().req_id;
            let added = crate::tests::room_rec(91, vec![tab_rec(91, true)]);
            let tab = added.tabs[0].clone();
            d.plugin_event(
                "local",
                connection,
                req,
                Ok(PluginReply::Action(PluginActionRunResult::Tui {
                    room_id: added.id.clone(),
                    tab: Box::new(tab.clone()),
                    mode: PluginTuiMode::Tab,
                })),
                None,
                &mut inbox,
            );
            assert!(d.plugins.pending_tab.is_some());
            let rooms = &mut d.machine_mut("local").unwrap().rooms;
            rooms.push(RoomView::from_record(
                &added,
                vec![TabView::from_record(&tab, (80, 24))],
            ));
            d.resolve_plugin_tab();
            assert_eq!(d.active_room_id.as_ref(), Some(&added.id));
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(tab.id.as_str()));
        })
    });
}

#[gpui::test]
fn ut08_overlay_detach_never_terminates_or_writes_and_confirmation_is_explicit(
    cx: &mut TestAppContext,
) {
    let (view, cx) = setup(cx);
    let mut inbox = HostBridge::new(&[]).take_inbox();
    cx.update(|window, app| view.update(app, |d, cx| {
        let connection = PluginConnection::fixture(0);
        let focused = cx.focus_handle();
        let open = |d: &mut Desktop, inbox: &mut BridgeInbox| {
            d.plugins.observe(d.plugin_context());
            d.dispatch_plugin_action(d.plugin_actions("").remove(0).target, Some(focused.clone()));
            let req = d.plugins.request.as_ref().unwrap().req_id;
            let rec = tab_rec(5, true);
            d.plugin_event("local", connection.clone(), req,
                Ok(PluginReply::Action(PluginActionRunResult::Tui {
                    room_id: "rm_bg_test".into(), tab: Box::new(rec.clone()), mode: PluginTuiMode::Overlay,
                })), None, inbox);
            let attach = d.peek.as_ref().unwrap().tab.attach_request.unwrap();
            d.plugin_event("local", connection.clone(), attach, Ok(PluginReply::Attached(TabStreamHandle {
                tab_id: rec.id, channel: 100, mode: ControlMode::Readonly, control_epoch: 1,
                cols: 80, rows: 24, run_generation: rec.run_generation,
            })), None, inbox);

        };
        let press = |d: &mut Desktop, chord, window: &mut Window, cx: &mut Context<Desktop>| {
            d.key(&KeyDownEvent { keystroke: Keystroke::parse(chord).unwrap(), is_held: false }, window, cx);
        };
        let requests = |d: &Desktop| d.bridge.test_plugins.as_ref().unwrap().requests.take();

        let grant = |d: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>, inbox: &mut BridgeInbox, notification_first| {
            d.restore_pending_plugin_focus(window);
            let req = d.plugins.overlay.as_ref().unwrap().claim_req.unwrap();
            assert_eq!(requests(d).into_iter().filter(|(_, call)| matches!(call, PluginCall::Claim { .. })).count(), 1);
            press(d, "x", window, cx);
            assert!(requests(d).is_empty());
            let tab = &d.peek.as_ref().unwrap().tab;
            let notice = || BridgeEvent::TabControlChanged {
                tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
                mode: ControlMode::Control, control_epoch: Some(2),
            };
            let notice = notice();
            if notification_first {
                d.handle_host_event("local", None, notice, inbox, cx);
                assert!(d.control_target().is_none());
            }
            d.peek.as_ref().unwrap().claim.as_ref().unwrap().finish(Some(2));
            d.plugin_event("local", connection.clone(), req, Ok(PluginReply::Claimed(2)), None, inbox);
            assert!(d.control_target().is_some());
            if !notification_first {
                let tab = &d.peek.as_ref().unwrap().tab;
                d.handle_host_event("local", None, BridgeEvent::TabControlChanged {
                    tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
                    mode: ControlMode::Control, control_epoch: Some(2),
                }, inbox, cx);
            }
        };
        for (i, chord) in ["shift-escape", "ctrl-]"].into_iter().enumerate() {
            open(d, &mut inbox);
            grant(d, window, cx, &mut inbox, i == 0);
            press(d, "escape", window, cx);
            assert!(matches!(&requests(d)[..], [(_, PluginCall::Input(100, bytes))] if bytes == b"\x1b"));
            press(d, chord, window, cx);
            assert!(d.plugins.overlay.is_none());
            assert!(focused.is_focused(window));
            let detached = requests(d);
            assert!(matches!(&detached[..], [(_, PluginCall::Detach { channel: Some(100), release: true, .. })]));
            d.plugin_event("local", connection.clone(), detached[0].0, Ok(PluginReply::Detached), None, &mut inbox);
        }
        open(d, &mut inbox);
        d.restore_pending_plugin_focus(window);
        requests(d);
        let late = d.peek.as_ref().unwrap().claim.as_ref().unwrap().clone();
        let late_req = d.plugins.overlay.as_ref().unwrap().claim_req.unwrap();
        press(d, "shift-escape", window, cx);
        assert!(requests(d).is_empty());
        assert_eq!(late.test_closed(), Some((Some(100), true)));

        open(d, &mut inbox);
        d.restore_pending_plugin_focus(window);
        requests(d);
        assert!(d.plugins.overlay.as_ref().unwrap().claim_req.is_none());
        assert!(d.control_target().is_none());
        d.plugin_event("local", connection.clone(), late_req, Ok(PluginReply::Detached), None, &mut inbox);
        d.advance_focus_control();
        grant(d, window, cx, &mut inbox, true);
        press(d, "secondary-w", window, cx);
        assert!(!d.plugins.overlay.as_ref().unwrap().confirm_terminate);
        let plain_close = requests(d);
        if cfg!(target_os = "macos") {
            assert!(plain_close.is_empty());
        } else {
            assert!(matches!(&plain_close[..], [(_, PluginCall::Input(100, bytes))] if bytes == b"\x17"));
        }
        press(d, "secondary-shift-w", window, cx);
        assert!(d.plugins.overlay.as_ref().unwrap().confirm_terminate);
        assert!(requests(d).is_empty());
        press(d, "escape", window, cx);
        assert!(!d.plugins.overlay.as_ref().unwrap().confirm_terminate);
        assert!(requests(d).is_empty());
        press(d, "secondary-shift-w", window, cx);
        press(d, "enter", window, cx);
        assert!(matches!(&requests(d)[..], [(_, PluginCall::Terminate(params))] if params.expected_run_generation == d.peek.as_ref().unwrap().tab.run_generation));
        let req = d.plugins.overlay.as_ref().unwrap().pending.unwrap();
        d.plugin_event("local", connection.clone(), req, Ok(PluginReply::Terminated), None, &mut inbox);
        assert!(d.plugins.overlay.is_none());
        let detached = requests(d);
        d.plugin_event("local", connection.clone(), detached[0].0, Ok(PluginReply::Detached), None, &mut inbox);

        open(d, &mut inbox);
        grant(d, window, cx, &mut inbox, false);
        let target = d.active_room_id.clone().unwrap();
        let rec = tab_rec(5, true);
        d.promote_plugin_overlay(&target);
        let promoted_request = requests(d);
        assert!(matches!(&promoted_request[..], [(_, PluginCall::Promote(params))]
            if params.target_room_id == target && params.tab_id == rec.id && params.expected_run_generation == rec.run_generation));
        let room = d.room_mut().unwrap();
        room.layout.append_tab(rec.id.clone());
        room.tabs.push(TabView::from_record(&rec, (80, 24)));
        d.plugin_event("local", connection.clone(), promoted_request[0].0,
            Ok(PluginReply::Promoted(Box::new(PluginOverlayPromoteResult { room_id: target, tab: rec.clone() }))),
            None, &mut inbox);
        assert_ne!(d.room().unwrap().focused_tab_id(), Some(rec.id.as_str()));
        let detached_request = requests(d);
        assert!(matches!(&detached_request[..], [(_, PluginCall::Detach { channel: Some(100), release: true, .. })]));
        d.plugin_event("local", connection.clone(), detached_request[0].0, Ok(PluginReply::Detached), None, &mut inbox);
        assert_eq!(d.room().unwrap().focused_tab_id(), Some(rec.id.as_str()));

        open(d, &mut inbox);
        grant(d, window, cx, &mut inbox, false);
        let tab = &d.peek.as_ref().unwrap().tab;
        d.handle_host_event("local", None, BridgeEvent::TabControlChanged {
            tab_id: tab.id.clone(), pty_id: tab.pty_id().unwrap(), conn_id: 1,
            mode: ControlMode::Readonly, control_epoch: Some(3),
        }, &mut inbox, cx);
        assert!(requests(d).is_empty());
        cx.notify();
    }));
    Desktop::assert_terminal_actions(cx, "terminal-action-text:Detach (⇧Esc)");
    assert_eq!(
        TERMINAL_CHILD_COUNTS.with_borrow(|c| c["plugin-actions"]),
        3
    );
    let body = cx
        .debug_bounds("terminal-body-ses_00000000000000000000000005")
        .unwrap();
    cx.simulate_click(body.center(), Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        let d = view.read(app);
        let requests = d.bridge.test_plugins.as_ref().unwrap().requests.take();
        assert!(matches!(&requests[..], [(_, PluginCall::Claim { tab, .. })] if tab == &tab_rec(5, true).id));
    });
}

#[gpui::test]
fn ut08_badges_keep_builtin_status_and_bound_visible_labels(cx: &mut TestAppContext) {
    let (view, cx) = setup(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let target = d.plugin_context();
            let (tab, generation) = target.tab.unwrap();
            let room = target.room.unwrap();
            let badges: Vec<_> = (0..3)
                .map(|i| PluginBadge {
                    plugin_name: "demo".into(),
                    key: format!("test{i}"),
                    room_id: room.clone(),
                    tab_id: Some(tab.clone()),
                    icon: "✓".into(),
                    label: format!("Check {i}"),
                    detail: Some("Details".into()),
                })
                .collect();
            assert_eq!(badge_label(&badges[0]).unwrap().0, "✓ Check 0");
            let bad = PluginBadge {
                label: "\n".into(),
                ..badges[0].clone()
            };
            assert!(badge_label(&bad).is_none());
            d.plugins.snapshot(
                "local",
                PluginConnection::fixture(0),
                inventory(8, rpc(PluginActionScope::Tab, None), badges),
            );
            assert!(d.plugin_badge_slot("local", &room, &tab).is_some());
            let tab = d.find_tab_mut("local", &tab).unwrap();
            tab.activity = Some(TabActivity {
                tab_id: tab.id.clone(),
                run_generation: generation,
                activity_seq: 1,
                seen_seq: 0,
                agent_status: Some(ddg_agents_proto::terminal::AgentStatus {
                    state: AgentState::Blocked,
                    kind: None,
                    progress: None,
                    app: None,
                    title: None,
                    msg: None,
                    records: vec![],
                    status_ms: 1,
                }),
                foreground: None,
            });
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("tab-built-in-status").is_some());
    assert!(cx.debug_bounds("plugin-badge-label").is_some());
    assert!(cx.debug_bounds("plugin-badge-overflow").is_some());
}

mod close_projection {
    use crate::tests::headless::{
        cascade_close::{HIDDEN, batch_fixture, closes, inject},
        click_settings_control as click,
    };
    use crate::{BridgeEvent, HostBridge, PendingCloseMode, TabRuntimeState, TestTabRequest};
    use ddg_agents_proto::plugin::PluginTabOrigin;
    use gpui::TestAppContext;
    #[gpui::test]
    fn plugin_owned_and_exited_roots_keep_single_close(cx: &mut TestAppContext) {
        for exited in [false, true] {
            let (view, cx, mut catalog, parent, _) = batch_fixture(cx, false, None, true);
            let plugin = catalog.rooms[1]
                .tabs
                .iter()
                .find_map(|tab| tab.plugin_origin.clone())
                .unwrap();
            let root = &mut catalog.rooms[0].tabs[0];
            if exited {
                root.runtime = TabRuntimeState::Exited {
                    status: "done".into(),
                };
            } else {
                root.plugin_origin = Some(plugin);
            }
            let mut inbox = HostBridge::new(&[]).take_inbox();
            inject(
                &view,
                cx,
                &mut inbox,
                BridgeEvent::CatalogUpdated {
                    conn_id: 1,
                    seq: 2,
                    catalog,
                },
            );
            click(cx, "close-tab");
            cx.update(|_, app| {
                assert_eq!(
                    closes(view.read(app)),
                    vec![&TestTabRequest::Close("local".into(), parent.tab_id)]
                )
            });
        }
    }

    #[gpui::test]
    fn plugin_peek_closes_directly_and_settles_on_removal_promotion_or_restart(
        cx: &mut TestAppContext,
    ) {
        for change in ["removed", "promoted", "restarted"] {
            let (view, cx, mut catalog, parent, _) = batch_fixture(cx, true, None, false);
            let index = catalog.rooms[1]
                .tabs
                .iter()
                .position(|tab| tab.id == parent.tab_id)
                .unwrap();
            catalog.rooms[1].tabs[index].plugin_origin = Some(PluginTabOrigin::ReverseRpc {
                plugin_name: "fixture".into(),
                source_digest: "fixture".into(),
            });
            let mut inbox = HostBridge::new(&[]).take_inbox();
            inject(
                &view,
                cx,
                &mut inbox,
                BridgeEvent::CatalogUpdated {
                    conn_id: 1,
                    seq: 2,
                    catalog: catalog.clone(),
                },
            );
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    d.close_peek(false);
                    assert!(d.open_background_peek("local", HIDDEN, &parent.tab_id, window));
                    cx.notify();
                })
            });
            click(cx, "peek-end");
            let request = cx.update(|_, app| {
                let d = view.read(app);
                assert_eq!(
                    closes(d),
                    vec![&TestTabRequest::Close(
                        "local".into(),
                        parent.tab_id.clone()
                    )]
                );
                let (request, close) = d.pending_closes.iter().next().unwrap();
                assert!(close.mode == PendingCloseMode::DirectPeek);
                assert!(close.matches_peek(d.peek.as_ref().unwrap()));
                request.clone()
            });
            match change {
                "restarted" => catalog.rooms[1].tabs[index].run_generation += 1,
                "promoted" => {
                    let tab = catalog.rooms[1].tabs.remove(index);
                    catalog.rooms[0].tabs.push(tab);
                }
                _ => {
                    catalog.rooms[1].tabs.remove(index);
                }
            }
            inject(
                &view,
                cx,
                &mut inbox,
                BridgeEvent::CatalogUpdated {
                    conn_id: 1,
                    seq: 3,
                    catalog,
                },
            );
            inject(
                &view,
                cx,
                &mut inbox,
                BridgeEvent::TabCloseFailed {
                    tab_id: parent.tab_id,
                    peek_request: Some(request),
                    message: "stale result".into(),
                },
            );
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.pending_closes.is_empty());
                assert_eq!(d.peek.is_some(), change == "restarted");
                assert!(d.notice.is_none());
                assert_eq!(closes(d).len(), 1);
            });
        }
    }
}

mod transitions {
    use super::super::{
        PluginOverlayHost, PluginOverlayState, PluginPalette,
        controller::observe_plugin_view,
        model::{PaletteDraft, ViewTarget},
    };
    use crate::{
        MachineView, PeekState, RoomKey, RoomView, host_bridge::HostBridge, ui_scale::UiScale,
    };
    use ddg_agents_proto::host::RoomId;
    use gpui::{AnyElement, Context, Div, FocusHandle, Window};
    struct MockPluginOverlayHost {
        state: PluginOverlayState,
        host: String,
    }
    impl PluginOverlayHost for MockPluginOverlayHost {
        fn plugin_state(&self) -> &PluginOverlayState {
            &self.state
        }
        fn plugin_state_mut(&mut self) -> &mut PluginOverlayState {
            &mut self.state
        }
        fn bridge(&self) -> &HostBridge {
            unreachable!()
        }
        fn active_palette(&self) -> Option<&PluginPalette<Self>> {
            None
        }
        fn active_palette_mut(&mut self) -> Option<&mut PluginPalette<Self>> {
            unreachable!()
        }
        fn set_palette(&mut self, _palette: PluginPalette<Self>) {
            unreachable!()
        }
        fn take_palette(&mut self) -> Option<PluginPalette<Self>> {
            unreachable!()
        }
        fn active_host_id(&self) -> &str {
            &self.host
        }
        fn active_room_id(&self) -> Option<&RoomId> {
            unreachable!()
        }
        fn room(&self) -> Option<&RoomView> {
            None
        }
        fn peek(&self) -> Option<&PeekState> {
            None
        }
        fn peek_mut(&mut self) -> Option<&mut PeekState> {
            unreachable!()
        }
        fn take_peek(&mut self) -> Option<PeekState> {
            unreachable!()
        }
        fn set_peek(&mut self, _peek: PeekState) {
            unreachable!()
        }
        fn close_peek(&mut self, _promoted: bool) {
            unreachable!()
        }
        fn machine(&self, _host: &str) -> Option<&MachineView> {
            unreachable!()
        }
        fn machines(&self) -> &[MachineView] {
            unreachable!()
        }
        fn viewport_grid(&self) -> (u16, u16) {
            unreachable!()
        }
        fn ui_scale(&self) -> UiScale {
            unreachable!()
        }
        fn root_focus(&self) -> FocusHandle {
            unreachable!()
        }
        fn is_active_connected(&self) -> bool {
            unreachable!()
        }
        fn connection_id(&self, _host: &str) -> Option<u64> {
            unreachable!()
        }
        fn has_overlay(&self) -> bool {
            unreachable!()
        }
        fn has_find(&self) -> bool {
            unreachable!()
        }
        fn has_paste(&self) -> bool {
            unreachable!()
        }
        fn is_pane_dragging(&self) -> bool {
            unreachable!()
        }
        fn terminal_has_marked_text(&self, _cx: &Context<Self>) -> bool {
            unreachable!()
        }
        fn has_terminal_input_target(&self, _window: &Window) -> bool {
            unreachable!()
        }
        fn remember_plugin_key(&mut self, _key: String) {
            unreachable!()
        }
        fn set_plugin_notice(&mut self, _notice: String) {
            unreachable!()
        }
        fn ensure_selected_attached(&mut self) {
            unreachable!()
        }
        fn record_focus_control(&mut self) {
            unreachable!()
        }
        fn advance_focus_control(&mut self) {
            unreachable!()
        }
        fn select_room_and_tab(&mut self, _key: &RoomKey, _tab: &str) -> bool {
            unreachable!()
        }
        fn plugin_settings_active(&self) -> bool {
            unreachable!()
        }
        fn overlay_panel(
            &self,
            _label: &'static str,
            _width: f32,
            _content: AnyElement,
            _cx: &mut Context<Self>,
        ) -> Div {
            unreachable!()
        }
    }
    #[test]
    fn plugin_draft_caps_unicode_by_character_count() {
        let mut draft = PaletteDraft::default();
        draft.paste(&"한".repeat(79));
        draft.paste("글more");
        assert_eq!(draft.value(), format!("{}글", "한".repeat(79)));
        draft.pop_char();
        draft.paste("a");
        assert_eq!(draft.value().chars().count(), 80);
    }
    #[test]
    fn plugin_controller_invalidates_pending_action_when_view_changes() {
        let mut host = MockPluginOverlayHost {
            state: PluginOverlayState::default(),
            host: "local".into(),
        };
        let context = ViewTarget {
            host: "local".into(),
            ..Default::default()
        };
        host.state.observe(context.clone());
        let generation = host.state.view_gen();
        host.state.request = Some(super::super::model::PendingAction {
            req_id: 5,
            target: super::super::model::ActionTarget {
                context,
                scope: ddg_agents_proto::plugin::PluginActionScope::Host,
                plugin: "test".into(),
                id: "run".into(),
                connection: crate::host_bridge::PluginConnection::fixture(0),
                view_gen: generation,
                rev: 1,
            },
            return_focus_zone: None,
        });
        observe_plugin_view(&mut host);
        assert!(host.state.request.is_some());
        host.host = "other".into();
        observe_plugin_view(&mut host);
        assert!(host.state.request.is_none());
        assert_eq!(host.state.view_gen(), generation + 1);
    }
}
