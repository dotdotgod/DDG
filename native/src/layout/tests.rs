use super::PaneDrag;
use super::geometry::*;
use crate::file_drop::tests::integration::{overlay, peek, setup};
use crate::tests::{
    headless::{
        LEFT, LEFT_BODY, RIGHT, click_settings_control, connected_terminals, desktop,
        desktop_with_prefs, observe_input, status,
    },
    room_rec, split_room_rec, tab_rec,
};
use crate::{
    Catalog, HostBridge, HostProfile, MachineView, Modifiers, PaneNode, PlatformDropEvent,
    RoomView, SplitAxis, TabAction, TabView, UiScale, sync_machine_rooms, tab_action,
};
use gpui::{TestAppContext, VisualTestContext};
use gpui::{px, size};

mod geometry_tests {

    use super::super::geometry::*;
    use ddg_agents_proto::host::{PaneNode, SplitAxis};

    fn rect(x: f32, y: f32, w: f32, h: f32) -> PaneRect {
        PaneRect { x, y, w, h }
    }

    fn split(axis: SplitAxis, ratio_bp: u16, first: PaneNode, second: PaneNode) -> PaneNode {
        PaneNode::Split {
            axis,
            ratio_bp,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    fn leaf(id: &str) -> PaneNode {
        PaneNode::leaf(id.into())
    }

    #[test]
    fn nested_layout_accounts_for_origins_rounding_and_dividers() {
        let tree = split(
            SplitAxis::Horizontal,
            3500,
            leaf("a"),
            split(SplitAxis::Vertical, 6000, leaf("b"), leaf("c")),
        );
        let (panes, hits) = compute_layout(&tree, rect(10., 20., 205., 104.), PANE_DIVIDER);
        assert_eq!(
            panes,
            [
                ("a".into(), rect(10., 20., 71., 104.)),
                ("b".into(), rect(84., 20., 131., 61.)),
                ("c".into(), rect(84., 84., 131., 40.))
            ]
        );
        assert_eq!(
            hits,
            [
                DividerHit {
                    path: vec![],
                    axis: SplitAxis::Horizontal,
                    rect: rect(81., 20., 3., 104.),
                    parent_origin: 10.,
                    parent_extent: 202.
                },
                DividerHit {
                    path: vec![SplitSide::Second],
                    axis: SplitAxis::Vertical,
                    rect: rect(84., 81., 131., 3.),
                    parent_origin: 20.,
                    parent_extent: 101.
                },
            ]
        );
        let (panes, hits) = compute_layout(&tree, rect(0., 0., 1., 2.), PANE_DIVIDER);
        assert!(panes.iter().all(|(_, r)| r.w == 0.0));
        assert_eq!(hits[1].parent_extent, 0.0);
        assert_eq!(
            compute_layout(&leaf("a"), rect(2., 3., 4., 5.), PANE_DIVIDER),
            (vec![("a".into(), rect(2., 3., 4., 5.))], vec![])
        );
    }

    #[test]
    fn grid_uses_each_pane_size_and_caps_terminal_dimensions() {
        assert_eq!(pane_grid(rect(0., 0., 83., 45.), 8., 14.), (10, 3));
        assert_eq!(pane_grid(rect(0., 0., 0., 1.), 8., 14.), (1, 1));
        assert_eq!(pane_grid(rect(0., 0., 9000., 9000.), 8., 14.), (500, 300));
    }

    #[test]
    fn drag_ratio_clamps_and_only_updates_target_split() {
        assert_eq!(ratio_bp_from_cursor(40., 30., 40.), 2500);
        assert_eq!(ratio_bp_from_cursor(20., 30., 40.), 1500);
        assert_eq!(ratio_bp_from_cursor(80., 30., 40.), 8500);
        assert_eq!(ratio_bp_from_cursor(30.5, 30., 0.), 5000);
        assert_eq!(ratio_bp_from_cursor(31., 30., 3.), 3333);
        let mut tree = split(
            SplitAxis::Vertical,
            4000,
            split(SplitAxis::Horizontal, 5000, leaf("a"), leaf("b")),
            leaf("c"),
        );
        assert!(set_ratio_at(&mut tree, &[SplitSide::First], 9000));
        assert_eq!(ratio_at(&tree, &[SplitSide::First]), Some(8500));
        assert_eq!(ratio_at(&tree, &[]), Some(4000));
        assert!(set_ratio_at(&mut tree, &[], 0));
        assert_eq!(ratio_at(&tree, &[]), Some(1500));
        assert!(!set_ratio_at(&mut tree, &[SplitSide::Second], 5000));
        assert!(!set_ratio_at(
            &mut tree,
            &[SplitSide::First, SplitSide::Second, SplitSide::Second],
            5000
        ));
        assert_eq!(ratio_at(&tree, &[SplitSide::First]), Some(8500));
    }

    #[test]
    fn navigate_two_three_and_four_panes() {
        use super::super::NavDir::*;
        let bounds = rect(0., 0., 200., 160.);
        let two = split(SplitAxis::Horizontal, 5000, leaf("a"), leaf("b"));
        let three = split(
            SplitAxis::Horizontal,
            5000,
            leaf("a"),
            split(SplitAxis::Vertical, 3000, leaf("b"), leaf("c")),
        );
        let four = split(
            SplitAxis::Vertical,
            5000,
            split(SplitAxis::Horizontal, 5000, leaf("a"), leaf("b")),
            split(SplitAxis::Horizontal, 5000, leaf("c"), leaf("d")),
        );
        for (tree, from, dir, expected) in [
            (&two, "a", Right, Some("b")),
            (&two, "b", Left, Some("a")),
            (&two, "b", Down, None),
            (&two, "missing", Right, None),
            (&three, "a", Right, Some("c")),
            (&three, "b", Down, Some("c")),
            (&three, "c", Left, Some("a")),
            (&three, "c", Up, Some("b")),
            (&four, "a", Right, Some("b")),
            (&four, "b", Down, Some("d")),
            (&four, "d", Left, Some("c")),
            (&four, "c", Up, Some("a")),
            (&four, "a", Up, None),
            (&four, "c", Left, None),
        ] {
            let (panes, _) = compute_layout(tree, bounds, PANE_DIVIDER);
            assert_eq!(
                navigate_direction(&panes, from, dir).as_deref(),
                expected,
                "{from} {dir:?}"
            );
        }
    }

    #[test]
    fn navigation_prefers_overlap_then_uses_diagonal_fallback() {
        let panes = [
            ("a".into(), rect(0., 0., 30., 30.)),
            ("b".into(), rect(32., 32., 30., 30.)),
            ("c".into(), rect(65., 0., 30., 30.)),
        ];
        assert_eq!(
            navigate_direction(&panes, "a", NavDir::Right).as_deref(),
            Some("c")
        );
        assert_eq!(
            navigate_direction(&panes[..2], "a", NavDir::Right).as_deref(),
            Some("b")
        );
        assert_eq!(
            navigate_direction(&panes, "c", NavDir::Down).as_deref(),
            Some("b")
        );
    }
}

#[test]
fn sidebar_split_ratio_clamping_and_fallback() {
    use super::geometry::{effective_sidebar_split_ratio, sidebar_split_bounds_ratio};

    assert_eq!(sidebar_split_bounds_ratio(200., 48.), (0.24, 0.76));
    assert_eq!(effective_sidebar_split_ratio(0., 200., 48.), 0.24);
    assert_eq!(effective_sidebar_split_ratio(1., 200., 48.), 0.76);
    for (stored, height) in [(0., 48.), (1., 952.)] {
        let rooms = effective_sidebar_split_ratio(stored, 1000., 48.) * 1000.;
        assert!((rooms - height).abs() < 1e-4);
    }
    for usable in [40., 96.] {
        assert_eq!(effective_sidebar_split_ratio(0.9, usable, 48.), 0.5);
    }
    for usable in [0., -1., f32::NAN, f32::INFINITY] {
        assert_eq!(sidebar_split_bounds_ratio(usable, 48.), (0.1, 0.9));
        assert_eq!(effective_sidebar_split_ratio(0., usable, 48.), 0.1);
        assert_eq!(effective_sidebar_split_ratio(1., usable, 48.), 0.9);
    }
    for stored in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(effective_sidebar_split_ratio(stored, 200., 48.), 0.6);
    }
}

#[gpui::test]
fn sidebar_pane_divider_drags_vertically_with_bounds_and_isolation(cx: &mut TestAppContext) {
    use crate::{ControlMode, PERF, SIDEBAR_PANE_MIN_HEIGHT, TEST_PERF};
    use gpui::{
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta, ScrollWheelEvent,
        point,
    };
    let (view, cx) = desktop(cx);
    cx.simulate_resize(size(px(1200.), px(800.)));
    let sent = cx.update(|window, app| {
        view.update(app, |d, cx| {
            connected_terminals(d);
            window.activate_window();
            d.focus_ctl.window_active = true;
            d.focus.focus(window);
            let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
            tab.mode = ControlMode::Control;
            tab.vt.as_mut().unwrap().write(b"\x1b[?1000h\x1b[?1006h");
            cx.notify();
            observe_input(d)
        })
    });
    cx.run_until_parked();
    assert_sidebar_split(cx);

    let footer = sidebar_footer_bottom_offsets(cx);
    let unchanged = |cx: &mut VisualTestContext| {
        (
            cx.debug_bounds("sidebar").unwrap(),
            ["terminal", LEFT, RIGHT].map(|id| cx.debug_bounds(id).unwrap()),
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.focus.is_focused(window) && d.terminal_has_keyboard());
                (
                    d.active_room_id.clone(),
                    d.active_terminal_target().unwrap().1.id.clone(),
                )
            }),
        )
    };
    let baseline = unchanged(cx);
    let heights = sidebar_pane_heights(cx);
    let ratio =
        |cx: &mut VisualTestContext| cx.update(|_, app| view.read(app).layout.sidebar_split_ratio);
    let default_ratio = ratio(cx);
    let drag_active = |cx: &mut VisualTestContext| {
        cx.update(|_, app| view.read(app).layout.sidebar_split_drag.is_some())
    };

    let handle = cx.debug_bounds("sidebar-pane-divider-handle").unwrap();
    for button in [MouseButton::Right, MouseButton::Middle, MouseButton::Left] {
        cx.simulate_event(MouseDownEvent {
            position: handle.center(),
            button,
            click_count: 1,
            ..Default::default()
        });
        assert_eq!(drag_active(cx), button == MouseButton::Left);
        cx.simulate_event(MouseUpEvent {
            position: handle.center(),
            button,
            ..Default::default()
        });
        assert!(!drag_active(cx));
        assert_eq!(ratio(cx), default_ratio);
        assert_eq!(sidebar_pane_heights(cx), heights);
    }
    let wheel = ScrollWheelEvent {
        position: handle.center(),
        delta: ScrollDelta::Lines(point(0., 3.)),
        ..Default::default()
    };
    cx.simulate_event(wheel.clone());
    assert_eq!(ratio(cx), default_ratio);
    assert_eq!(sidebar_pane_heights(cx), heights);

    let start = sidebar_divider_press(cx);
    assert!(drag_active(cx));
    sidebar_divider_move(cx, start + point(px(0.), px(0.25)));
    assert_eq!(ratio(cx), default_ratio);
    assert_eq!(sidebar_pane_heights(cx), heights);

    for (offset, growing, shrinking) in [(65., 0, 1), (-65., 1, 0)] {
        sidebar_divider_move(cx, start + point(px(0.), px(offset)));
        let moved = sidebar_pane_heights(cx);
        assert!(moved[growing] > heights[growing] && moved[shrinking] < heights[shrinking]);
        assert!((moved[0] + moved[1] - heights[0] - heights[1]).abs() <= px(1.));
        assert_eq!(unchanged(cx), baseline);
        assert_sidebar_footer_pinned(cx, footer);
    }

    let split = cx.debug_bounds("sidebar-split").unwrap();
    let min = cx.update(|_, app| px(view.read(app).scale.current.px(SIDEBAR_PANE_MIN_HEIGHT)));
    for (y, direction, small) in [(split.bottom(), 1., 1), (split.top(), -1., 0)] {
        sidebar_divider_move(cx, point(start.x, y + px(direction * 25.)));
        let clamped = sidebar_pane_heights(cx);
        assert!(
            (clamped[small] - min).abs() <= px(1.),
            "{clamped:?}, minimum {min:?}"
        );
        for (pane, heading, list) in [
            ("rooms-pane", "rooms-section", "rooms-scroll"),
            ("agents-pane", "agents-section", "agents-scroll"),
        ] {
            let pane = cx.debug_bounds(pane).unwrap();
            let heading = cx.debug_bounds(heading).unwrap();
            let list = cx.debug_bounds(list).unwrap();
            assert!(pane.top() <= heading.top() && heading.bottom() <= list.top());
            assert!(list.size.height > px(0.) && list.bottom() <= pane.bottom() + px(1.));
        }
        TEST_PERF.set(true);
        PERF.with_borrow_mut(std::mem::take);
        sidebar_divider_move(cx, point(start.x, y + px(direction * 50.)));
        let sample = PERF.with_borrow_mut(std::mem::take);
        TEST_PERF.set(false);
        assert!(!sample.notifies.contains_key("sidebar_split_drag"));
        assert_eq!(sidebar_pane_heights(cx), clamped);
        assert_sidebar_footer_pinned(cx, footer);
    }

    let over_terminal = cx.debug_bounds(LEFT_BODY).unwrap().center();
    sidebar_divider_move(cx, over_terminal);
    cx.simulate_event(ScrollWheelEvent {
        position: over_terminal,
        ..wheel
    });
    assert!(sent.borrow().is_empty());
    assert!(cx.update(|_, app| view.read(app).terminal_mouse.is_none()));
    let moved = sidebar_pane_heights(cx);
    cx.simulate_event(MouseUpEvent {
        position: over_terminal,
        button: MouseButton::Left,
        ..Default::default()
    });
    assert!(!drag_active(cx));
    cx.simulate_event(MouseMoveEvent {
        position: start + point(px(0.), px(30.)),
        pressed_button: None,
        modifiers: Default::default(),
    });
    assert_eq!(sidebar_pane_heights(cx), moved);
    assert_eq!(unchanged(cx), baseline);
    assert_sidebar_footer_pinned(cx, footer);
    assert!(sent.borrow().is_empty());
}

