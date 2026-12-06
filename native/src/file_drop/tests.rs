pub(crate) mod integration {
    use super::super::PlatformDropEvent;
    use super::super::StagedDropDir;
    use super::super::format_dropped_paths;
    use crate::tests::headless::{connected_terminals, desktop, observe_input};
    use crate::{
        ActiveOverlay, ControlMode, Desktop, PaneRect, PeekState, SettingsModal, SettingsTab, TabId,
    };
    #[cfg(target_os = "macos")]
    use crate::{RoomView, file_drop as platform_file_drop};
    use gpui::{TestAppContext, VisualTestContext};
    use std::path::PathBuf;

    pub(crate) fn activate(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
    }

    pub(crate) fn setup(d: &mut Desktop) -> (TabId, TabId, TabId) {
        connected_terminals(d);
        d.focus_ctl.window_active = true;
        d.layout.canvas = PaneRect {
            x: 100.,
            y: 50.,
            w: 400.,
            h: 200.,
        };
        d.layout.viewport_measured = true;
        let tabs = &mut d.room_mut().unwrap().tabs;
        tabs[1].mode = ControlMode::Control;
        (tabs[0].id.clone(), tabs[1].id.clone(), tabs[2].id.clone())
    }

    pub(crate) fn overlay() -> ActiveOverlay {
        ActiveOverlay::SettingsModal(Box::new(SettingsModal::new(SettingsTab::Version)))
    }

    pub(crate) fn peek(d: &Desktop) -> PeekState {
        PeekState {
            host: "local".into(),
            room: d.active_room_id.clone().unwrap(),
            tab: d.room().unwrap().focused_tab().unwrap().metadata_copy(),
            claim: None,
        }
    }

    #[gpui::test]
    fn pins_visible_split_pane_and_bounds_pending_drops(cx: &mut TestAppContext) {
        check_split_delivery(cx);
    }

    fn check_split_delivery(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        #[cfg(target_os = "macos")]
        let batch = platform_file_drop::test_batch();
        let (sent, left) = cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (_, left, right) = setup(d);
                d.focus_ctl.window_active = false;
                assert!(d.room_mut().unwrap().select_tab_by_id(&right));
                let sent = observe_input(d);
                for drop_id in 1..=17 {
                    d.on_platform_file_drop(
                        PlatformDropEvent::Started {
                            drop_id,
                            x: 110.,
                            y: 60.,
                        },
                        window,
                        cx,
                    );
                }
                assert_eq!(d.file_drop.pending_platform_drops.len(), 16);
                assert!(!d.file_drop.pending_platform_drops.contains_key(&1));
                d.on_platform_file_drop(PlatformDropEvent::Cancelled { drop_id: 2 }, window, cx);
                assert!(!d.file_drop.pending_platform_drops.contains_key(&2));
                #[cfg(target_os = "macos")]
                let staged_dir = StagedDropDir::new(Some(batch.path().to_path_buf()));
                #[cfg(not(target_os = "macos"))]
                let staged_dir = StagedDropDir::new(None);
                d.on_platform_file_drop(
                    PlatformDropEvent::Completed {
                        drop_id: 17,
                        paths: vec!["/tmp/Screen Shot (1).png".into()],
                        staged_dir,
                    },
                    window,
                    cx,
                );
                assert!(sent.borrow().is_empty());
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(right.as_str()));
                assert!(!d.file_drop.pending_platform_drops.contains_key(&17));
                (sent, left)
            })
        });
        activate(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                assert!(d.focus.is_focused(window));
                assert!(!d.try_deliver_pending_file_drop(window, cx));
                assert_eq!(
                    sent.borrow().as_slice(),
                    &[b"/tmp/Screen\\ Shot\\ \\(1\\).png".to_vec()]
                );
                #[cfg(target_os = "macos")]
                assert!(batch.path().is_dir());
            })
        });
    }

    #[gpui::test]
    fn finder_file_drop_rejects_unsafe_paths_before_focusing(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (_, left, right) = setup(d);
                d.room_mut().unwrap().select_tab_by_id(&right);
                let sent = observe_input(d);
                let mut paths = vec![std::path::PathBuf::from("relative")];
                paths.extend(
                    ['\n', '\r', '\t', '\x1b', '\x7f', '\u{85}']
                        .map(|c| std::path::PathBuf::from(format!("/private/drop{c}"))),
                );
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStringExt;
                    paths.push(std::ffi::OsString::from_vec(b"/private/drop\xff".to_vec()).into());
                }
                for path in paths {
                    assert!(!d.handle_file_drop(&left, &["/tmp/safe".into(), path], window, cx));
                    assert_eq!(
                        d.notice.as_deref(),
                        Some("Dropped file path contains unsupported characters and was ignored.")
                    );
                }
                assert!(sent.borrow().is_empty());
                assert!(d.file_drop.pending_file_drop_delivery.is_none());
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(right.as_str()));
            })
        });
    }

    #[cfg(target_os = "macos")]
    fn stage_drop(
        d: &mut Desktop,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Desktop>,
    ) -> tempfile::TempDir {
        let batch = platform_file_drop::test_batch();
        let path = batch.path().join("fixture.png");
        std::fs::write(&path, b"fixture").unwrap();
        d.on_platform_file_drop(
            PlatformDropEvent::Started {
                drop_id: 1,
                x: 110.,
                y: 60.,
            },
            window,
            cx,
        );
        d.on_platform_file_drop(
            PlatformDropEvent::Completed {
                drop_id: 1,
                paths: vec![path],
                staged_dir: StagedDropDir::new(Some(batch.path().into())),
            },
            window,
            cx,
        );
        assert!(d.file_drop.pending_file_drop_delivery.is_some());
        assert!(d.file_drop.file_drop_delivery_timeout.is_some());
        assert!(batch.path().is_dir());
        batch
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn staged_file_drop_timeout_cleans_up_without_activation(cx: &mut TestAppContext) {
        let timer = cx.executor();
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        let (batch, sent, right) = cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (_, _, right) = setup(d);
                d.focus_ctl.window_active = false;
                d.room_mut().unwrap().select_tab_by_id(&right);
                let sent = observe_input(d);
                (stage_drop(d, window, cx), sent, right)
            })
        });
        let timeout = super::super::model::FILE_DROP_DELIVERY_TIMEOUT;
        timer.advance_clock(timeout - std::time::Duration::from_millis(1));
        assert!(batch.path().is_dir());
        timer.advance_clock(std::time::Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.file_drop.pending_file_drop_delivery.is_none());
            assert!(d.file_drop.file_drop_delivery_timeout.is_none());
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(right.as_str()));
            assert_eq!(
                d.notice.as_deref(),
                Some("Dropped file was not inserted because the window did not become active.")
            );
        });
        assert!(!batch.path().exists());
        activate(cx);
        assert!(sent.borrow().is_empty());
    }

    #[cfg(target_os = "macos")]
    fn host_event(
        d: &mut Desktop,
        event: crate::BridgeEvent,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Desktop>,
    ) {
        let mut inbox = crate::HostBridge::new(&[]).take_inbox();
        d.drain(
            crate::QueuedMessage {
                message: crate::BridgeMessage::Host("local".into(), None, event),
                queued_at: None,
            },
            &mut inbox,
            window,
            cx,
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn readonly_file_drop_waits_for_claim_and_cancels_on_failure_or_timeout(
        cx: &mut TestAppContext,
    ) {
        use crate::{BridgeEvent, host_bridge::TestTerminalRequest};
        let timer = cx.executor();
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        activate(cx);
        let old_batch = platform_file_drop::test_batch();
        std::fs::File::open(old_batch.path())
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 3600))
            .unwrap();
        for result in [
            Some(Ok(1)),
            Some(Err("private failure detail".into())),
            None,
        ] {
            let (batch, sent, tab_id, request) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    let (_, left, right) = setup(d);
                    let tab = d.find_tab_mut("local", &left).unwrap();
                    tab.mode = ControlMode::Readonly;
                    tab.control.conn_id = Some(1);
                    d.room_mut().unwrap().select_tab_by_id(&right);
                    d.bridge.test_terminal_requests = Some(Default::default());
                    let sent = observe_input(d);
                    let batch = stage_drop(d, window, cx);
                    let tab = d.find_tab_mut("local", &left).unwrap();
                    assert_eq!(tab.mode, ControlMode::Readonly);
                    let request = tab.control.pending.unwrap().request;
                    assert_eq!(
                        d.bridge.test_terminal_requests.as_ref().unwrap().take(),
                        [TestTerminalRequest::Claim(
                            "local".into(),
                            left.clone(),
                            true
                        ),]
                    );
                    assert!(sent.borrow().is_empty());
                    (batch, sent, left, request)
                })
            });
            let delivered = matches!(&result, Some(Ok(_)));
            if result.is_none() {
                timer.advance_clock(super::super::model::FILE_DROP_DELIVERY_TIMEOUT);
                cx.run_until_parked();
            }
            cx.update(|window, app| view.update(app, |d, cx| {
                // Also inject a late reply after timeout. Neither it nor a duplicate reply can write again.
                let control_epoch = result.unwrap_or(Ok(2));
                for _ in 0..2 {
                    host_event(d, BridgeEvent::TabClaimFinished {
                        request, tab_id: tab_id.clone(), conn_id: 1, control_epoch: control_epoch.clone(),
                    }, window, cx);
                }
                assert!(d.file_drop.pending_file_drop_delivery.is_none());
                assert!(d.file_drop.file_drop_delivery_timeout.is_none());
                if delivered {
                    let paths = [batch.path().join("fixture.png")];
                    assert_eq!(sent.borrow().as_slice(), &[format_dropped_paths(&paths).into_bytes()]);
                } else {
                    assert!(sent.borrow().is_empty());
                    assert_eq!(d.notice.as_deref(), Some("Dropped file was not inserted because the terminal did not gain control."));
                }
                assert_eq!(batch.path().is_dir(), delivered);
            }));
            cx.run_until_parked();
            assert!(
                !old_batch.path().exists(),
                "successful staged delivery should schedule pruning"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn inactive_file_drop_starts_attach_on_activation(cx: &mut TestAppContext) {
        use crate::{BridgeEvent, TabStreamHandle, host_bridge::TestTerminalRequest};
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        let (left, sent) = cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (_, left, right) = setup(d);
                d.focus_ctl.window_active = false;
                assert!(!window.is_window_active());
                assert!(d.room_mut().unwrap().select_tab_by_id(&right));
                let tab = d.find_tab_mut("local", &left).unwrap();
                tab.channel = None;
                tab.reset_attach();
                d.bridge.test_attach_requests = Some(Default::default());
                let sent = observe_input(d);
                let seq = d.focus_ctl.focus_seq;
                assert!(!d.handle_file_drop(&left, &["/tmp/Drop fixture.png".into()], window, cx));
                assert!(d.file_drop.pending_file_drop_delivery.is_some());
                assert_eq!(d.focus_ctl.focus_seq, seq);
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(right.as_str()));
                assert!(
                    d.find_tab_mut("local", &left)
                        .unwrap()
                        .attach_request
                        .is_none()
                );
                assert!(
                    d.bridge
                        .test_attach_requests
                        .as_ref()
                        .unwrap()
                        .borrow()
                        .is_empty()
                );
                assert!(sent.borrow().is_empty());
                (left, sent)
            })
        });
        activate(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
            assert!(d.focus.is_focused(window));
            assert!(matches!(d.bridge.test_attach_requests.as_ref().unwrap().take().as_slice(),
                [TestTerminalRequest::Attach(host, tab, _, true, false)] if host == "local" && tab == &left));
            assert!(sent.borrow().is_empty());
            let tab = d.find_tab_mut("local", &left).unwrap();
            let request = tab.attach_request.unwrap();
            let run_generation = tab.run_generation;
            host_event(d, BridgeEvent::TabAttached {
                request,
                handle: TabStreamHandle { tab_id: left, channel: 11, mode: ControlMode::Control,
                    control_epoch: 1, cols: 80, rows: 24, run_generation },
            }, window, cx);
            assert!(!d.try_deliver_pending_file_drop(window, cx));
            assert_eq!(sent.borrow().as_slice(), &[b"/tmp/Drop\\ fixture.png".to_vec()]);
            assert!(d.file_drop.file_drop_delivery_timeout.is_none());
        }));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn file_drop_waits_for_in_progress_attach(cx: &mut TestAppContext) {
        use crate::{BridgeEvent, TabStreamHandle};
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        activate(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (_, left, _) = setup(d);
                let tab = d.find_tab_mut("local", &left).unwrap();
                tab.channel = None;
                assert!(tab.begin_attach());
                tab.attach_request = Some(42);
                tab.control.conn_id = Some(1);
                let run_generation = tab.run_generation;
                let sent = observe_input(d);
                let batch = stage_drop(d, window, cx);
                assert!(sent.borrow().is_empty());
                host_event(
                    d,
                    BridgeEvent::TabAttached {
                        request: 42,
                        handle: TabStreamHandle {
                            tab_id: left,
                            channel: 11,
                            mode: ControlMode::Control,
                            control_epoch: 1,
                            cols: 80,
                            rows: 24,
                            run_generation,
                        },
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    sent.borrow().as_slice(),
                    &[format_dropped_paths(&[batch.path().join("fixture.png")]).into_bytes(),]
                );
                assert!(!d.try_deliver_pending_file_drop(window, cx));
                assert!(d.file_drop.file_drop_delivery_timeout.is_none());
                assert!(batch.path().is_dir());
            })
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn stale_file_drop_cancels_and_cleans_staging(cx: &mut TestAppContext) {
        use crate::{BridgeEvent, ConnectionState};
        for blocker in [
            "modal",
            "peek",
            "find",
            "room",
            "host",
            "hide",
            "zoom",
            "generation",
            "close",
            "disconnect",
            "connection",
            "exit",
            "attach failure",
            "replacement",
            "focus",
            "blur",
        ] {
            let (view, cx) = desktop(cx);
            cx.deactivate_window();
            activate(cx);
            let (batch, sent) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    let (single, left, right) = setup(d);
                    let tab = d.find_tab_mut("local", &left).unwrap();
                    tab.mode = ControlMode::Readonly;
                    tab.control.conn_id = Some(1);
                    if blocker == "attach failure" {
                        tab.channel = None;
                        tab.attaching = true;
                        tab.attach_request = Some(42);
                    }
                    d.bridge.test_terminal_requests = Some(Default::default());
                    let sent = observe_input(d);
                    let batch = stage_drop(d, window, cx);
                    let id = d.file_drop.pending_file_drop_delivery.as_ref().unwrap().id;
                    let run_generation = d.find_tab_mut("local", &left).unwrap().run_generation;
                    let room_id = d.active_room_id.clone().unwrap();
                    match blocker {
                        "modal" => {
                            assert!(d.open_settings_modal(SettingsTab::Version, window, cx));
                        }
                        "peek" => d.peek = Some(peek(d)),
                        "find" => {
                            assert!(d.open_find(window, cx));
                        }
                        "room" => d.active_room_id = None,
                        "host" => d.active_host_id = "other".into(),
                        "hide" => {
                            assert!(d.focus_pane(&single, window));
                        }
                        "zoom" => d.room_mut().unwrap().zoomed_tab_id = Some(right),
                        "generation" => d.find_tab_mut("local", &left).unwrap().run_generation += 1,
                        "close" => {
                            assert_eq!(d.project_focused_close(), Some(left.clone()));
                        }
                        "disconnect" => host_event(
                            d,
                            BridgeEvent::StateChanged(ConnectionState::Disconnected(
                                "fixture".into(),
                            )),
                            window,
                            cx,
                        ),
                        "connection" => host_event(
                            d,
                            BridgeEvent::StateChanged(ConnectionState::Connected {
                                host_id: "local".into(),
                                conn_id: 2,
                                features: vec![],
                            }),
                            window,
                            cx,
                        ),
                        "exit" => host_event(
                            d,
                            BridgeEvent::SessionExited {
                                session_id: left,
                                room_id,
                                run_generation,
                                exit_code: Some(0),
                            },
                            window,
                            cx,
                        ),
                        "attach failure" => host_event(
                            d,
                            BridgeEvent::TabAttachFailed {
                                request: 42,
                                tab_id: left,
                                run_generation,
                                message: "fixture".into(),
                            },
                            window,
                            cx,
                        ),
                        "replacement" => {
                            assert!(!d.handle_file_drop(&left, &["/tmp/new".into()], window, cx));
                            let newer = d.file_drop.pending_file_drop_delivery.as_ref().unwrap().id;
                            assert_ne!(newer, id);
                            super::super::controller::expire_file_drop(d, id, true, cx);
                            assert_eq!(
                                d.file_drop.pending_file_drop_delivery.as_ref().unwrap().id,
                                newer
                            );
                        }
                        "focus" => {
                            assert!(d.focus_pane(&right, window));
                        }
                        "blur" => {}
                        _ => unreachable!(),
                    }
                    d.sync_terminal_interaction(Some(window), cx);
                    if blocker != "replacement" && blocker != "blur" {
                        assert!(
                            d.file_drop.pending_file_drop_delivery.is_none(),
                            "{blocker}"
                        );
                        assert!(
                            d.file_drop.file_drop_delivery_timeout.is_none(),
                            "{blocker}"
                        );
                    }
                    (batch, sent)
                })
            });
            if blocker == "blur" {
                cx.deactivate_window();
            }
            assert!(sent.borrow().is_empty(), "{blocker}");
            assert!(!batch.path().exists(), "{blocker}");
        }
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn rejects_and_cleans_blocked_stale_cancelled_and_unsafe_drops(cx: &mut TestAppContext) {
        check_rejected_drops(cx);
    }

    #[cfg(target_os = "macos")]
    fn check_rejected_drops(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                let (single, left, right) = setup(d);
                let room_id = d.active_room_id.clone();
                let mut other = d.machines[0].rooms.last().unwrap().id.clone();
                other.push_str("-other");
                let record = crate::tests::room_rec(99, vec![]);
                let mut room = RoomView::from_record(&record, vec![]);
                room.id = other.clone();
                d.machines[0].rooms.push(room);
                let sent = observe_input(d);
                for (i, blocker) in [
                    "modal",
                    "peek",
                    "sidebar",
                    "room",
                    "hide",
                    "zoom",
                    "generation",
                    "connection",
                    "cancelled",
                    "LF",
                    "CR",
                    "TAB",
                    "ESC",
                    "DEL",
                    "C1",
                ]
                .into_iter()
                .enumerate()
                {
                    let drop_id = i as u64 + 1;
                    let batch = platform_file_drop::test_batch();
                    let valid = batch.path().join("valid.png");
                    std::fs::write(&valid, b"fixture").unwrap();
                    let mut paths = vec![valid];
                    d.on_platform_file_drop(
                        PlatformDropEvent::Started {
                            drop_id,
                            x: if blocker == "sidebar" { 99. } else { 110. },
                            y: 60.,
                        },
                        window,
                        cx,
                    );
                    assert_eq!(
                        d.file_drop.pending_platform_drops.contains_key(&drop_id),
                        blocker != "sidebar"
                    );
                    match blocker {
                        "modal" => d.active_overlay = Some(overlay()),
                        "peek" => d.peek = Some(peek(d)),
                        "sidebar" => {}
                        "connection" => {
                            let crate::ConnectionState::Connected { conn_id, .. } =
                                &mut d.machines[0].conn_state
                            else {
                                unreachable!()
                            };
                            *conn_id += 1;
                        }
                        "room" => d.active_room_id = Some(other.clone()),
                        "hide" => assert!(d.room_mut().unwrap().select_tab_by_id(&single)),
                        "zoom" => d.room_mut().unwrap().zoomed_tab_id = Some(right.clone()),
                        "generation" => d.room_mut().unwrap().tabs[1].run_generation += 1,
                        "cancelled" => d.on_platform_file_drop(
                            PlatformDropEvent::Cancelled { drop_id },
                            window,
                            cx,
                        ),
                        _ => paths.push(batch.path().join(format!(
                            "bad{}.png",
                            match blocker {
                                "LF" => '\n',
                                "CR" => '\r',
                                "TAB" => '\t',
                                "ESC" => '\x1b',
                                "DEL" => '\x7f',
                                "C1" => '\u{85}',
                                _ => unreachable!(),
                            }
                        ))),
                    }
                    d.on_platform_file_drop(
                        PlatformDropEvent::Completed {
                            drop_id,
                            paths,
                            staged_dir: StagedDropDir::new(Some(batch.path().to_path_buf())),
                        },
                        window,
                        cx,
                    );
                    assert!(sent.borrow().is_empty(), "{blocker}");
                    assert!(!batch.path().exists(), "{blocker}");
                    assert!(
                        !d.file_drop.pending_platform_drops.contains_key(&drop_id),
                        "{blocker}"
                    );
                    d.focus_ctl.window_active = true;
                    d.active_overlay = None;
                    d.peek = None;
                    d.active_room_id = room_id.clone();
                    let room = d.room_mut().unwrap();
                    room.zoomed_tab_id = None;
                    room.select_tab_by_id(&left);
                    room.tabs[1].mode = ControlMode::Control;
                }
            })
        });
    }

    #[gpui::test]
    fn file_drop_waits_for_activation_without_changing_selection(cx: &mut TestAppContext) {
        use crate::{ControlMode, PathBuf};

        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        let (sent, left) = cx.update(|window, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                let tabs = &mut d.room_mut().unwrap().tabs;
                tabs[1].mode = ControlMode::Control;
                let left = tabs[1].id.clone();
                let right = tabs[2].id.clone();
                assert!(d.room_mut().unwrap().select_tab_by_id(&right));
                let sent = observe_input(d);

                d.handle_file_drop(
                    &left,
                    &[
                        PathBuf::from("/tmp/Screen Shot (1).png"),
                        PathBuf::from("/tmp/it's $here.png"),
                    ],
                    window,
                    cx,
                );

                assert_eq!(d.room().unwrap().focused_tab_id(), Some(right.as_str()));
                assert!(sent.borrow().is_empty());
                assert!(!d.focus_ctl.window_active);
                assert!(d.focus.is_focused(window));
                assert!(d.control_target().is_none());
                assert!(d.input_target(window).is_none());
                (sent, left)
            })
        });
        activate(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert!(d.focus.is_focused(window));
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                assert!(!d.try_deliver_pending_file_drop(window, cx));
                assert_eq!(
                    sent.borrow().as_slice(),
                    &[b"/tmp/Screen\\ Shot\\ \\(1\\).png /tmp/it\\'s\\ \\$here.png".to_vec(),]
                );
            })
        });
    }

    #[gpui::test]
    fn file_drop_does_not_change_focus_or_selection_behind_modals_or_peek(cx: &mut TestAppContext) {
        use crate::{ActiveOverlay, ControlMode, PathBuf, PeekState, RoomKey};

        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                let tabs = &mut d.room_mut().unwrap().tabs;
                tabs[1].mode = ControlMode::Control;
                let left = tabs[1].id.clone();
                let right = tabs[2].id.clone();
                tabs[2].mode = ControlMode::Control;
                let mut peek_tab = tabs[1].metadata_copy();
                peek_tab.mode = ControlMode::Control;
                peek_tab.channel = tabs[1].channel;
                assert!(d.room_mut().unwrap().select_tab_by_id(&right));
                let group = d.room().unwrap().selected_group;
                let other_focus = cx.focus_handle();
                other_focus.focus(window);

                let sent = observe_input(d);

                let mut peek = Some(PeekState {
                    host: "local".into(),
                    room: d.room().unwrap().id.clone(),
                    tab: peek_tab,
                    claim: None,
                });
                for blocker in ["overlay", "update modal", "peek"] {
                    match blocker {
                        "overlay" => {
                            d.active_overlay = Some(ActiveOverlay::RenameModal(
                                crate::RenameModalState::new(crate::RenameTarget::Room(RoomKey {
                                    host_id: "local".into(),
                                    room_id: d.room().unwrap().id.clone(),
                                })),
                            ));
                        }
                        "update modal" => {
                            d.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(
                                SettingsModal::new(SettingsTab::Version),
                            )));
                        }
                        _ => d.peek = peek.take(),
                    }

                    let active = if blocker == "peek" { &left } else { &right };
                    assert!(d.drop_target(active).is_none(), "{blocker}");
                    d.handle_file_drop(&left, &[PathBuf::from("/tmp/shot.png")], window, cx);

                    assert!(sent.borrow().is_empty(), "{blocker} forwarded input");
                    assert_eq!(
                        d.room().unwrap().focused_tab_id(),
                        Some(right.as_str()),
                        "{blocker}"
                    );
                    assert_eq!(d.room().unwrap().selected_group, group, "{blocker}");
                    assert!(other_focus.is_focused(window), "{blocker}");
                    d.active_overlay = None;

                    d.peek = None;
                }
            })
        });
    }

    #[gpui::test]
    fn file_drop_rejects_ineligible_or_mismatched_targets(cx: &mut TestAppContext) {
        use crate::{ConnectionState, ControlMode, PathBuf, TabRuntimeState};

        let (view, cx) = desktop(cx);
        cx.deactivate_window();
        activate(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert!(d.focus_ctl.window_active && window.is_window_active());
                connected_terminals(d);
                let sent = observe_input(d);
                let tab = d.room().unwrap().focused_tab().unwrap();
                let id = tab.id.clone();
                let running = tab.runtime.clone();
                let connected = d.machines[0].conn_state.clone();
                let paths = [PathBuf::from("/tmp/shot.png")];
                for blocker in [
                    "disconnected",
                    "stopped",
                    "closing",
                    "no channel",
                    "mismatch",
                ] {
                    d.machines[0].conn_state = if blocker == "disconnected" {
                        ConnectionState::Disconnected("test".into())
                    } else {
                        connected.clone()
                    };
                    let tab = d.find_tab_mut("local", &id).unwrap();
                    tab.runtime = if blocker == "stopped" {
                        TabRuntimeState::StoppedAfterReboot
                    } else {
                        running.clone()
                    };
                    tab.closing = blocker == "closing";
                    tab.mode = ControlMode::Control;
                    tab.channel = (blocker != "no channel").then_some(11);
                    let target = if blocker == "mismatch" {
                        "missing-tab"
                    } else {
                        &id
                    };

                    assert!(d.drop_target(target).is_none(), "{blocker}");
                    assert!(!d.handle_file_drop(target, &paths, window, cx), "{blocker}");
                    assert!(
                        d.file_drop.pending_file_drop_delivery.is_none(),
                        "{blocker}"
                    );
                    assert!(sent.borrow().is_empty(), "{blocker} forwarded input");
                    d.find_tab_mut("local", &id).unwrap().closing = false;
                }
            })
        });
    }

    #[test]
    fn formats_dropped_file_paths_with_shell_escaping() {
        let single = format_dropped_paths(&[PathBuf::from("/Users/dotdot/shot.png")]);
        assert_eq!(single, "/Users/dotdot/shot.png");

        let complex = format_dropped_paths(&[
            PathBuf::from("/Users/dotdot/My Folder/a (1).png"),
            PathBuf::from("/tmp/b'c.txt"),
        ]);
        assert_eq!(
            complex,
            r"/Users/dotdot/My\ Folder/a\ \(1\).png /tmp/b\'c.txt"
        );
    }
}
mod platform_tests {
    use super::super::{
        model::is_safe_file_drop_path,
        platform::{DropInstallOutcome::*, install, install_outcome, staging},
    };
    use std::path::Path;
    use tokio::sync::mpsc;

