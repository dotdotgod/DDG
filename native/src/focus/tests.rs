use crate::{ControlMode, TabView, tests::tab_rec};
use gpui::Modifiers;
mod readonly_viewport {
    use crate::host_bridge::TestTerminalRequest;
    use crate::tests::headless::{LEFT_BODY, connected_terminals, desktop};
    use crate::{
        BridgeEvent, ControlMode, Desktop, HostBridge, PeekState, TabFrame, TabStreamHandle,
        accept_tab_attach, terminal_canvas, terminal_interaction::Viewport,
    };
    use gpui::{
        Bounds, Entity, Modifiers, MouseButton, Pixels, ScrollDelta, ScrollWheelEvent,
        TestAppContext, VisualTestContext, point, px,
    };

    const CH: u32 = 11;

    fn attach(d: &mut Desktop, id: &str) {
        let tab = d.find_tab_mut("local", id).unwrap();
        tab.surface.local_scroll_from_bottom = 7;
        let handle = TabStreamHandle {
            tab_id: id.into(),
            run_generation: tab.run_generation,
            channel: CH,
            mode: ControlMode::Readonly,
            control_epoch: 0,
            cols: 80,
            rows: 40,
        };
        let stale = tab.channel.filter(|&channel| channel != CH);
        assert_eq!(accept_tab_attach(Some(tab), &handle), stale);
        assert_eq!(tab.surface.local_scroll_from_bottom, 0);
    }