#[gpui::test]
fn sidebar_pane_divider_handles_short_window_zoom_notice_compact_and_cancel(
    cx: &mut TestAppContext,
) {
    use crate::{SIDEBAR_COMPACT_MAX, SIDEBAR_PANE_MIN_HEIGHT};
    use gpui::{MouseButton, MouseUpEvent, point};

    let path_dir = tempfile::tempdir().unwrap();
    let prefs_path = path_dir.path().join("ui.json");
    let (view, cx) = desktop(cx);
    let normal = size(px(1000.), px(800.));
    cx.simulate_resize(normal);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            window.activate_window();
            d.scale.ui_prefs_path = Some(prefs_path.clone());
            d.active_room_id = None;
            d.machines[0].rooms.clear();
            d.agent_ui.invalidate();
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert_sidebar_split(cx);
    let footer = sidebar_footer_bottom_offsets(cx);
    let start = sidebar_divider_press(cx);
    let bottom = cx.debug_bounds("sidebar-split").unwrap().bottom();
    let end = point(start.x, bottom - px(1.));
    sidebar_divider_move(cx, end);
    cx.simulate_event(MouseUpEvent {
        position: end,
        button: MouseButton::Left,
        ..Default::default()
    });
    let ratio =
        |cx: &mut VisualTestContext| cx.update(|_, app| view.read(app).layout.sidebar_split_ratio);
    let preferred = ratio(cx);
    let preferred_heights = sidebar_pane_heights(cx);
    assert!(preferred > 0.85);
    let drag_active = |cx: &mut VisualTestContext| {
        cx.update(|_, app| view.read(app).layout.sidebar_split_drag.is_some())
    };
    let geometry = |cx: &mut VisualTestContext| {
        let split = cx.debug_bounds("sidebar-split").unwrap();
        let rooms = cx.debug_bounds("rooms-pane").unwrap();
        let agents = cx.debug_bounds("agents-pane").unwrap();
        let handle = cx.debug_bounds("sidebar-pane-divider-handle").unwrap();
        assert!(rooms.size.height >= px(0.) && agents.size.height >= px(0.));
        assert!(rooms.top() >= split.top() && agents.bottom() <= split.bottom() + px(1.));
        // GPUI rounds the measured handle and flex pane bounds separately.
        assert!(
            rooms.bottom() <= handle.top() + px(1.) && handle.bottom() <= agents.top() + px(1.),
            "panes overlap divider: {rooms:?} / {handle:?} / {agents:?}",
        );
        assert!(split.bottom() < cx.debug_bounds("settings-btn").unwrap().top());
        (split, handle)
    };

    sidebar_divider_press(cx);
    assert!(drag_active(cx));
    let short = size(normal.width, px(420.));
    cx.simulate_resize(short);
    assert!(!drag_active(cx), "window resize must end the drag");
    assert_sidebar_footer_pinned(cx, footer);

    let zoom = |cx: &mut VisualTestContext, pct| {
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.apply_ui_scale(UiScale::from_percent(pct), window, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
    };
    sidebar_divider_press(cx);
    assert!(drag_active(cx));
    zoom(cx, 150);
    assert!(!drag_active(cx), "zoom must end the drag");
    let zoomed_footer = sidebar_footer_bottom_offsets(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.notice = Some(
                "This sidebar notice wraps across multiple lines in the zoomed sidebar.".into(),
            );
            cx.notify();
        })
    });
    cx.run_until_parked();
    let (split, handle) = geometry(cx);
    let notice = cx.debug_bounds("sidebar-notice").unwrap();
    assert!(notice.size.height > px(30.) && notice.top() >= split.bottom());
    assert!(notice.bottom() <= cx.debug_bounds("settings-btn").unwrap().top());
    assert_sidebar_footer_pinned(cx, zoomed_footer);
    assert_eq!(ratio(cx), preferred);

    let min = px(UiScale::from_percent(150).px(SIDEBAR_PANE_MIN_HEIGHT));
    let usable = split.size.height - handle.size.height;
    assert!(usable > min * 2.);
    assert!((sidebar_pane_heights(cx)[1] - min).abs() <= px(1.));
    cx.simulate_resize(size(short.width, short.height - usable + min * 1.5));
    cx.run_until_parked();
    let (split, handle) = geometry(cx);
    assert!(split.size.height - handle.size.height <= min * 2.);
    let tight = sidebar_pane_heights(cx);
    assert!(tight[0] > px(0.) && (tight[0] - tight[1]).abs() <= px(1.));
    let start = sidebar_divider_press(cx);
    assert!(!drag_active(cx));
    sidebar_divider_move(cx, start + point(px(0.), px(30.)));
    assert_eq!(ratio(cx), preferred);
    assert_eq!(sidebar_pane_heights(cx), tight);
    assert_sidebar_footer_pinned(cx, zoomed_footer);

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.notice = None;
            cx.notify();
        })
    });
    zoom(cx, 100);
    cx.simulate_resize(normal);
    cx.run_until_parked();
    assert_eq!(ratio(cx), preferred);
    assert_eq!(sidebar_pane_heights(cx), preferred_heights);
    assert_sidebar_footer_pinned(cx, footer);

    cx.simulate_resize(size(px(260.), normal.height));
    let sidebar = cx.debug_bounds("sidebar").unwrap();
    assert!(sidebar.size.width <= px(UiScale::from_percent(100).px(SIDEBAR_COMPACT_MAX)));
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.machines[0].rooms.is_empty());
        assert!(d.agent_rows().is_empty());
    });
    let start = sidebar_divider_press(cx);
    assert!(drag_active(cx));
    sidebar_divider_move(cx, start - point(px(0.), px(75.)));
    let compact_heights = sidebar_pane_heights(cx);
    assert!(compact_heights[0] < preferred_heights[0]);
    geometry(cx);

    cx.deactivate_window();
    assert!(!drag_active(cx), "window deactivation must end the drag");
    sidebar_divider_move(cx, start);
    assert_eq!(sidebar_pane_heights(cx), compact_heights);
    assert!(
        !prefs_path.exists(),
        "divider dragging must not save ui.json"
    );
}