    #[test]
    fn maps_status_codes_and_rejects_worker_install() {
        assert_eq!(
            [0, 1, 2, 3, u8::MAX].map(install_outcome),
            [
                Installed,
                NotMainThread,
                WindowClassUnavailable,
                Failed,
                Failed
            ]
        );
        let (outcome, mut events) = std::thread::spawn(install).join().unwrap();
        assert_eq!(
            outcome,
            if cfg!(target_os = "macos") {
                NotMainThread
            } else {
                UnsupportedPlatform
            }
        );
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn validates_absolute_utf8_without_controls() {
        #[cfg(windows)]
        let root = Path::new(r"C:\tmp");
        #[cfg(not(windows))]
        let root = Path::new("/tmp");
        assert!(is_safe_file_drop_path(&root.join("Screen Shot.png")));
        assert!(!is_safe_file_drop_path(Path::new("")));
        assert!(!is_safe_file_drop_path(Path::new("relative.png")));
        for ch in ['\0', '\r', '\n', '\t', '\x1b', '\x7f', '\u{85}'] {
            assert!(!is_safe_file_drop_path(&root.join(format!("bad{ch}.png"))));
        }
        #[cfg(unix)]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
            assert!(!is_safe_file_drop_path(
                &root.join(OsStr::from_bytes(b"bad-\xff"))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_and_prune_do_not_traverse_symlinks_or_remove_unowned_batches() {
        use std::{
            fs,
            os::unix::fs::symlink,
            time::{Duration, SystemTime},
        };
        let tmp = tempfile::tempdir().unwrap();
        let tmp = tmp.path().canonicalize().unwrap();
        let root = tmp.join("ddg-file-drops");
        let outside = tmp.join("drop-outside");
        let old = root.join("drop-old");
        let recent = root.join("drop-recent");
        let unowned = root.join("other");
        let link = root.join("drop-link");
        let root_link = tmp.join("root-link");
        for dir in [&root, &outside, &old, &recent, &unowned] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(outside.join("sentinel"), b"keep").unwrap();
        symlink(&outside, old.join("nested-link")).unwrap();
        symlink(&outside, &link).unwrap();
        symlink(&root, &root_link).unwrap();
        let stale = SystemTime::now() - Duration::from_secs(25 * 3600);
        for dir in [&old, &outside, &unowned] {
            fs::File::open(dir).unwrap().set_modified(stale).unwrap();
        }
        staging::cleanup(&root_link, &root_link.join("drop-old"));
        staging::cleanup(&root, &outside);
        staging::cleanup(&root, &link);
        assert!(old.exists());
        staging::prune(&root);
        assert!(!old.exists());
        assert!(recent.exists() && unowned.exists() && link.is_symlink());
        assert!(outside.join("sentinel").exists());
        staging::cleanup(&root, &recent);
        assert!(!recent.exists());
    }
}
#[cfg(target_os = "macos")]
mod macos_tests {
    use super::super::platform::{
        cleanup,
        macos::{Emit, copy_path},
        test_batch,
    };
    use image::{DynamicImage, ImageFormat, RgbImage};
    use std::{cell::RefCell, ffi::c_void, io::Cursor};
    use std::{
        ffi::{CStr, c_char},
        os::unix::ffi::OsStrExt,
        path::PathBuf,
    };

    #[repr(C)]
    struct Field {
        item: usize,
        kind: *const c_char,
        bytes: *const u8,
        len: usize,
    }

    unsafe extern "C" {
        fn ddg_clipboard_test_new(name: *mut c_char, cap: usize) -> *mut c_void;
        fn ddg_clipboard_test_release(board: *mut c_void);
        fn ddg_clipboard_test_write(board: *mut c_void, fields: *const Field, count: usize)
        -> bool;
        fn ddg_file_drop_test_finder(name: *const c_char) -> bool;
        fn ddg_file_drop_test_has_board_filenames(name: *const c_char) -> bool;
        fn ddg_file_drop_test_read(name: *const c_char, emit: Emit) -> u8;
        fn ddg_file_drop_test_classify_provider(board: *const c_char) -> u8;
        fn ddg_file_drop_test_promise_result(
            batch: *const c_char,
            outside: *const c_char,
            emit: Emit,
        ) -> u8;
    }

    struct Board {
        handle: *mut c_void,
        name: [c_char; 256],
    }

    impl Board {
        fn new() -> Self {
            let mut name = [0; 256];
            let handle = unsafe { ddg_clipboard_test_new(name.as_mut_ptr(), name.len()) };
            assert!(!handle.is_null());
            Self { handle, name }
        }

        fn write(&self, items: &[(usize, &CStr, &[u8])]) {
            let fields: Vec<_> = items
                .iter()
                .map(|&(item, kind, bytes)| Field {
                    item,
                    kind: kind.as_ptr(),
                    bytes: bytes.as_ptr(),
                    len: bytes.len(),
                })
                .collect();
            assert!(unsafe {
                ddg_clipboard_test_write(self.handle, fields.as_ptr(), fields.len())
            });
        }

        fn read(&self) -> (u8, Option<(Vec<PathBuf>, Option<PathBuf>)>) {
            let kind = unsafe { ddg_file_drop_test_read(self.name.as_ptr(), capture) };
            (kind, RESULT.take())
        }
    }

    impl Drop for Board {
        fn drop(&mut self) {
            unsafe { ddg_clipboard_test_release(self.handle) };
        }
    }

    type Extracted = Option<(Vec<PathBuf>, Option<PathBuf>)>;
    thread_local! {
        static RESULT: RefCell<Extracted> = const { RefCell::new(None) };
    }

    unsafe extern "C" fn capture(
        kind: u8,
        _: u64,
        _: f32,
        _: f32,
        paths: *const *const c_char,
        count: usize,
        dir: *const c_char,
    ) {
        if kind == 3 {
            let paths = unsafe { std::slice::from_raw_parts(paths, count) }
                .iter()
                .map(|p| unsafe { copy_path(*p) })
                .collect();
            RESULT.set(Some((
                paths,
                (!dir.is_null()).then(|| unsafe { copy_path(dir) }),
            )));
        }
    }

    #[test]
    fn named_url_board_validates_even_when_appkit_synthesizes_filenames() {
        let board = Board::new();
        let url = c"public.file-url";
        board.write(&[
            (0, url, b"file:///tmp/Screen%20Shot.png"),
            (1, url, b"file://localhost/tmp/B.png"),
        ]);
        assert!(unsafe { ddg_file_drop_test_has_board_filenames(board.name.as_ptr()) });
        assert_eq!(
            board.read(),
            (
                2,
                Some((
                    vec!["/tmp/Screen Shot.png".into(), "/tmp/B.png".into()],
                    None
                ))
            )
        );
        for suffix in [
            "file://remote/tmp/b.png",
            "https:///tmp/b.png",
            "file://u:p@localhost/tmp/b.png",
            "file://localhost:9/tmp/b.png",
            "file:///tmp/b?query",
            "file:///tmp/b#fragment",
            "file:///tmp/%00.png",
            "file:///tmp/%0A.png",
            "file:///tmp/%0D.png",
            "file:///tmp/%09.png",
            "file:///tmp/%1B.png",
            "file:///tmp/%7F.png",
            "file:///tmp/%C2%85.png",
        ] {
            board.write(&[
                (0, url, b"file:///tmp/safe.png"),
                (1, url, suffix.as_bytes()),
            ]);
            assert_eq!(board.read(), (0, None), "{suffix}");
        }
        board.write(&[
            (0, url, b"file:///tmp/safe.png"),
            (1, c"public.png", b"must not fall back to PNG"),
        ]);
        assert_eq!(board.read(), (0, None));
    }

    #[test]
    fn named_board_passes_finder_marked_urls_and_legacy_only_to_gpui() {
        let board = Board::new();
        board.write(&[
            (0, c"public.file-url", b"file:///tmp/finder.png"),
            (0, c"com.apple.finder.node", b"finder fixture"),
        ]);
        assert!(unsafe { ddg_file_drop_test_has_board_filenames(board.name.as_ptr()) });
        assert_eq!(board.read(), (1, None));

        assert!(unsafe { ddg_file_drop_test_finder(board.name.as_ptr()) });
        assert_eq!(board.read(), (1, None));
    }

    fn pixel_fixture(format: ImageFormat) -> Vec<u8> {
        let mut source = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 1, image::Rgb([13, 22, 99])))
            .write_to(&mut source, format)
            .unwrap();
        source.into_inner()
    }

    #[test]
    fn named_board_classifies_real_provider_without_fulfillment() {
        let board = Board::new();
        assert_eq!(
            unsafe { ddg_file_drop_test_classify_provider(board.name.as_ptr()) },
            3
        );
    }

    #[test]
    fn promise_result_waits_orders_valid_paths_and_cleans_unsafe_batch() {
        use std::{ffi::CString, fs, os::unix::fs::symlink};
        let batch = test_batch();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let first = batch.path().join("first.png");
        let second = batch.path().join("second.png");
        for path in [&first, &second, &batch.path().join("bad\nname.png")] {
            fs::write(path, b"promise fixture").unwrap();
        }
        symlink(&first, batch.path().join("link.png")).unwrap();
        let directory = CString::new(batch.path().as_os_str().as_bytes()).unwrap();
        let outside_path = CString::new(outside.path().as_os_str().as_bytes()).unwrap();
        PROMISE_EVENTS.with(|events| events.borrow_mut().clear());
        let status = unsafe {
            ddg_file_drop_test_promise_result(
                directory.as_ptr(),
                outside_path.as_ptr(),
                capture_promise,
            )
        };
        assert_eq!(status, 0, "promise harness check {status} failed");
        assert_eq!(
            RESULT.take(),
            Some((vec![first, second], Some(batch.path().into())))
        );
        assert_eq!(PROMISE_EVENTS.take(), [(3, 1), (4, 2)]);
        assert!(!batch.path().exists());
        assert!(outside.path().exists());
    }

    thread_local! {
        static PROMISE_EVENTS: RefCell<Vec<(u8, u64)>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "C" fn capture_promise(
        kind: u8,
        drop_id: u64,
        x: f32,
        y: f32,
        paths: *const *const c_char,
        count: usize,
        dir: *const c_char,
    ) {
        PROMISE_EVENTS.with(|events| events.borrow_mut().push((kind, drop_id)));
        unsafe { capture(kind, drop_id, x, y, paths, count, dir) };
    }

    #[test]
    fn named_board_pixels_require_one_item_without_rtf_or_non_url_text() {
        let board = Board::new();
        let tiff = pixel_fixture(ImageFormat::Tiff);
        let png = pixel_fixture(ImageFormat::Png);
        for (kind, text) in [
            (c"public.rtf", b"{\\rtf1 hello}".as_slice()),
            (c"public.utf8-plain-text", b"hello"),
        ] {
            board.write(&[(0, c"public.tiff", &tiff), (0, kind, text)]);
            assert_eq!(board.read(), (0, None));
        }
        board.write(&[(0, c"public.png", &png), (1, c"public.tiff", &tiff)]);
        assert_eq!(board.read(), (0, None));
        board.write(&[
            (0, c"public.png", &png),
            (0, c"public.utf8-plain-text", b"https://example.com/a.png"),
        ]);
        let (kind, result) = board.read();
        assert_eq!(kind, 4);
        cleanup(&result.unwrap().1.unwrap());
    }

    #[test]
    fn named_board_extracts_png_and_converts_tiff_but_rejects_text_and_rtf() {
        let board = Board::new();
        for (format, repr, expected_kind) in [
            (ImageFormat::Png, c"public.png", 4),
            (ImageFormat::Tiff, c"public.tiff", 5),
        ] {
            let mut source = Cursor::new(Vec::new());
            let image = RgbImage::from_pixel(2, 1, image::Rgb([13, 22, 99]));
            DynamicImage::ImageRgb8(image.clone())
                .write_to(&mut source, format)
                .unwrap();
            board.write(&[(0, repr, source.get_ref())]);
            let (kind, extracted) = board.read();
            assert_eq!(kind, expected_kind);
            let (paths, dir) = extracted.unwrap();
            let dir = dir.unwrap();
            assert_eq!(paths, [dir.join("image.png")]);
            let data = std::fs::read(&paths[0]).unwrap();
            cleanup(&dir);
            assert!(!dir.exists());
            if format == ImageFormat::Png {
                assert_eq!(&data, source.get_ref());
            }
            assert_eq!(
                image::load_from_memory_with_format(&data, ImageFormat::Png)
                    .unwrap()
                    .to_rgb8(),
                image
            );
        }
        board.write(&[
            (0, c"public.utf8-plain-text", b"/tmp/shot.png"),
            (0, c"public.rtf", b"{\\rtf1 file}"),
        ]);
        assert_eq!(board.read(), (0, None));
    }
}

mod delivery {
    use super::super::{
        DropTargetStatus, FileDropHost, FileDropState, PendingDropTarget, StagedDropDir,
        controller::cancel_stale_file_drop,
        model::{DeliveryStep, PendingFileDropDelivery},
    };
    use crate::terminal_interaction::InputTarget;
    use gpui::{Context, Window};
    use std::time::{Duration, Instant};

    fn pending(now: Instant) -> PendingFileDropDelivery {
        PendingFileDropDelivery {
            id: 1,
            target: PendingDropTarget {
                host_id: "local".into(),
                room_id: "room".into(),
                tab_id: "tab".into(),
                run_generation: 4,
                conn_id: Some(3),
            },
            paths: vec!["/tmp/a b".into()],
            staged_dir: StagedDropDir::new(None),
            activated: false,
            deadline: now + Duration::from_secs(2),
        }
    }

    #[test]
    fn delivery_waits_before_activation_but_cancels_after_blur() {
        let now = Instant::now();
        let mut delivery = pending(now);
        assert_eq!(
            delivery.next_step(now, false, false),
            DeliveryStep::WaitForActivation
        );
        assert_eq!(delivery.next_step(now, true, true), DeliveryStep::Focus);
        delivery.activated = true;
        assert_eq!(delivery.next_step(now, true, true), DeliveryStep::Deliver);
        assert_eq!(delivery.next_step(now, false, true), DeliveryStep::Cancel);
        assert_eq!(
            delivery.next_step(delivery.deadline, false, true),
            DeliveryStep::Expire
        );
    }

    struct MockFileDropHost {
        state: FileDropState,
        conn: u64,
    }
    impl FileDropHost for MockFileDropHost {
        fn file_drop_state(&self) -> &FileDropState {
            &self.state
        }
        fn file_drop_state_mut(&mut self) -> &mut FileDropState {
            &mut self.state
        }
        fn window_active(&self) -> bool {
            false
        }
        fn is_file_drop_blocked(&self) -> bool {
            false
        }
        fn pane_target_at_point(&self, _: f32, _: f32) -> Option<String> {
            unreachable!()
        }
        fn capture_drop_target(&self, _: &str) -> Option<PendingDropTarget> {
            unreachable!()
        }
        fn connection_id(&self, _: &str) -> Option<u64> {
            Some(self.conn)
        }
        fn validate_drop_target(&self, _: &PendingDropTarget) -> Option<DropTargetStatus> {
            Some(DropTargetStatus {
                running: true,
                closing: false,
                visible: true,
                run_generation: 4,
                attached_or_attaching: true,
                attachment_conn_id: Some(self.conn),
                waiting_for_control: false,
            })
        }
        fn is_drop_target_focused(&self, _: &PendingDropTarget) -> bool {
            false
        }
        fn focus_drop_target(&mut self, _: &PendingDropTarget, _: &mut Window) -> bool {
            panic!("stale drop must not focus")
        }
        fn drop_target(&self, _: &str) -> Option<InputTarget> {
            unreachable!()
        }
        fn deliver_terminal_text(
            &mut self,
            _: &InputTarget,
            _: &str,
            _: &mut Context<Self>,
        ) -> bool {
            panic!("stale drop must not deliver")
        }
        fn set_drop_notice(&mut self, _: String) {
            panic!("stale drop cancels silently")
        }
    }

    #[test]
    fn controller_discards_pending_drop_when_connection_is_replaced() {
        let mut host = MockFileDropHost {
            state: FileDropState::default(),
            conn: 3,
        };
        host.state.pending_file_drop_delivery = Some(pending(Instant::now()));
        cancel_stale_file_drop(&mut host);
        assert!(host.state.pending_file_drop_delivery.is_some());
        host.conn = 4;
        cancel_stale_file_drop(&mut host);
        assert!(host.state.pending_file_drop_delivery.is_none());
    }
}