    fn fixture(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext, String) {
        let (view, cx) = desktop(cx);
        let id = cx.update(|window, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                d.bridge.test_terminal_requests = Some(Default::default());
                d.focus_ctl.window_active = true;
                d.focus.focus(window);
                let id = d.active_terminal_target().unwrap().1.id.clone();
                for tab in &mut d.room_mut().unwrap().tabs {
                    tab.channel = None;
                }
                attach(d, &id);
                cx.notify();
                id
            })
        });
        (view, cx, id)
    }

    fn frame(cx: &mut VisualTestContext, view: &Entity<Desktop>, id: &str, frame: TabFrame) {
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                assert!(d.handle_tab_frame("local", id, CH, frame));
                cx.notify();
            })
        });
        cx.run_until_parked();
    }

    fn data(bytes: impl Into<Vec<u8>>) -> TabFrame {
        TabFrame::Data(bytes.into().into())
    }

    fn lines(rows: std::ops::Range<u16>) -> String {
        rows.map(|i| format!("R{i:02}"))
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    fn fit(cx: &mut VisualTestContext, view: &Entity<Desktop>, selector: &'static str, rows: u16) {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).unwrap();
        let (mut size, cell_h) =
            cx.update(|window, app| (window.viewport_size(), view.read(app).scale.font_grid.2));
        size.height += px((f32::from(rows) + 0.25) * cell_h) - bounds.size.height;
        cx.simulate_resize(size);
        cx.run_until_parked();
    }

    type PaintedRows = Vec<(Bounds<Pixels>, String)>;

    fn snapshot(
        cx: &mut VisualTestContext,
        view: &Entity<Desktop>,
        id: &str,
    ) -> (Bounds<Pixels>, Viewport, PaintedRows) {
        cx.update(|_, app| {
            let d = view.read(app);
            let tab = d.terminal_tab("local", id).unwrap();
            let bounds = tab.surface.bounds.get().unwrap();
            let viewport = tab
                .surface
                .viewport(tab.vt.as_ref().unwrap(), d.scale.font_grid.2);
            let visible = tab
                .surface
                .cache
                .visible_text(bounds, tab.surface.local_scroll_from_bottom);
            (bounds, viewport, visible)
        })
    }

    fn wheel(cx: &mut VisualTestContext, view: &Entity<Desktop>, rows: i16) {
        let position = cx.debug_bounds(LEFT_BODY).unwrap().center();
        let h = cx.update(|_, app| view.read(app).scale.font_grid.2);
        cx.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(f32::from(rows) * h))),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    fn requests(cx: &mut VisualTestContext, view: &Entity<Desktop>) -> Vec<TestTerminalRequest> {
        cx.update(|_, app| {
            view.read(app)
                .bridge
                .test_terminal_requests
                .as_ref()
                .unwrap()
                .take()
        })
    }

    #[gpui::test]
    fn new_tab_requests_control_when_selected(cx: &mut TestAppContext) {
        use crate::{Catalog, tests::{split_room_rec, tab_rec}};

        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            connected_terminals(d);
            d.bridge.test_attach_requests = Some(Default::default());
            let mut inbox = HostBridge::new(&[]).take_inbox();
            let mut room = split_room_rec();
            d.focus.focus(window);
            d.focus_ctl.startup_focus = false;
            for (index, (reply_first, active)) in [(true, true), (false, true), (true, false)].into_iter().enumerate() {
                d.focus_ctl.window_active = active;
                let tab = tab_rec(10 + index as u32, true);
                room.layout.as_mut().unwrap().append_tab(tab.id.clone());
                room.tabs.push(tab.clone());
                let select = |d: &mut Desktop, inbox: &mut _, cx: &mut _| {
                    d.handle_host_event("local", None, BridgeEvent::SelectRoomAndTab {
                        room_id: room.id.clone(),
                        tab_id: tab.id.clone(),
                    }, inbox, cx);
                };
                if reply_first {
                    select(d, &mut inbox, cx);
                }
                let mut catalog = Catalog::empty("local");
                catalog.rooms.push(room.clone());
                d.apply_catalog("local", 1, index as u64 + 1, catalog, cx);
                if !reply_first {
                    select(d, &mut inbox, cx);
                }
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(tab.id.as_str()));
                let requests = d.bridge.test_attach_requests.as_ref().unwrap().take();
                assert!(matches!(requests.as_slice(),
                    [TestTerminalRequest::Attach(host, id, _, want_control, false)]
                        if host == "local" && id == &tab.id && *want_control == active
                ), "{requests:?}");
            }
        }));
    }

    #[gpui::test]
    fn background_peek_initial_fit_uses_rendered_grid_without_live_control(
        cx: &mut TestAppContext,
    ) {
        use crate::{AgentEntry, AgentState, UpdatePhase, scaled_pane_grid};
        use gpui::size;

        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(720.), px(480.)));
        let entry = cx.update(|_, app| {
            view.update(app, |d, cx| {
                connected_terminals(d);
                let mut tab = d.room().unwrap().focused_tab().unwrap().metadata_copy();
                tab.id = "ses_00000000000000000000000042".into();
                let entry = AgentEntry {
                    browser: None,
                    key: tab.id.clone(),
                    host: "local".into(),
                    room: "background".into(),
                    tab: tab.id.clone(),
                    parent: Some("parent".into()),
                    name: None,
                    title: "child".into(),
                    room_label: "Background".into(),
                    location: "Background".into(),
                    message: None,
                    background: true,
                    state: AgentState::Idle,
                    status_ms: None,
                    unread: false,
                    icon_key: String::new(),
                };
                d.machines[0].background.push((entry.room.clone(), tab));
                d.update.controller.phase = UpdatePhase::Applying("v2.0.0".into());
                d.bridge.test_attach_requests = Some(Default::default());
                d.bridge.test_terminal_requests = Some(Default::default());
                d.focus_ctl.window_active = true;
                cx.notify();
                entry
            })
        });
        cx.run_until_parked();
        let before = cx.update(|_, app| view.read(app).layout.viewport_grid);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.select_agent(&entry, window);
                cx.notify();
            })
        });
        cx.run_until_parked();
        let terminal = cx.debug_bounds("terminal").unwrap();
        let grid = cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(d.peek.as_ref().unwrap().tab.mode, ControlMode::Readonly);
            assert_eq!(px(d.layout.canvas.y), terminal.top());
            assert_eq!(px(d.layout.canvas.h), terminal.size.height);
            let (_, width, height) = d.scale.font_grid;
            assert_eq!(
                d.layout.viewport_grid,
                scaled_pane_grid(d.layout.canvas, width, height, d.scale.current)
            );
            d.layout.viewport_grid
        });
        let assert_attach = |cx: &mut VisualTestContext, grid, fit| {
            let actual = cx.update(|_, app| {
                view.read(app)
                    .bridge
                    .test_attach_requests
                    .as_ref()
                    .unwrap()
                    .take()
            });
            assert_eq!(
                actual,
                [TestTerminalRequest::Attach(
                    "local".into(),
                    entry.tab.clone(),
                    grid,
                    false,
                    fit
                )]
            );
        };
        assert_ne!(before, grid);
        let active = cx.update(|_, app| view.read(app).focus_ctl.window_active);
        assert_attach(cx, grid, active);

        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let tab = &mut d.peek.as_mut().unwrap().tab;
                let handle = TabStreamHandle {
                    tab_id: entry.tab.clone(),
                    run_generation: tab.run_generation,
                    channel: CH,
                    mode: ControlMode::Readonly,
                    control_epoch: 0,
                    cols: grid.0,
                    rows: grid.1,
                };
                assert_eq!(accept_tab_attach(Some(tab), &handle), None);
                cx.notify();
            })
        });
        let query = b"first paint\x1b[6n";
        let mut vt = crate::Vt::new(grid.0, grid.1).unwrap();
        vt.write(query);
        assert!(
            !vt.replies().is_empty(),
            "the query really generates a VT reply"
        );
        frame(cx, &view, &entry.tab, data(query.to_vec()));
        cx.simulate_resize(size(px(640.), px(360.)));
        cx.run_until_parked();
        cx.simulate_keystrokes("x");
        cx.update(|_, app| {
            let d = view.read(app);
            let tab = &d.peek.as_ref().unwrap().tab;
            assert_eq!(tab.mode, ControlMode::Readonly);
            assert_eq!(tab.vt.as_ref().unwrap().size(), grid);
            assert_ne!(d.layout.viewport_grid, grid);
        });
        assert!(
            requests(cx, &view).is_empty(),
            "no VT reply, live resize, or input"
        );

        let resized_grid = cx.update(|window, app| {
            view.update(app, |d, _| {
                d.machines[0].catalog_seq = Some(1);
                assert!(d.handle_tab_frame(
                    "local",
                    &entry.tab,
                    CH,
                    TabFrame::Close(String::new()),
                ));
                assert_eq!(d.peek.as_ref().unwrap().tab.stream_phase(), crate::StreamPhase::Failed);
                d.ensure_selected_attached();
                assert!(d.bridge.test_attach_requests.as_ref().unwrap().borrow().is_empty());
                d.select_agent(&entry, window);
                d.layout.viewport_grid
            })
        });
        assert_attach(cx, resized_grid, active);

        cx.simulate_resize(size(px(200.), px(1.)));
        cx.run_until_parked();
        let unusable = cx.update(|window, app| {
            view.update(app, |d, _| {
                d.close_peek(false);
                d.select_agent(&entry, window);
                assert!(!d.layout.viewport_measured);
                d.layout.viewport_grid
            })
        });
        assert_attach(cx, unusable, false);
        cx.update(|_, app| {
            view.update(app, |d, _| {
                d.peek.as_mut().unwrap().tab.reset_attach();
                d.ensure_selected_attached();
            })
        });
        assert_attach(cx, unusable, false);
    }

    #[gpui::test]
    fn readonly_last_row_is_in_bounds_in_single_split_and_peek(cx: &mut TestAppContext) {
        let (view, cx, left) = fixture(cx);
        let single = "ses_00000000000000000000000001";
        for (id, selector, peek) in [
            (
                single,
                "terminal-body-ses_00000000000000000000000001",
                false,
            ),
            (left.as_str(), LEFT_BODY, false),
            (left.as_str(), LEFT_BODY, true),
        ] {
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    assert!(d.room_mut().unwrap().select_tab_by_id(id));
                    if peek {
                        let tab = d.room().unwrap().focused_tab().unwrap().metadata_copy();
                        d.peek = Some(PeekState {
                            host: "local".into(),
                            room: "background".into(),
                            tab,
                            claim: None,
                        });
                    }
                    attach(d, id);
                    cx.notify();
                })
            });
            fit(cx, &view, selector, 24);
            frame(cx, &view, id, data(b"\x1b[40;1HLAST".to_vec()));
            let check = |cx: &mut VisualTestContext, rows, first| {
                let (bounds, viewport, painted) = snapshot(cx, &view, id);
                assert_eq!(
                    (viewport.visible_rows, viewport.first_visible_row),
                    (rows, first)
                );
                assert_eq!(painted.len(), usize::from(rows));
                let (rect, last) = painted.last().unwrap();
                assert_eq!(last.trim_end(), "LAST");
                assert!(rect.top() >= bounds.top() && rect.bottom() <= bounds.bottom());
            };
            check(cx, 24, 16);
            fit(cx, &view, selector, 20);
            check(cx, 20, 20);
            frame(cx, &view, id, TabFrame::Resize(80, 43));
            frame(cx, &view, id, data(b"\x1b[43;1HLAST".to_vec()));
            check(cx, 20, 23);
        }
        assert!(requests(cx, &view).is_empty());
    }

    #[gpui::test]
    fn readonly_primary_scroll_holds_real_lines_and_returns_to_live(cx: &mut TestAppContext) {
        let (view, cx, id) = fixture(cx);
        fit(cx, &view, LEFT_BODY, 24);
        frame(cx, &view, &id, data(lines(0..45)));
        let state = |cx: &mut VisualTestContext| {
            let (_, viewport, painted) = snapshot(cx, &view, &id);
            (
                viewport.history(),
                painted[0].1.trim_end().to_owned(),
                painted.last().unwrap().1.trim_end().to_owned(),
            )
        };
        assert_eq!(state(cx), (0, "R21".into(), "R44".into()));
        wheel(cx, &view, 1);
        assert_eq!(state(cx), (1, "R20".into(), "R43".into()));
        frame(cx, &view, &id, TabFrame::Resize(80, 42));
        assert_eq!(state(cx).1, "R20");
        frame(cx, &view, &id, TabFrame::Resize(80, 40));
        assert_eq!(state(cx), (1, "R20".into(), "R43".into()));
        frame(cx, &view, &id, data(format!("\r\n{}", lines(45..65))));
        assert_eq!(state(cx), (21, "R20".into(), "R43".into()));
        frame(cx, &view, &id, data(format!("\r\n{}", lines(65..68))));
        assert_eq!(state(cx), (24, "R20".into(), "R43".into()));
        frame(cx, &view, &id, TabFrame::Resize(80, 42));
        assert_eq!(state(cx).1, "R20");
        frame(cx, &view, &id, TabFrame::Resize(80, 40));
        assert_eq!(state(cx), (24, "R20".into(), "R43".into()));
        wheel(cx, &view, -1);
        assert_eq!(state(cx), (23, "R21".into(), "R44".into()));
        cx.simulate_keystrokes("shift-pageup");
        assert_eq!(state(cx), (44, "R00".into(), "R23".into()));
        cx.simulate_keystrokes("shift-pagedown");
        assert_eq!(state(cx), (20, "R24".into(), "R47".into()));
        cx.simulate_keystrokes("shift-end");
        assert_eq!(state(cx), (0, "R44".into(), "R67".into()));
        wheel(cx, &view, 1);
        wheel(cx, &view, -1);
        assert_eq!(state(cx), (0, "R44".into(), "R67".into()));
        cx.simulate_keystrokes("shift-home");
        let (bounds, viewport, _) = snapshot(cx, &view, &id);
        let grid = cx.update(|_, app| view.read(app).terminal_font_grid());
        let badge = terminal_canvas::scroll_badge_bounds(bounds, viewport.history(), grid).unwrap();
        assert!(cx.debug_bounds("Take Control").is_none());
        assert!(badge.top() >= bounds.top());
        cx.simulate_click(badge.center(), Modifiers::none());
        assert_eq!(state(cx), (0, "R44".into(), "R67".into()));
        frame(cx, &view, &id, data("\r\nR68"));
        assert_eq!(state(cx), (0, "R45".into(), "R68".into()));

        wheel(cx, &view, 1);
        frame(cx, &view, &id, data(b"\x1b[?1049h".to_vec()));
        frame(cx, &view, &id, data(b"\x1b[?1049l".to_vec()));
        assert_eq!(state(cx), (0, "R45".into(), "R68".into()));
        assert!(requests(cx, &view).is_empty());
    }

    #[gpui::test]
    fn readonly_viewport_click_closes_only_stale_find(cx: &mut TestAppContext) {
        let (view, cx, a) = fixture(cx);
        let b = cx.update(|window, app| {
            view.update(app, |d, cx| {
                let b = d
                    .pane_geometry()
                    .0
                    .into_iter()
                    .find(|(id, _)| *id != a)
                    .unwrap()
                    .0;
                attach(d, &b);
                let tab = d.find_tab_mut("local", &b).unwrap();
                tab.channel = Some(CH + 1);
                tab.control.conn_id = Some(1);
                d.find_tab_mut("local", &a).unwrap().control.conn_id = Some(1);
                assert!(d.open_find(window, cx));
                cx.notify();
                b
            })
        });
        let (a_selector, b_selector) = (format!("terminal-body-{a}"), format!("terminal-body-{b}"));
        let a_bounds = cx.debug_bounds(a_selector.leak()).unwrap();
        cx.simulate_click(a_bounds.center(), Modifiers::none());
        assert!(cx.update(|_, app| view.read(app).find.is_some()));
        assert!(requests(cx, &view).is_empty());
        let b_bounds = cx.debug_bounds(b_selector.leak()).unwrap();
        cx.simulate_click(b_bounds.center(), Modifiers::none());
        assert!(cx.update(|_, app| view.read(app).find.is_none()));
        assert_eq!(
            requests(cx, &view),
            [TestTerminalRequest::Claim("local".into(), b, true)]
        );
    }

    #[gpui::test]
    fn readonly_viewport_split_attach_and_blur_are_passive(cx: &mut TestAppContext) {
        let (view, cx, id) = fixture(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.focus_ctl.window_active = true;
            d.bridge.test_attach_requests = Some(Default::default());
            let ids: Vec<_> = d.pane_geometry().0.into_iter().map(|(id, _)| id).collect();
            assert_eq!(ids.len(), 2);
            for pane in &ids {
                let tab = d.find_tab_mut("local", pane).unwrap();
                tab.channel = None;
                tab.reset_attach();
            }
            d.record_focus_control();
            d.ensure_selected_attached();
            let attached = d.bridge.test_attach_requests.as_ref().unwrap().take();
            assert_eq!(attached.len(), 2);
            for request in attached {
                assert!(matches!(request, TestTerminalRequest::Attach(_, pane, _, want, false) if want == (pane == id)));
            }
            let first = gpui::MouseDownEvent { first_mouse: true, button: MouseButton::Left, ..Default::default() };
            d.terminal_mouse_down("local", &id, &first, window, cx);
            assert!(d.terminal_mouse.is_none());
            d.focus_ctl.window_active = false;
            d.focus_ctl.focus_control = None;
            let tab = d.find_tab_mut("local", &id).unwrap();
            tab.channel = Some(CH);
            tab.mode = ControlMode::Control;
            assert!(!d.send_terminal_bytes("local", CH, b"x"));
            d.render_terminal_panes(window, cx);
            assert!(d.bridge.test_terminal_requests.as_ref().unwrap().borrow().is_empty());
        }));
    }

    #[gpui::test]
    fn peek_click_reclaims_once_and_preserves_rendered_actions(cx: &mut TestAppContext) {
        let (view, cx, id) = fixture(cx);
        assert_eq!(
            crate::TERMINAL_CHILD_COUNTS.with_borrow(|c| c["normal-body"]),
            1
        );
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let tab = d.find_tab_mut("local", &id).unwrap();
                tab.runtime = crate::TabRuntimeState::StoppedAfterReboot;
                cx.notify();
            })
        });
        Desktop::assert_terminal_actions(cx, "terminal-action-text:Start New Session");
        assert_eq!(
            crate::TERMINAL_CHILD_COUNTS.with_borrow(|c| c["normal-body"]),
            2
        );
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let mut tab =
                    crate::TabView::from_record(&crate::tests::tab_rec(2, true), (80, 24));
                tab.id = id.clone();
                d.peek = Some(PeekState {
                    host: "local".into(),
                    room: "background".into(),
                    tab,
                    claim: None,
                });
                attach(d, &id);
                let tab = &mut d.peek.as_mut().unwrap().tab;
                tab.control.conn_id = Some(1);
                tab.set_control_mode(ControlMode::Control);
                let mut inbox = HostBridge::new(&[]).take_inbox();
                d.handle_host_event(
                    "local",
                    None,
                    BridgeEvent::TabControlChanged {
                        tab_id: id.clone(),
                        pty_id: d.peek.as_ref().unwrap().tab.pty_id().unwrap(),
                        conn_id: 1,
                        mode: ControlMode::Readonly,
                        control_epoch: Some(3),
                    },
                    &mut inbox,
                    cx,
                );
                cx.notify();
            })
        });
        Desktop::assert_terminal_actions(cx, "terminal-action-text:Close preview");
        assert_eq!(
            crate::TERMINAL_CHILD_COUNTS.with_borrow(|c| (c["peek-header"], c["peek-actions"])),
            (5, 2)
        );
        assert!(requests(cx, &view).is_empty());
        let body = cx.debug_bounds(LEFT_BODY).unwrap();
        cx.simulate_click(body.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            requests(cx, &view),
            [TestTerminalRequest::Claim("local".into(), id.clone(), true)]
        );
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let pending = d.peek.as_ref().unwrap().tab.control.pending.unwrap();
                let mut inbox = HostBridge::new(&[]).take_inbox();
                d.handle_host_event(
                    "local",
                    None,
                    BridgeEvent::TabClaimFinished {
                        request: pending.request,
                        tab_id: id,
                        conn_id: 1,
                        control_epoch: Ok(4),
                    },
                    &mut inbox,
                    cx,
                );
                assert_eq!(d.peek.as_ref().unwrap().tab.mode, ControlMode::Control);
                cx.notify();
            })
        });
        Desktop::assert_terminal_actions(cx, "terminal-action-text:Close preview");
        assert_eq!(
            crate::TERMINAL_CHILD_COUNTS.with_borrow(|c| (c["peek-header"], c["peek-actions"])),
            (5, 2)
        );
    }

    #[gpui::test]
    fn peek_reopen_waits_for_old_release(cx: &mut TestAppContext) {
        let (view, cx, id) = fixture(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                let mut inbox = HostBridge::new(&[]).take_inbox();
                let mut hidden = d.room().unwrap().focused_tab().unwrap().metadata_copy();
                hidden.id = crate::tests::tab_rec(42, true).id;
                let hidden_id = hidden.id.clone();
                d.machines[0].background.push(("background".into(), hidden));
                d.bridge.test_attach_requests = Some(Default::default());
                let open = |d: &mut Desktop,
                            inbox: &mut crate::host_bridge::BridgeInbox,
                            cx: &mut gpui::Context<Desktop>| {
                    assert!(d.open_background_peek("local", "background", &hidden_id, window));
                    let tab = &d.peek.as_ref().unwrap().tab;
                    d.handle_host_event(
                        "local",
                        None,
                        BridgeEvent::TabAttached {
                            request: tab.attach_request.unwrap(),
                            handle: TabStreamHandle {
                                tab_id: tab.id.clone(),
                                channel: CH + 1,
                                mode: ControlMode::Readonly,
                                control_epoch: 0,
                                cols: 80,
                                rows: 24,
                                run_generation: tab.run_generation,
                            },
                        },
                        inbox,
                        cx,
                    );
                    d.advance_focus_control();
                };
                open(d, &mut inbox, cx);
                let req = d.peek.as_ref().unwrap().tab.control.pending.unwrap();
                d.handle_host_event(
                    "local",
                    None,
                    BridgeEvent::TabClaimFinished {
                        request: req.request,
                        tab_id: hidden_id.clone(),
                        conn_id: 1,
                        control_epoch: Ok(5),
                    },
                    &mut inbox,
                    cx,
                );
                d.close_peek(false);
                let release = d.focus_ctl.peek_releasing[&("local".into(), hidden_id.clone())];
                open(d, &mut inbox, cx);
                assert!(d.control_target().is_none());
                assert!(!d.send_terminal_bytes("local", CH + 1, b"x"));
                assert!(d.peek.as_ref().unwrap().tab.control.pending.is_none());
                d.handle_host_event(
                    "local",
                    None,
                    BridgeEvent::PeekReleased {
                        request: release,
                        tab_id: hidden_id.clone(),
                        conn_id: 1,
                    },
                    &mut inbox,
                    cx,
                );
                d.advance_focus_control();
                d.advance_focus_control();
                let requests = d.bridge.test_terminal_requests.as_ref().unwrap().take();
                assert_eq!(
                    requests,
                    [
                        TestTerminalRequest::Claim("local".into(), hidden_id.clone(), true),
                        TestTerminalRequest::Release("local".into(), hidden_id.clone()),
                        TestTerminalRequest::Claim("local".into(), hidden_id, true),
                    ]
                );
                assert!(d.terminal_tab("local", &id).is_some());
            })
        });
    }

    #[gpui::test]
    fn background_peek_retries_only_on_selection_and_rejects_old_connections(cx: &mut TestAppContext) {
        use crate::{
            AgentEntry, AgentState, BridgeMessage, Catalog, ConnectionState, QueuedMessage,
            RoomVisibility, StreamPhase,
            tests::{room_rec, split_room_rec, tab_rec},
        };
        use std::time::{Duration, Instant};

        let (view, cx, _) = fixture(cx);
        let child = tab_rec(42, true);
        let mut background = room_rec(42, vec![child.clone()]);
        background.id = "rm_bg_local".into();
        background.visibility = RoomVisibility::Hidden;
        let mut catalog = Catalog::empty("local");
        catalog.rooms = vec![split_room_rec(), background];
        let entry = AgentEntry {
            key: child.id.clone(),
            host: "local".into(),
            room: "rm_bg_local".into(),
            tab: child.id.clone(),
            background: true,
            state: AgentState::Idle,
            title: "Child".into(),
            browser: None,
            parent: None,
            name: None,
            room_label: "Background".into(),
            location: "Background".into(),
            message: None,
            status_ms: None,
            unread: false,
            icon_key: String::new(),
        };
        let stream = |channel, frame| BridgeEvent::TabStream {
            tab_id: child.id.clone(),
            channel,
            frame,
        };
        let message = |event| BridgeMessage::Host("local".into(), None, event);
        let attached = |request, channel| BridgeEvent::TabAttached {
            request,
            handle: TabStreamHandle {
                tab_id: child.id.clone(),
                run_generation: child.run_generation,
                channel,
                mode: ControlMode::Readonly,
                control_epoch: 1,
                cols: 80,
                rows: 24,
            },
        };
        let mut bridge = HostBridge::new(&[]);
        let mut inbox = bridge.take_inbox();

        cx.update(|window, app| view.update(app, |d, cx| {
            let peek = |d: &Desktop| {
                let tab = &d.peek.as_ref().unwrap().tab;
                (tab.stream_phase(), tab.attach_request, tab.channel)
            };
            d.bridge.test_attach_requests = Some(Default::default());
            d.apply_catalog("local", 1, 1, catalog.clone(), cx);
            d.bridge.test_attach_requests.as_ref().unwrap().take();
            d.select_agent(&entry, window);
            let first = peek(d).1.unwrap();
            assert_eq!(peek(d).0, StreamPhase::Attaching);
            d.select_agent(&entry, window);
            assert_eq!(peek(d).1, Some(first));
            assert_eq!(d.bridge.test_attach_requests.as_ref().unwrap().take().len(), 1);

            let fail = BridgeEvent::TabAttachFailed {
                request: first,
                tab_id: child.id.clone(),
                run_generation: child.run_generation,
                message: "Attach failed".into(),
            };
            d.handle_host_event("local", None, fail, &mut inbox, cx);
            d.ensure_selected_attached();
            assert_eq!(peek(d), (StreamPhase::Failed, None, None));
            assert!(d.bridge.test_attach_requests.as_ref().unwrap().borrow().is_empty());

            d.select_agent(&entry, window);
            let retry = peek(d).1.unwrap();
            assert_ne!(retry, first);
            d.handle_host_event("local", None, attached(first, 20), &mut inbox, cx);
            assert_eq!(peek(d).1, Some(retry));
            assert_eq!(d.test_tab_requests.last(), Some(&crate::TestTabRequest::Detach("local".into(), 20)));
            d.handle_host_event("local", None, attached(retry, 21), &mut inbox, cx);
            assert!(matches!(peek(d).0, StreamPhase::AwaitingFirstFrame(_)));
            assert!(d.handle_tab_frame("local", &child.id, 21, TabFrame::Resize(85, 26)));
            assert!(matches!(peek(d).0, StreamPhase::AwaitingFirstFrame(_)));
            d.select_agent(&entry, window);
            assert_eq!(peek(d).2, Some(21));

            d.peek.as_mut().unwrap().tab.stream_phase =
                StreamPhase::AwaitingFirstFrame(Instant::now() - Duration::from_secs(3));
            d.ensure_selected_attached();
            assert_eq!(peek(d).2, Some(21), "no automatic retry of a silent PTY");
            d.select_agent(&entry, window);
            let after_stall = peek(d).1.unwrap();
            assert_eq!(d.bridge.test_attach_requests.as_ref().unwrap().take().len(), 2);

            // DATA can precede the attach reply; both replayed and subsequently queued
            // bytes must reach the replacement VT in order, not the retired channel.
            for (channel, bytes) in [(21, b"discard".as_slice()), (22, b"early ")] {
                d.drain(QueuedMessage { message: message(stream(channel, data(bytes))), queued_at: None },
                    &mut inbox, window, cx);
            }
            d.handle_host_event("local", None, attached(after_stall, 22), &mut inbox, cx);
            bridge.enqueue_test(message(stream(22, data(b"tail"))));
            while let Some(item) = inbox.try_recv() {
                d.drain(item, &mut inbox, window, cx);
            }
            assert_eq!(peek(d), (StreamPhase::Ready, None, Some(22)));
            let text = d.peek.as_ref().unwrap().tab.vt.as_ref().unwrap().plain_text();
            assert!(text.contains("early tail") && !text.contains("discard"), "{text}");

            for active in [false, true] {
                d.focus_ctl.window_active = active;
                d.record_focus_control();
                d.ensure_selected_attached();
                d.select_agent(&entry, window);
                assert_eq!(peek(d), (StreamPhase::Ready, None, Some(22)));
            }
            assert!(d.bridge.test_attach_requests.as_ref().unwrap().borrow().is_empty());

            let unsettled = std::sync::Arc::new(crate::host_bridge::PeekClaim::default());
            let peek_view = d.peek.as_mut().unwrap();
            peek_view.tab.begin_control_claim(777, 1);
            peek_view.claim = Some(unsettled.clone());
            assert!(!d.handle_tab_frame("local", &child.id, 21, TabFrame::Close(String::new())));
            assert!(d.handle_tab_frame("local", &child.id, 22, TabFrame::Close(String::new())));
            assert_eq!(peek(d), (StreamPhase::Failed, None, None));
            assert!(d.peek.as_ref().unwrap().tab.is_running());
            d.select_agent(&entry, window);
            let before_reconnect = peek(d).1.unwrap();
            assert_eq!(unsettled.test_closed(), Some((None, true)));
            assert_eq!(d.focus_ctl.peek_releasing.get(&("local".into(), child.id.clone())), Some(&777));

            for state in [
                ConnectionState::Reconnecting { attempt: 1, reason: "test".into() },
                ConnectionState::Connected { host_id: "local".into(), conn_id: 2, features: vec![] },
            ] {
                d.handle_host_event("local", None, BridgeEvent::StateChanged(state), &mut inbox, cx);
                assert_eq!(peek(d), (StreamPhase::Detached, None, None));
                d.ensure_selected_attached();
                assert_eq!(peek(d), (StreamPhase::Detached, None, None));
            }
            d.apply_catalog("local", 2, 2, catalog, cx);
            let reconnected = peek(d).1.unwrap();
            assert!(reconnected > before_reconnect);
            assert_eq!(d.focus_ctl.focus_control.as_ref().unwrap().conn_id, Some(2));
            // A channel number can be reused on the new connection.
            let request_count = d.test_tab_requests.len();
            d.handle_host_event("local", None, attached(before_reconnect, 21), &mut inbox, cx);
            assert_eq!(peek(d).1, Some(reconnected));
            assert_eq!(d.test_tab_requests.len(), request_count, "no detach on the new connection");
            d.handle_host_event("local", None, attached(reconnected, 21), &mut inbox, cx);
            assert!(d.handle_tab_frame("local", &child.id, 21, data(b"reconnected")));
            assert_eq!(peek(d), (StreamPhase::Ready, None, Some(21)));
            assert_eq!(d.peek.as_ref().unwrap().tab.control.conn_id, Some(2));
            assert_eq!(d.bridge.test_attach_requests.as_ref().unwrap().take().len(), 2);
        }));
    }

    #[gpui::test]
    fn backdrop_paints_behind_peek_and_child_modal_terminals(cx: &mut TestAppContext) {
        use crate::{TabView, terminal_layer::PaintTrace, tests::tab_rec};

        let (view, cx, normal) = fixture(cx);
        let a = tab_rec(41, true).id;
        let b = tab_rec(42, true).id;
        let child = tab_rec(43, true).id;
        cx.update(|_, app| {
            app.set_global(PaintTrace::default());
            view.update(app, |d, cx| {
                d.bridge.test_attach_requests = Some(Default::default());
                for n in [41, 42] {
                    let mut record = tab_rec(n, true);
                    record.parent_session_id = Some(normal.clone());
                    d.machines[0].background.push(("rm_bg_local".into(), TabView::from_record(&record, (80, 24))));
                }
                let mut record = tab_rec(43, true);
                record.parent_session_id = Some(normal.clone());
                let mut tab = TabView::from_record(&record, (80, 24));
                tab.parked = true;
                let room = d.room_mut().unwrap();
                room.layout.append_tab(child.clone());
                room.tabs.push(tab);
                assert!(d.handle_tab_frame("local", &normal, CH, data(b"normal")));
                cx.notify();
            });
        });

        let check = |cx: &mut VisualTestContext, id: &str, marker: &str, modal: bool| {
            cx.run_until_parked();
            let bounds = modal.then(|| cx.debug_bounds("child-modal-backdrop").unwrap());
            let (_, _, rows) = snapshot(cx, &view, id);
            assert!(rows.iter().any(|(_, text)| text.contains(marker)), "{rows:?}");
            cx.update(|_, app| {
                let trace = &app.global::<PaintTrace>().0;
                assert_eq!(trace.last(), Some(&"chrome"));
                let terminal = trace.iter().position(|pass| *pass == "terminal").unwrap();
                assert_eq!(view.read(app).terminal_backdrop.get(), bounds);
                if modal {
                    assert_eq!(terminal, 1, "{trace:?}");
                    assert_eq!(trace[0], "backdrop");
                } else {
                    assert_eq!(terminal, 0, "{trace:?}");
                }
            });
        };
        check(cx, &normal, "normal", false);
        for (id, marker) in [(&a, "preview A"), (&b, "preview B"), (&a, "preview A again")] {
            cx.update(|window, app| view.update(app, |d, cx| {
                assert!(d.open_background_peek("local", "rm_bg_local", id, window));
                attach(d, id);
                assert!(d.handle_tab_frame("local", id, CH, data(marker.as_bytes())));
                cx.notify();
            }));
            check(cx, id, marker, true);
        }
        cx.deactivate_window();
        check(cx, &a, "preview A again", true);
        cx.update(|window, _| window.activate_window());
        check(cx, &a, "preview A again", true);
        let dismiss = |cx: &mut VisualTestContext| {
            let backdrop = cx.debug_bounds("child-modal-backdrop").unwrap();
            cx.simulate_click(point(backdrop.left() + px(2.), backdrop.center().y), Modifiers::none());
            cx.run_until_parked();
        };
        dismiss(cx);
        check(cx, &normal, "normal", false);

        cx.update(|_, app| view.update(app, |d, cx| {
            assert!(d.room_mut().unwrap().select_tab_by_id(&child));
            assert!(d.child_modal_open());
            attach(d, &child);
            assert!(d.handle_tab_frame("local", &child, CH, data(b"child modal")));
            cx.notify();
        }));
        check(cx, &child, "child modal", true);
        dismiss(cx);
        check(cx, &normal, "normal", false);
    }

    #[test]
    fn readonly_viewport_unowned_epoch_floor() {
        for (floor, expected) in [(3, ControlMode::Control), (4, ControlMode::Readonly)] {
            for attach in [false, true] {
                let mut tab =
                    crate::TabView::from_record(&crate::tests::tab_rec(1, true), (80, 24));
                tab.control.conn_id = Some(1);
                tab.channel = Some(CH);
                tab.begin_control_claim(9, 1);
                let pty = tab.pty_id().unwrap();
                let mode = if floor == 3 {
                    ControlMode::Readonly
                } else {
                    ControlMode::Control
                };
                tab.observe_control(1, pty, mode, Some(floor));
                tab.observe_control(1, pty, ControlMode::Readonly, None);
                if attach {
                    let handle = TabStreamHandle {
                        tab_id: tab.id.clone(),
                        run_generation: tab.run_generation,
                        channel: CH,
                        mode: ControlMode::Control,
                        control_epoch: 4,
                        cols: 80,
                        rows: 24,
                    };
                    assert!(accept_tab_attach(Some(&mut tab), &handle).is_none());
                } else {
                    tab.finish_control_claim(9, 1, Ok(4));
                }
                assert_eq!(tab.mode, expected);
            }
        }
    }

    #[test]
    fn readonly_viewport_claim_scope_and_epoch_ordering() {
        let fixture = || {
            let mut tab = crate::TabView::from_record(&crate::tests::tab_rec(1, true), (80, 24));
            tab.channel = Some(CH);
            tab.control.conn_id = Some(1);
            tab.begin_control_claim(9, 1);
            tab
        };
        for demotion in [Some(6), None] {
            let mut tab = fixture();
            let pty = tab.pty_id().unwrap();
            tab.observe_control(1, pty, ControlMode::Control, Some(5));
            assert_eq!(tab.mode, ControlMode::Readonly);
            tab.observe_control(1, pty, ControlMode::Readonly, demotion);
            tab.finish_control_claim(9, 1, Ok(5));
            assert_eq!(tab.mode, ControlMode::Readonly);
        }
        let mut tab = fixture();
        let pty = tab.pty_id().unwrap();
        assert!(!tab.observe_control(2, pty, ControlMode::Readonly, Some(6)));
        assert!(!tab.observe_control(1, pty + 1, ControlMode::Readonly, Some(6)));
        tab.finish_control_claim(8, 1, Ok(5));
        tab.finish_control_claim(9, 2, Ok(5));
        assert_eq!(tab.mode, ControlMode::Readonly);
        tab.finish_control_claim(9, 1, Ok(5));
        assert_eq!(tab.mode, ControlMode::Control);
        assert!(!tab.reconcile_size((80, 24)));
        assert!(tab.reconcile_size((100, 30)));
        assert!(!tab.reconcile_size((100, 30)));
        assert_eq!(tab.server_size, (80, 24));
        tab.observe_control(1, pty, ControlMode::Control, Some(5));
        tab.observe_control(1, pty, ControlMode::Readonly, None);
        assert_eq!(tab.mode, ControlMode::Readonly);
        for replace_channel in [false, true] {
            let mut tab = fixture();
            if replace_channel {
                tab.channel = Some(CH + 1);
            } else {
                tab.run_generation += 1;
            }
            tab.finish_control_claim(9, 1, Ok(5));
            assert_eq!(tab.mode, ControlMode::Readonly);
        }
    }

    #[gpui::test]
    fn readonly_alt_scroll_selection_and_focus_control(cx: &mut TestAppContext) {
        let (view, cx, id) = fixture(cx);
        for peek in [false, true] {
            if peek {
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let tab = d.room().unwrap().focused_tab().unwrap().metadata_copy();
                        d.peek = Some(PeekState {
                            host: "local".into(),
                            room: "background".into(),
                            tab,
                            claim: None,
                        });
                        attach(d, &id);
                        cx.notify();
                    })
                });
            }
            fit(cx, &view, LEFT_BODY, 24);
            frame(
                cx,
                &view,
                &id,
                data(format!("\x1b[?1049h\x1b[?1000h{}", lines(0..40))),
            );
            let state = |cx: &mut VisualTestContext| {
                let (_, viewport, _) = snapshot(cx, &view, &id);
                assert_eq!(
                    viewport.vt_history, 0,
                    "alternate screen has no Ghostty history"
                );
                viewport.first_visible_row
            };
            assert_eq!(state(cx), 16);
            wheel(cx, &view, 1);
            assert_eq!(state(cx), 15);
            cx.simulate_keystrokes("shift-pageup");
            assert_eq!(state(cx), 0);
            cx.simulate_keystrokes("shift-pagedown");
            assert_eq!(state(cx), 16);
            cx.simulate_keystrokes("shift-home");
            assert_eq!(state(cx), 0);
            cx.simulate_keystrokes("shift-end");
            assert_eq!(state(cx), 16);
            let (body, _, _) = snapshot(cx, &view, &id);
            let (w, h) = cx.update(|_, app| {
                let grid = view.read(app).terminal_font_grid();
                (grid.width, grid.height)
            });
            let start = body.origin + point(px(w * 0.5), px(h * 0.5));
            let end = body.origin + point(px(w * 2.5), px(h * 1.5));
            cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
            cx.simulate_keystrokes(if cfg!(target_os = "macos") {
                "cmd-c"
            } else {
                "ctrl-shift-c"
            });
            assert_eq!(
                cx.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
                    .as_deref(),
                Some("R16\nR17")
            );
            wheel(cx, &view, 1);
            cx.simulate_keystrokes("x");
            assert!(
                requests(cx, &view).is_empty(),
                "readonly gestures must not emit DATA or RESIZE"
            );

            cx.update(|_, app| {
                view.update(app, |d, _| {
                    let conn = d.connection_id("local");
                    d.find_tab_mut("local", &id).unwrap().control.conn_id = conn;
                    d.record_focus_control();
                    d.advance_focus_control();
                })
            });
            assert_eq!(
                requests(cx, &view),
                [TestTerminalRequest::Claim("local".into(), id.clone(), true)]
            );
            assert_eq!(state(cx), 15, "the click alone does not grant control");
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut inbox = HostBridge::new(&[]).take_inbox();
                    let pending = d
                        .terminal_tab("local", &id)
                        .unwrap()
                        .control
                        .pending
                        .unwrap();
                    d.handle_host_event(
                        "local",
                        None,
                        BridgeEvent::TabClaimFinished {
                            request: pending.request,
                            tab_id: id.clone(),
                            conn_id: pending.conn_id,
                            control_epoch: Ok(5),
                        },
                        &mut inbox,
                        cx,
                    );
                    assert_eq!(
                        d.terminal_tab("local", &id)
                            .unwrap()
                            .surface
                            .local_scroll_from_bottom,
                        0
                    );
                    cx.notify();
                })
            });
            cx.run_until_parked();
            assert!(
                matches!(requests(cx, &view).as_slice(), [TestTerminalRequest::Resize(host, CH, _, _)] if host == "local")
            );
            cx.simulate_keystrokes("x");
            assert_eq!(
                requests(cx, &view),
                [TestTerminalRequest::Data("local".into(), CH, b"x".to_vec())]
            );
        }
    }
}