#[gpui::test]
fn sidebar_split_keeps_ratio_and_scrolls_each_list_independently(cx: &mut TestAppContext) {
    use crate::{ConnectionState, HostProfile, MachineView};
    use gpui::{ScrollDelta, ScrollWheelEvent, point};

    const ROOM: &str = "room-row:local:rm_00000000000000000000000001";
    const LAST_ROOM: &str = "room-row:local:rm_00000000000000000000000040";
    const AGENT: &str = "agent-row:local:ses_00000000000000000000000041";
    let (view, cx) = desktop(cx);
    cx.simulate_resize(size(px(900.), px(500.)));
    let baseline = sidebar_footer_bottom_offsets(cx);
    let short_room_height = cx.debug_bounds(ROOM).unwrap().size.height;
    assert_sidebar_split(cx);

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.machines[0].rooms.clear();
            d.active_room_id = None;
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.machines[0].rooms.is_empty() && d.agent_rows().is_empty());
    });
    assert_sidebar_split(cx);
    assert_sidebar_footer_pinned(cx, baseline);

    for grouped in [false, true] {
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                if grouped {
                    let mut profile = HostProfile::local_default();
                    profile.id = "remote".into();
                    d.machines.push(MachineView::new(profile));
                } else {
                    d.machines[0].rooms = (1..=40)
                        .map(|id| {
                            let rec = tab_rec(100 + id, true);
                            let tab = TabView::from_record(&rec, (80, 24));
                            RoomView::from_record(&room_rec(id, vec![rec]), vec![tab])
                        })
                        .collect();
                    d.machines[0].conn_state = ConnectionState::Connected {
                        host_id: "local".into(),
                        conn_id: 1,
                        features: vec![],
                    };
                    d.machines[0].background.extend((41..=80).map(|id| {
                        let tab = TabView::from_record(&tab_rec(id, true), (80, 24));
                        ("rm_bg_scroll".into(), tab)
                    }));
                    d.agent_ui.invalidate();
                }
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert_sidebar_split(cx);
        assert_sidebar_footer_pinned(cx, baseline);
        if grouped {
            for id in ["machine-add:local", "machine-add:remote"] {
                assert!(cx.debug_bounds(id).is_some());
            }
            // GPUI 0.2.2 retains removed debug bounds; the former button must not hit.
            click_settings_control(cx, "add-room");
            cx.update(|_, app| assert!(view.read(app).test_launch_requests.is_empty()));
        } else {
            assert!(cx.debug_bounds("add-room").is_some());
        }
        let room = cx.debug_bounds(ROOM).unwrap();
        let agent = cx.debug_bounds(AGENT).unwrap();
        let last_room = cx.debug_bounds(LAST_ROOM).unwrap();
        assert_eq!(short_room_height, room.size.height);
        assert_eq!(short_room_height, last_room.size.height);
        assert!(last_room.top() > cx.debug_bounds("rooms-scroll").unwrap().bottom());

        let fixed = [
            "rooms-section",
            "agents-section",
            "sidebar-pane-divider",
            "settings-btn",
            "add-machine-btn",
        ];
        let before = fixed.map(|id| cx.debug_bounds(id).unwrap());
        let wheel = |cx: &mut VisualTestContext, list, dy| {
            let position = cx.debug_bounds(list).unwrap().center();
            cx.simulate_event(ScrollWheelEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                ..Default::default()
            });
            cx.run_until_parked();
        };
        wheel(cx, "rooms-scroll", -60.);
        let scrolled_room = cx.debug_bounds(ROOM).unwrap();
        assert!(scrolled_room.top() < room.top());
        assert_eq!(scrolled_room.size.height, room.size.height);
        assert_eq!(cx.debug_bounds(AGENT), Some(agent));
        assert_eq!(fixed.map(|id| cx.debug_bounds(id).unwrap()), before);

        wheel(cx, "agents-scroll", -60.);
        assert!(cx.debug_bounds(AGENT).unwrap().top() < agent.top());
        assert_eq!(cx.debug_bounds(ROOM), Some(scrolled_room));
        assert_eq!(fixed.map(|id| cx.debug_bounds(id).unwrap()), before);
        wheel(cx, "rooms-scroll", 60.);
        wheel(cx, "agents-scroll", 60.);
    }

    cx.simulate_resize(size(px(750.), px(420.)));
    assert_sidebar_split(cx);
    assert_sidebar_footer_pinned(cx, baseline);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.apply_ui_scale(UiScale::from_percent(150), window, cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert_sidebar_split(cx);
}

#[gpui::test]
fn split_panes_render_side_by_side_and_zoom_fills_terminal(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let left = cx.debug_bounds(LEFT).unwrap();
    let right = cx.debug_bounds(RIGHT).unwrap();
    assert_eq!(left.origin.y, right.origin.y);
    assert!(left.origin.x + left.size.width < right.origin.x);
    cx.update(|_, app| {
        view.update(app, |desktop, cx| {
            desktop.toggle_zoom();
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds(RIGHT).is_none());
    assert_eq!(cx.debug_bounds(LEFT), cx.debug_bounds("terminal"));
}

#[test]
fn scaled_layout_keeps_sidebar_and_split_dividers_in_pointer_coordinates() {
    use crate::{
        PANE_INSET, PaneRect, RESET_BANNER_HEIGHT, TAB_BAR_HEIGHT_REM, UiScale, point, px,
        scaled_pane_grid,
    };
    for (pct, expected_side) in [(50, 105.), (100, 209.), (150, 314.), (200, 418.)] {
        let scale = UiScale::from_percent(pct);
        let side = sidebar_px(190., scale, 1200.);
        assert_eq!(side, expected_side);
        assert_eq!(sidebar_px(190., scale, 120.), 66.);
        assert_eq!(sidebar_px(0., scale, 2000.), scale.px(SIDEBAR_MIN));
        assert_eq!(sidebar_px(999., scale, 2000.), scale.px(SIDEBAR_MAX));
        let new_side = side + 20.;
        assert_eq!(
            sidebar_px(new_side / scale.factor(), scale, 1200.),
            new_side
        );
        let x = side + scale.px(DIVIDER_WIDTH);
        let y = (TAB_BAR_HEIGHT_REM * scale.rem_px()).round() + scale.px(RESET_BANNER_HEIGHT);
        let bounds = PaneRect {
            x: 0.,
            y: 0.,
            w: 1200. - x,
            h: 800. - y,
        };
        let thickness = scale.px(PANE_DIVIDER);
        for axis in [SplitAxis::Horizontal, SplitAxis::Vertical] {
            let node = PaneNode::Split {
                axis,
                ratio_bp: 5000,
                first: Box::new(PaneNode::Leaf {
                    tab_id: "left".into(),
                }),
                second: Box::new(PaneNode::Leaf {
                    tab_id: "right".into(),
                }),
            };
            let (panes, dividers) = compute_layout(&node, bounds, thickness);
            let hit = &dividers[0];
            let first = panes[0].1;
            let second = panes[1].1;
            let (origin, first_extent, second_origin, divider) = match axis {
                SplitAxis::Horizontal => (x, first.w, second.x, hit.rect.w),
                SplitAxis::Vertical => (y, first.h, second.y, hit.rect.h),
            };
            assert_eq!(divider, thickness);
            assert_eq!(second_origin, first_extent + thickness);
            let grab_offset = thickness / 2.;
            let drag = PaneDrag {
                host_id: String::new(),
                room_id: String::new(),
                group_idx: 0,
                path: hit.path.clone(),
                axis,
                parent_origin: hit.parent_origin,
                parent_extent: hit.parent_extent,
                canvas_origin: origin,
                grab_offset,
                dirty: false,
            };
            let cursor = px(origin + grab_offset + hit.parent_extent * 0.75);
            let pos = match axis {
                SplitAxis::Horizontal => point(cursor, px(y)),
                SplitAxis::Vertical => point(px(x), cursor),
            };
            assert_eq!(drag.ratio_for_position(pos), 7500);
            let inset = scale.px(PANE_INSET);
            let font = scale.term_font_px();
            let fits = PaneRect {
                w: 10.5 * font + 2. * inset,
                h: 5.5 * font + 2. * inset,
                ..first
            };
            assert_eq!(scaled_pane_grid(fits, font, font, scale), (10, 5));
        }
    }
}

#[gpui::test]
fn sidebar_and_terminal_follow_window_resize(cx: &mut TestAppContext) {
    let (_, cx) = desktop(cx);
    cx.simulate_resize(size(px(420.), px(360.)));
    let wide = cx.debug_bounds("sidebar").unwrap();
    cx.simulate_resize(size(px(200.), px(360.)));
    let sidebar = cx.debug_bounds("sidebar").unwrap();
    let terminal = cx.debug_bounds("terminal").unwrap();
    assert!(sidebar.size.width < wide.size.width);
    assert_eq!(sidebar.size.width, px(110.));
    assert_eq!(terminal.origin.x + terminal.size.width, px(200.));
}

#[test]
fn drag_preview_survives_catalog_updates_until_the_split_changes() {
    let mut machine = MachineView::new(HostProfile::local_default());
    let mut host = machine.profile.id.clone();
    let mut active = None;
    let mut catalog = Catalog::empty("h1");
    catalog.rooms.push(split_room_rec());
    let mut drag = None;
    sync_machine_rooms(
        &mut machine,
        &catalog,
        &mut host,
        &mut active,
        (80, 24),
        &mut drag,
    );

    let room = &mut machine.rooms[0];
    room.select_group(1);
    assert!(set_ratio_at(&mut room.layout.groups[1], &[], 7000));
    drag = Some(PaneDrag {
        host_id: host.clone(),
        room_id: room.id.clone(),
        group_idx: 1,
        path: Vec::new(),
        axis: SplitAxis::Horizontal,
        parent_origin: 0.,
        parent_extent: 500.,
        canvas_origin: 230.,
        grab_offset: 0.,
        dirty: true,
    });
    catalog.rooms[0].tabs[1].title = "new title".into();
    catalog.rooms[0].tabs.push(tab_rec(4, true));
    sync_machine_rooms(
        &mut machine,
        &catalog,
        &mut host,
        &mut active,
        (80, 24),
        &mut drag,
    );
    assert!(drag.is_some());
    let room = &machine.rooms[0];
    assert_eq!(ratio_at(&room.layout.groups[1], &[]), Some(7000));
    assert_eq!(ratio_at(&room.server_layout.groups[1], &[]), Some(5000));
    assert_eq!(room.focused_tab().unwrap().title, "new title");
    assert_eq!(room.layout.groups.len(), 3);

    catalog.rooms[0].tabs.remove(2);
    sync_machine_rooms(
        &mut machine,
        &catalog,
        &mut host,
        &mut active,
        (80, 24),
        &mut drag,
    );
    assert!(drag.is_none());
    assert!(!machine.rooms[0].is_active_group_split());
}

#[test]
fn pane_shortcuts_preserve_unmapped_alt_and_terminal_control_keys() {
    for mac in [true, false] {
        let primary = Modifiers {
            platform: mac,
            control: !mac,
            ..Default::default()
        };
        let shift = Modifiers {
            shift: true,
            ..primary
        };
        let alt = Modifiers {
            alt: true,
            ..primary
        };
        assert_eq!(
            tab_action("d", if mac { primary } else { shift }, mac),
            Some(TabAction::SplitHorizontal)
        );
        assert_eq!(
            tab_action(if mac { "d" } else { "e" }, shift, mac),
            Some(TabAction::SplitVertical)
        );
        assert_eq!(tab_action("enter", shift, mac), Some(TabAction::ToggleZoom));
        assert_eq!(tab_action("u", shift, mac), Some(TabAction::Unsplit));
        for (key, direction) in [
            ("left", NavDir::Left),
            ("right", NavDir::Right),
            ("up", NavDir::Up),
            ("down", NavDir::Down),
        ] {
            assert_eq!(
                tab_action(key, alt, mac),
                Some(TabAction::FocusDir(direction))
            );
            assert_eq!(
                tab_action(
                    key,
                    Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                    mac
                ),
                None
            );
        }
        assert_eq!(tab_action("d", alt, mac), None);
        assert_eq!(
            tab_action(
                "up",
                Modifiers {
                    function: true,
                    ..alt
                },
                mac
            ),
            None
        );
        assert_eq!(
            tab_action("up", Modifiers { shift: true, ..alt }, mac),
            None
        );
        assert_eq!(
            tab_action(
                "d",
                Modifiers {
                    control: true,
                    ..Default::default()
                },
                mac
            ),
            None
        );
    }
}

#[gpui::test]
fn zero_row_wheel_and_clamped_sidebar_drag_do_not_invalidate(cx: &mut TestAppContext) {
    use crate::{PERF, TEST_PERF};
    use gpui::{MouseButton, MouseMoveEvent, ScrollDelta, ScrollWheelEvent, point};
    let (view, cx) = desktop(cx);
    cx.simulate_resize(size(px(1200.), px(800.)));
    TEST_PERF.set(true);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            connected_terminals(d);
            d.layout.sidebar_base = SIDEBAR_MAX;
            d.layout.sidebar_drag = Some(0.);
            cx.notify();
        })
    });
    cx.run_until_parked();
    PERF.with_borrow_mut(std::mem::take);

    let body = cx.debug_bounds(LEFT).unwrap();
    cx.simulate_event(ScrollWheelEvent {
        position: body.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(1.))),
        ..Default::default()
    });
    cx.simulate_event(MouseMoveEvent {
        position: body.center(),
        pressed_button: Some(MouseButton::Left),
        modifiers: Default::default(),
    });
    let sample = PERF.with_borrow_mut(std::mem::take);
    assert!(!sample.notifies.contains_key("scroll"));
    assert!(!sample.notifies.contains_key("sidebar_drag"));
    assert!(sample.panes.values().all(|pane| pane.frames == 0));
    TEST_PERF.set(false);
}