#[test]
fn peek_layout_and_shortcuts() {
    assert!(crate::peek_close_key(
        "escape",
        false,
        ControlMode::Readonly
    ));
    assert!(!crate::peek_close_key(
        "escape",
        false,
        ControlMode::Control
    ));
    assert!(crate::peek_close_key("w", true, ControlMode::Control));
    assert!(!crate::peek_close_key("w", false, ControlMode::Control));
    assert!(crate::peek_release_allowed(false, true));
    assert!(!crate::peek_release_allowed(true, true));
    assert!(!crate::peek_release_allowed(false, false));
    for key in [",", "<"] {
        assert!(crate::settings_key(
            key,
            Modifiers {
                control: true,
                shift: true,
                ..Default::default()
            },
            false
        ));
    }
    for (percent, expected_header) in [(50, 10.), (100, 21.), (200, 42.)] {
        let scale = crate::UiScale::from_percent(percent);
        let rect = crate::PaneRect {
            x: 0.,
            y: 10.,
            w: 180.,
            h: 35.,
        };
        let header = crate::pane_header_height(scale, true);
        assert_eq!(header, expected_header);
        assert_eq!(crate::pane_header_height(scale, false), 0.);
        let body = crate::pane_body_rect(rect, header);
        assert_eq!(body.y, 10. + expected_header);
        assert_eq!(body.h, (35. - expected_header).max(0.));
        assert!(crate::scaled_pane_grid(body, 8., 14., scale).1 >= 1);
    }
    let mut tab = TabView::from_record(&tab_rec(1, true), (80, 24));
    tab.activity = Some(crate::TabActivity {
        tab_id: tab.id.clone(),
        run_generation: 1,
        agent_status: None,
        foreground: None,
        activity_seq: 6,
        seen_seq: 5,
    });
    assert_eq!(tab.unseen_sequence(), Some(6));
    tab.pending_seen_seq = 6;
    assert_eq!(tab.unseen_sequence(), None);
    tab.pending_seen_seq = 0;
    tab.activity.as_mut().unwrap().seen_seq = 6;
    assert_eq!(tab.unseen_sequence(), None);
}