#[gpui::test]
fn sidebar_footer_stays_pinned_with_notice_and_resize(cx: &mut TestAppContext) {
    let compact = size(px(260.), px(600.));
    let (_, open) = desktop(cx);
    let startup_baseline = sidebar_footer_bottom_offsets(open);
    open.simulate_resize(compact);
    let baseline = sidebar_footer_bottom_offsets(open);

    let (view, cx) = desktop_with_prefs(
        cx,
        crate::UiPrefs {
            collapsed_sections: ["section:agents".into(), "section:rooms".into()].into(),
            ..Default::default()
        },
    );
    assert_sidebar_footer_pinned(cx, startup_baseline);
    cx.simulate_resize(compact);
    let sidebar = cx.debug_bounds("sidebar").unwrap();
    assert!(sidebar.size.width <= px(crate::SIDEBAR_COMPACT_MAX));
    assert_sidebar_footer_pinned(cx, baseline);

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.notice = Some("Sidebar notice".into());
            cx.notify();
        });
    });
    cx.run_until_parked();
    let notice_offset = sidebar.bottom() - cx.debug_bounds("sidebar-notice").unwrap().bottom();
    let assert_notice_above_footer = |cx: &mut VisualTestContext| {
        assert_sidebar_footer_pinned(cx, baseline);
        let sidebar = cx.debug_bounds("sidebar").unwrap();
        let notice = cx.debug_bounds("sidebar-notice").unwrap();
        assert!((sidebar.bottom() - notice.bottom() - notice_offset).abs() <= px(1.));
        assert_sidebar_split(cx);
        assert!(notice.top() >= cx.debug_bounds("sidebar-split").unwrap().bottom());
        for id in ["settings-btn", "add-machine-btn"] {
            assert!(notice.bottom() <= cx.debug_bounds(id).unwrap().top());
        }
    };
    assert_notice_above_footer(cx);
    cx.simulate_resize(size(compact.width, px(420.)));
    assert!(cx.debug_bounds("sidebar").unwrap().bottom() < sidebar.bottom());
    assert_notice_above_footer(cx);
}

#[gpui::test]
fn sidebar_headers_are_passive_and_legacy_prefs_are_inert(cx: &mut TestAppContext) {
    use crate::{AgentState, BridgeMessage, TabActivity, TestLaunchRequest, UiPrefs};
    use std::{
        fs,
        time::{Duration, SystemTime},
    };

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui.json");
    let prefs = UiPrefs {
        collapsed_sections: ["section:rooms".into(), "section:agents".into()].into(),
        ..Default::default()
    };
    prefs.save(&path).unwrap();
    let (view, cx) = desktop_with_prefs(cx, UiPrefs::load(&path).unwrap());
    let timer = cx.executor();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            window.activate_window();
            d.focus_ctl.window_active = true;
            d.focus.focus(window);
            connected_terminals(d);
            let mut tab = TabView::from_record(&tab_rec(41, true), (80, 24));
            tab.activity = Some(TabActivity {
                tab_id: tab.id.clone(),
                run_generation: 1,
                agent_status: Some(status(AgentState::Working, None)),
                foreground: None,
                activity_seq: 1,
                seen_seq: 1,
            });
            d.machines[0].background.push(("rm_bg_worker".into(), tab));
            d.scale.ui_prefs_path = Some(path.clone());
            d.agent_ui.invalidate();
            cx.notify();
        })
    });
    cx.simulate_resize(size(px(260.), px(600.)));
    assert!(cx.debug_bounds("sidebar").unwrap().size.width <= px(crate::SIDEBAR_COMPACT_MAX));
    assert_sidebar_split(cx);
    let label = cx.debug_bounds("rooms-section").unwrap();
    assert!(label.right() <= cx.debug_bounds("add-room").unwrap().left());

    let sentinel = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
    let on_disk = fs::File::options().write(true).open(&path).unwrap();
    on_disk.set_modified(sentinel).unwrap();
    let retired_list_key = if cfg!(target_os = "macos") {
        "cmd-shift-l"
    } else {
        "ctrl-shift-l"
    };
    for reload in [false, true] {
        if reload {
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut inbox = HostBridge::new(&[]).take_inbox();
                    for prefs in [UiPrefs::default(), UiPrefs::load(&path).unwrap()] {
                        assert!(d.apply_bridge_message(
                            BridgeMessage::UiPrefsReloaded(prefs),
                            &mut inbox,
                            cx,
                        ));
                    }
                    cx.notify();
                })
            });
        }
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("room-row:local:rm_00000000000000000000000001")
                .is_some()
        );
        assert!(
            cx.debug_bounds("agent-row:local:ses_00000000000000000000000041")
                .is_some()
        );
        let frame = cx.update(|_, app| view.read(app).spinner.read(app).frame);
        timer.advance_clock(crate::SPINNER_INTERVAL);
        cx.run_until_parked();
        cx.update(|window, app| {
            let d = view.read(app);
            assert!(!d.spinner_slots.borrow().is_empty());
            assert_ne!(d.spinner.read(app).frame, frame);
            assert!(d.focus.is_focused(window));
        });

        click_settings_control(cx, "rooms-section");
        click_settings_control(cx, "agents-section");
        cx.update(|window, app| {
            let d = view.read(app);
            assert!(d.focus.is_focused(window));
        });
        cx.simulate_keystrokes(retired_list_key);
        cx.simulate_keystrokes("right");
        cx.update(|window, app| {
            let d = view.read(app);
            assert!(d.focus.is_focused(window));
            assert!(d.terminal_has_keyboard());
            assert_eq!(d.scale.ui_prefs, prefs);
        });
        assert_eq!(UiPrefs::load(&path).unwrap(), prefs);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), sentinel);
    }
    click_settings_control(cx, "add-room");
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(
            d.test_launch_requests,
            [TestLaunchRequest::ShellRoom(
                "local".into(),
                d.layout.viewport_grid
            )]
        );
    });
}