mod arbitration {
    use super::super::{
        FocusControlState, FocusHost, FocusTargetKind,
        model::{FocusEffect, FocusTarget},
        record_focus_control,
    };
    use crate::{
        MachineView, PeekState, RoomView, TabView, host_bridge::HostBridge, layout::PaneRect,
        ui_scale::UiScale,
    };
    use ddg_agents_proto::terminal::ControlMode;
    use gpui::{FocusHandle, Window};
    struct MockFocusHost {
        state: FocusControlState,
        tab: TabView,
        blocked: bool,
        effects: Vec<&'static str>,
    }
    impl FocusHost for MockFocusHost {
        fn focus_state(&self) -> &FocusControlState {
            &self.state
        }
        fn focus_state_mut(&mut self) -> &mut FocusControlState {
            &mut self.state
        }
        fn bridge(&self) -> &HostBridge {
            unreachable!()
        }
        fn root_focus(&self) -> FocusHandle {
            unreachable!()
        }
        fn focus_kind(&self) -> FocusTargetKind {
            FocusTargetKind::Normal
        }
        fn active_host_id(&self) -> &str {
            unreachable!()
        }
        fn active_terminal_target(&self) -> Option<(&str, &TabView)> {
            Some(("local", &self.tab))
        }
        fn find_tab_mut(&mut self, _host: &str, _tab: &str) -> Option<&mut TabView> {
            unreachable!()
        }
        fn machine(&self, _host: &str) -> Option<&MachineView> {
            unreachable!()
        }
        fn connection_id(&self, _host: &str) -> Option<u64> {
            Some(6)
        }
        fn room(&self) -> Option<&RoomView> {
            unreachable!()
        }
        fn room_mut(&mut self) -> Option<&mut RoomView> {
            unreachable!()
        }
        fn peek(&self) -> Option<&PeekState> {
            unreachable!()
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
        fn has_plugin_overlay(&self) -> bool {
            unreachable!()
        }
        fn plugin_releasing(&self, _host: &str, _tab: &str) -> bool {
            unreachable!()
        }
        fn claim_plugin_focus(&mut self, _host: &str, _tab: &str) -> Option<u64> {
            unreachable!()
        }
        fn detach_plugin_peek(&mut self, _peek: PeekState) {
            unreachable!()
        }
        fn observe_plugin_view(&mut self) {
            unreachable!()
        }
        fn focus_intent_blocked(&self) -> bool {
            self.blocked
        }
        fn has_pending_paste(&self) -> bool {
            unreachable!()
        }
        fn terminal_has_keyboard(&self) -> bool {
            unreachable!()
        }
        fn is_active_connected(&self) -> bool {
            unreachable!()
        }
        fn mark_active_seen(&mut self) {
            unreachable!()
        }
        fn cancel_attachment(&mut self) {
            self.effects.push("attachment")
        }
        fn cancel_stale_file_drop(&mut self) {
            self.effects.push("drop")
        }
        fn cancel_pending_file_drop(&mut self) {
            unreachable!()
        }
        fn invalidate_tab_drag(&mut self) {
            unreachable!()
        }
        fn invalidate_find_if_stale(&mut self, _window: &mut Window) {
            unreachable!()
        }
        fn focus_terminal_or_find(&self, _window: &mut Window) {
            unreachable!()
        }
        fn font_grid(&self) -> (&'static str, f32, f32) {
            unreachable!()
        }
        fn ui_scale(&self) -> UiScale {
            unreachable!()
        }
        fn panes_for_focus(&self) -> Vec<(String, PaneRect)> {
            unreachable!()
        }
        fn viewport_grid(&self) -> (u16, u16) {
            unreachable!()
        }
        fn measure_peek_viewport(&mut self, _host: &str, _window: &Window) -> ((u16, u16), bool) {
            unreachable!()
        }
        fn note_pane_attach(&mut self, _host: &str, _room: &str, _tab: &str) {
            unreachable!()
        }
    }
    fn target(conn: u64) -> FocusTarget {
        FocusTarget {
            host_id: "local".into(),
            tab_id: "tab".into(),
            run_generation: 5,
            kind: FocusTargetKind::Normal,
            conn_id: Some(conn),
        }
    }
    #[test]
    fn focus_intent_is_connection_scoped_and_consumed_once() {
        let mut state = FocusControlState::new(true);
        state.begin_intent();
        state.record_target(target(1));
        assert!(state.advance(target(2), ControlMode::Readonly).is_none());
        assert!(matches!(
            state.advance(target(1), ControlMode::Readonly),
            Some(FocusEffect::Claim { connection: 1, .. })
        ));
        assert!(state.advance(target(1), ControlMode::Readonly).is_none());
    }
    #[test]
    fn focus_controller_cancels_transients_and_rejects_blocked_intent() {
        let mut host = MockFocusHost {
            state: FocusControlState::new(true),
            tab: TabView::from_record(&crate::tests::tab_rec(1, true), (80, 24)),
            blocked: false,
            effects: vec![],
        };
        record_focus_control(&mut host);
        assert!(host.state.focus_control.is_some());
        host.blocked = true;
        record_focus_control(&mut host);
        assert!(host.state.focus_control.is_none());
        assert!(!host.state.startup_focus);
        assert_eq!(host.effects, ["drop", "attachment", "drop", "attachment"]);
    }
}