fn sidebar_footer_bottom_offsets(cx: &mut VisualTestContext) -> [gpui::Pixels; 2] {
    let sidebar = cx.debug_bounds("sidebar").unwrap();
    ["settings-btn", "add-machine-btn"].map(|id| {
        let button = cx.debug_bounds(id).unwrap();
        assert!(
            button.top() >= sidebar.top() && button.bottom() <= sidebar.bottom(),
            "{id} is outside the sidebar vertically",
        );
        assert!(
            button.left() >= sidebar.left() && button.right() <= sidebar.right(),
            "{id} is outside the sidebar horizontally",
        );
        sidebar.bottom() - button.bottom()
    })
}

fn assert_sidebar_footer_pinned(cx: &mut VisualTestContext, baseline: [gpui::Pixels; 2]) {
    let actual = sidebar_footer_bottom_offsets(cx);
    assert!(
        actual
            .into_iter()
            .zip(baseline)
            .all(|(a, b)| (a - b).abs() <= px(1.)),
        "footer bottom offsets: expected {baseline:?}, got {actual:?}",
    );
}

fn assert_sidebar_split(cx: &mut VisualTestContext) {
    let split = cx.debug_bounds("sidebar-split").unwrap();
    let rooms = cx.debug_bounds("rooms-pane").unwrap();
    let agents = cx.debug_bounds("agents-pane").unwrap();
    let divider = cx.debug_bounds("sidebar-pane-divider").unwrap();
    let usable = rooms.size.height + agents.size.height;
    assert!(usable > px(0.));
    assert!(
        (rooms.size.height - usable * 0.6).abs() <= px(2.),
        "{rooms:?} / {agents:?}"
    );
    assert!(
        (agents.size.height - usable * 0.4).abs() <= px(2.),
        "{rooms:?} / {agents:?}"
    );
    assert_eq!(divider.size.height, px(1.));
    assert!((rooms.top() - split.top()).abs() <= px(1.));
    assert!((agents.bottom() - split.bottom()).abs() <= px(1.));
    assert!(rooms.bottom() < divider.top() && divider.bottom() < agents.top());
    for bounds in [rooms, divider, agents] {
        assert_eq!(bounds.left(), split.left());
        assert_eq!(bounds.right(), split.right());
    }
    for (pane, label, list) in [
        (rooms, "rooms-section", "rooms-scroll"),
        (agents, "agents-section", "agents-scroll"),
    ] {
        let label = cx.debug_bounds(label).unwrap();
        let list = cx.debug_bounds(list).unwrap();
        assert!((label.center().x - pane.center().x).abs() <= px(1.));
        assert!(pane.top() <= label.top() && label.bottom() <= list.top());
        assert!(list.size.height > px(0.) && (list.bottom() - pane.bottom()).abs() <= px(1.));
    }
    assert!(split.bottom() < cx.debug_bounds("settings-btn").unwrap().top());
}

fn sidebar_pane_heights(cx: &mut VisualTestContext) -> [gpui::Pixels; 2] {
    ["rooms-pane", "agents-pane"].map(|id| cx.debug_bounds(id).unwrap().size.height)
}

fn sidebar_divider_press(cx: &mut VisualTestContext) -> gpui::Point<gpui::Pixels> {
    use gpui::{MouseButton, MouseDownEvent, point};
    let handle = cx.debug_bounds("sidebar-pane-divider-handle").unwrap();
    // Pick up from the padding, not the one-pixel rule.
    let position = point(handle.center().x, handle.top() + px(1.));
    cx.simulate_event(MouseDownEvent {
        position,
        button: MouseButton::Left,
        click_count: 1,
        ..Default::default()
    });
    position
}

fn sidebar_divider_move(cx: &mut VisualTestContext, position: gpui::Point<gpui::Pixels>) {
    cx.simulate_event(gpui::MouseMoveEvent {
        position,
        pressed_button: Some(gpui::MouseButton::Left),
        modifiers: Default::default(),
    });
}

#[gpui::test]
fn hits_visible_panes_and_updates_hover(cx: &mut TestAppContext) {
    check_pane_hits(cx);
}

fn check_pane_hits(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            let (single, left, right) = setup(d);
            assert_eq!(d.pane_at_window_point(110., 60.), Some(left.clone()));
            assert_eq!(d.pane_at_window_point(490., 60.), Some(right.clone()));
            for (x, y) in [
                (99., 60.),
                (110., 49.),
                (500., 60.),
                (110., 250.),
                (300., 60.),
            ] {
                assert_eq!(d.pane_at_window_point(x, y), None);
            }
            d.layout.viewport_measured = false;
            assert_eq!(d.pane_at_window_point(110., 60.), None);
            d.layout.viewport_measured = true;
            d.on_platform_file_drop(PlatformDropEvent::Hover { x: 110., y: 60. }, window, cx);
            assert_eq!(d.file_drop.platform_drag_hover_tab, Some(left));
            d.on_platform_file_drop(PlatformDropEvent::Exited, window, cx);
            assert_eq!(d.file_drop.platform_drag_hover_tab, None);
            d.room_mut().unwrap().zoomed_tab_id = Some(right.clone());
            assert_eq!(d.pane_at_window_point(110., 60.), Some(right));
            d.room_mut().unwrap().zoomed_tab_id = None;
            assert!(d.room_mut().unwrap().select_tab_by_id(&single));
            assert_eq!(d.pane_at_window_point(490., 60.), Some(single));
            d.active_overlay = Some(overlay());
            assert_eq!(d.pane_at_window_point(110., 60.), None);
            d.active_overlay = None;
            d.peek = Some(peek(d));
            assert_eq!(d.pane_at_window_point(110., 60.), None);
        })
    });
}

#[derive(Default)]
struct MockLayoutHost {
    state: super::LayoutDragState,
    cancelled: bool,
}
impl super::LayoutHost for MockLayoutHost {
    fn layout_state(&self) -> &super::LayoutDragState {
        &self.state
    }
    fn layout_state_mut(&mut self) -> &mut super::LayoutDragState {
        &mut self.state
    }
    fn ui_scale(&self) -> UiScale {
        UiScale::default()
    }
    fn font_grid(&self) -> (&'static str, f32, f32) {
        ("Menlo", 8., 16.)
    }
    fn active_host_id(&self) -> &str {
        "local"
    }
    fn peek_tab_id(&self) -> Option<&str> {
        None
    }
    fn has_blocking_overlay(&self) -> bool {
        false
    }
    fn has_plugin_tui(&self) -> bool {
        false
    }
    fn is_active_connected(&self) -> bool {
        false
    }
    fn active_scope_available(&self) -> bool {
        false
    }
    fn show_tab_controls(&self) -> bool {
        false
    }
    fn connection_id(&self, _: &str) -> Option<u64> {
        None
    }
    fn catalog_seq(&self, _: &str) -> Option<u64> {
        None
    }
    fn room(&self) -> Option<&RoomView> {
        None
    }
    fn room_mut(&mut self) -> Option<&mut RoomView> {
        None
    }
    fn layout_room(&self, _: &str, _: &crate::RoomId) -> Option<&RoomView> {
        None
    }
    fn layout_room_mut(&mut self, _: &str, _: &crate::RoomId) -> Option<&mut RoomView> {
        None
    }
    fn cancel_terminal_mouse(&mut self) {
        self.cancelled = true;
    }
    fn terminal_mouse_up(
        &mut self,
        _: &gpui::MouseUpEvent,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) {
        unreachable!()
    }
    fn observe_layout_change(&mut self) {
        unreachable!()
    }
    fn start_scoped_tab_in_split(&mut self, _: ddg_agents_proto::host::TabSplitParams) {
        unreachable!()
    }
    fn split_tab(&self, _: &str, _: String, _: SplitAxis, _: u16, _: u16) {
        unreachable!()
    }
    fn set_room_layout(&self, _: &str, _: crate::RoomId, _: Option<u64>, _: crate::RoomLayout) {
        unreachable!()
    }
    fn insert_tab_group(&mut self, _: &super::TabDrag, _: usize) -> bool {
        unreachable!()
    }
}
fn sidebar_drag_fixture() -> MockLayoutHost {
    let host = MockLayoutHost::default();
    host.state.sidebar_split_bounds.set(Some(gpui::Bounds::new(
        gpui::point(px(0.), px(20.)),
        size(px(180.), px(205.)),
    )));
    host.state
        .sidebar_divider_bounds
        .set(Some(gpui::Bounds::new(
            gpui::point(px(0.), px(140.)),
            size(px(180.), px(5.)),
        )));
    host
}
#[test]
fn sidebar_drag_controller_cancels_terminal_mouse_and_applies_ratio() {
    let mut host = sidebar_drag_fixture();
    super::begin_sidebar_split_drag(&mut host, gpui::point(px(10.), px(143.)));
    assert!(host.cancelled);
    assert!(super::move_sidebar_split_divider(
        &mut host,
        gpui::point(px(10.), px(123.))
    ));
    assert_eq!(host.state.sidebar_split_ratio, 0.5);
}
#[test]
fn sidebar_drag_ignores_subpixel_jitter_and_clamps_to_pane_minimum() {
    let mut state = sidebar_drag_fixture().state;
    state.sidebar_split_drag = Some(super::SidebarSplitDrag {
        grab_offset: 3.,
        start_y: 143.,
        moved: false,
    });
    assert!(!state.move_sidebar_split(143.25, 48.));
    assert!(state.move_sidebar_split(21., 48.));
    assert_eq!(state.sidebar_split_ratio, 48. / 200.);
    assert!(!state.move_sidebar_split(-20., 48.));
}
