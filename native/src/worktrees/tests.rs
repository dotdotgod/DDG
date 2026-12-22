use super::{
    RoomWorktreeControl, WorktreeCommand, WorktreeReply, WorktreeTicket, layout_matches_tabs,
    model::{
        WorktreeAction, is_absolute_host_path, next_force, visible_worktree_rows, worktree_label,
    },
};
use crate::host_bridge::TestWorktrees;
use crate::tests::{
    headless::{click_settings_control as click, connected_terminals, desktop},
    room_rec, split_room_rec, tab_rec,
};
use crate::{ActiveOverlay, Catalog, ConnectionState, Desktop, MachineView, NavDir, RoomKey};
use ddg_agents_proto::rpc::ErrorKind;
use ddg_agents_proto::{
    host::{
        PaneNode, RepoWorktreesErrorCode, RepoWorktreesResult, RepoWorktreesStatus, RoomLayout,
        RoomRecord, RoomRepoRecord, SplitAxis, TabCreateParams, WorktreeBranchMode,
        WorktreeCreateParams, WorktreeCreateResult, WorktreeInfo, WorktreeListParams,
        WorktreeListResult, WorktreeRemoveParams, WorktreeRemoveResult, WorktreeScope,
    },
    rpc::RpcError,
};
use gpui::{
    Bounds, Modifiers, MouseButton, Pixels, Point, TestAppContext, VisualTestContext, point, px,
    size,
};

const A: &str = "/api/linked";
const B: &str = "/web/linked";
const MAIN: &str = "/api/main";
const C: &str = "/api/work é";

fn repo(index: usize) -> RoomRepoRecord {
    let label = ["api", "web"][index];
    RoomRepoRecord {
        id: format!("repo_{index:016x}"),
        label: label.into(),
        common_dir: format!("/{label}/.git"),
    }
}

fn scope(index: usize, path: &str) -> WorktreeScope {
    WorktreeScope {
        repo_id: repo(index).id,
        worktree_path: path.into(),
    }
}

fn linked_info(path: &str, branch: &str) -> WorktreeInfo {
    WorktreeInfo {
        path: path.into(),
        head_sha: None,
        branch: Some(format!("refs/heads/{branch}")),
        is_main: false,
        detached: false,
        bare: false,
        locked: None,
        prunable: None,
    }
}

fn main_info(path: &str) -> WorktreeInfo {
    WorktreeInfo {
        is_main: true,
        ..linked_info(path, "trunk")
    }
}

fn ok(index: usize, items: Vec<WorktreeInfo>) -> RepoWorktreesResult {
    RepoWorktreesResult {
        repo_id: repo(index).id,
        status: RepoWorktreesStatus::Ok { items },
    }
}

fn catalog(d: &mut Desktop, record: &RoomRecord, cx: &mut gpui::Context<Desktop>) {
    let mut catalog = Catalog::empty("local");
    catalog.rooms.push(record.clone());
    let seq = d.machines[0].catalog_seq.unwrap_or(0) + 1;
    d.apply_catalog("local", 1, seq, catalog, cx);
}

fn request(d: &Desktop) -> (WorktreeTicket, WorktreeCommand) {
    d.bridge
        .test_worktrees
        .as_ref()
        .unwrap()
        .requests
        .borrow_mut()
        .remove(0)
}

fn reply(repo: Option<RepoWorktreesResult>) -> Result<WorktreeReply, RpcError> {
    Ok(WorktreeReply::List(WorktreeListResult { repo }))
}

fn respond(
    d: &mut Desktop,
    repo: RepoWorktreesResult,
    cx: &mut gpui::Context<Desktop>,
) -> WorktreeTicket {
    let (ticket, command) = request(d);
    assert!(matches!(
        command,
        WorktreeCommand::List(WorktreeListParams { room_id }) if room_id == ticket.key.room_id
    ));
    assert!(d.apply_worktree_reply(ticket.clone(), reply(Some(repo)), cx));
    ticket
}

fn chevron_selector(host: &str, room_id: &str) -> &'static str {
    format!("room-worktrees-chevron:{host}:{room_id}").leak()
}

fn add_selector(host: &str, room_id: &str) -> &'static str {
    format!("room-worktrees-add:{host}:{room_id}").leak()
}

fn room_selector(part: &str, host: &str, room_id: &str) -> &'static str {
    format!("room-{part}:{host}:{room_id}").leak()
}

fn hover_room(cx: &mut VisualTestContext, host: &str, room_id: &str) {
    let bounds = cx
        .debug_bounds(room_selector("row", host, room_id))
        .unwrap();
    cx.simulate_mouse_move(bounds.center(), None, Modifiers::none());
    cx.run_until_parked();
}

fn assert_no_requests(d: &Desktop) {
    assert!(
        d.bridge
            .test_worktrees
            .as_ref()
            .unwrap()
            .requests
            .borrow()
            .is_empty()
    );
}

fn assert_silent_empty_repo(d: &Desktop, key: &RoomKey) {
    // GPUI 0.2.2 retains debug bounds for removed elements. Check the values used to render now.
    let room = d.worktree_room(key).unwrap();
    let repo = room.repo.as_ref().unwrap();
    let inventory = d.worktree_inventory(key);
    let result = inventory.unwrap().as_ref().unwrap().as_ref().unwrap();
    assert_eq!(result.repo_id, repo.id);
    let status = &result.status;
    assert!(matches!(status, RepoWorktreesStatus::Ok { items } if items.is_empty()));
    assert_eq!(Desktop::repo_worktree_summary(inventory, true), None);
    assert!(
        visible_worktree_rows(room, repo, Some(status))
            .next()
            .is_none()
    );
    assert!(!d.worktrees.expanded_rooms.contains(key));
    assert!(d.active_overlay.is_none());
    assert_eq!(
        d.room_worktree_control(key, room),
        RoomWorktreeControl::CreateOnHover
    );
}

fn mock(d: &mut Desktop) {
    connected_terminals(d);
    d.bridge.test_worktrees = Some(TestWorktrees {
        generation: 1,
        ..Default::default()
    });
}

fn active(d: &Desktop) -> Option<&WorktreeScope> {
    d.room().unwrap().active_scope.as_ref()
}

#[gpui::test]
fn room_tree_projects_groups_and_restores_the_exact_leaf(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            cx.notify();
        })
    });
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    let chevron = chevron_selector("local", &record.id);
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_eq!(active(d), None);
            respond(d, ok(0, vec![linked_info(A, "main")]), cx);
            cx.notify();
        })
    });
    let control = cx.debug_bounds(chevron).unwrap();
    assert!(
        cx.debug_bounds(room_selector("icon", "local", &record.id))
            .unwrap()
            .right()
            < control.left()
    );
    click(cx, chevron);
    assert!(cx.debug_bounds("repo-heading").is_none());
    click(cx, "worktree-/api/linked");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_eq!(active(d), Some(&scope(0, A)));
            assert_eq!(d.room().unwrap().projected_groups().len(), 1);
            d.focus_direction(NavDir::Right);
            assert_eq!(
                d.room().unwrap().focused_tab_id(),
                Some(record.tabs[2].id.as_str())
            );
            cx.notify();
        })
    });
    click(cx, chevron);
    cx.update(|_, app| {
        assert_eq!(active(view.read(app)), Some(&scope(0, A)));
        assert_eq!(
            view.read(app).room().unwrap().focused_tab_id(),
            Some(record.tabs[2].id.as_str())
        );
    });
    let mut b = tab_rec(4, true);
    b.worktree_scope = Some(scope(0, C));
    record.tabs.push(b.clone());
    record.layout.as_mut().unwrap().append_tab(b.id.clone());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    click(cx, chevron);
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(active(d), Some(&scope(0, A)));
        assert_no_requests(d);
    });
    click(cx, "refresh-worktrees");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let c = WorktreeInfo {
                branch: None,
                detached: true,
                locked: Some(String::new()),
                prunable: Some("missing".into()),
                ..linked_info(C, "feature")
            };
            respond(
                d,
                ok(0, vec![main_info(MAIN), linked_info(A, "main"), c]),
                cx,
            );
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("repo-heading").is_none());
    assert!(cx.debug_bounds("worktree-/api/main").is_none());
    assert!(cx.debug_bounds("remove-worktree-/api/main").is_none());
    assert!(cx.debug_bounds("worktree-status:main").is_none());
    assert!(cx.debug_bounds("remove-worktree-/api/linked").is_some());
    for badge in [
        "worktree-status:detached",
        "worktree-status:locked",
        "worktree-status:prunable",
    ] {
        assert!(cx.debug_bounds(badge).is_some());
    }
    click(cx, "worktree-/api/work é");
    cx.update(|_, app| {
        assert_eq!(
            view.read(app).room().unwrap().focused_tab_id(),
            Some(b.id.as_str())
        )
    });
    cx.simulate_keystrokes("f6 up up");
    cx.update(|_, app| {
        assert_eq!(active(view.read(app)), None);
        assert_eq!(
            view.read(app).room().unwrap().focused_tab_id(),
            Some(record.tabs[0].id.as_str())
        );
    });
    cx.simulate_keystrokes("down escape ctrl-tab");
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(active(d), Some(&scope(0, A)));
        assert_eq!(
            d.room().unwrap().focused_tab_id(),
            Some(record.tabs[2].id.as_str())
        );
        assert_eq!(d.room().unwrap().tabs[2].channel, Some(12));
        assert_eq!(d.room().unwrap().tabs[0].channel, Some(10));
        assert_eq!(d.room().unwrap().layout, *record.layout.as_ref().unwrap());
    });
}

#[gpui::test]
fn atomic_repo_replacement_keeps_sidebar_open_and_falls_back_to_general(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    let chevron = chevron_selector("local", &record.id);
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(d, ok(0, vec![linked_info(A, "main")]), cx);
            cx.notify();
        })
    });
    click(cx, chevron);
    click(cx, "worktree-/api/linked");
    click(cx, "refresh-worktrees");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_eq!(active(d), Some(&scope(0, A)));
            let (stale, _) = request(d);
            let key = stale.key.clone();
            record.repo = Some(repo(1));
            for tab in &mut record.tabs {
                tab.worktree_scope = None;
            }
            catalog(d, &record, cx);
            assert_eq!(active(d), None);
            assert!(d.worktrees.expanded_rooms.contains(&key));
            assert_eq!(d.room().unwrap().repo, Some(repo(1)));
            assert_eq!(d.room().unwrap().tabs[1].channel, Some(11));
            assert!(!d.apply_worktree_reply(
                stale,
                reply(Some(ok(0, vec![linked_info("/api/late", "stale")]))),
                cx,
            ));
            assert!(d.worktree_inventory(&key).is_none());
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let ticket = respond(d, ok(1, vec![linked_info(B, "web")]), cx);
            let inventory = &d.worktrees.inventory[&ticket.key];
            assert_eq!(inventory.repo_id, repo(1).id);
            assert_eq!(
                inventory.result,
                Some(Ok(Some(ok(1, vec![linked_info(B, "web")]))))
            );
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("worktree-/web/linked").is_some());
    assert!(cx.debug_bounds("worktree-/api/late").is_none());
    assert!(cx.debug_bounds("repo-heading").is_none());
    cx.simulate_keystrokes("f6 down escape");
    cx.update(|_, app| assert_eq!(active(view.read(app)), Some(&scope(1, B))));
}

#[gpui::test]
fn worktrees_header_aligns_actions_above_rows_at_normal_and_narrow_widths(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let button_px = cx.update(|_, app| px(view.read(app).scale.current.px(17.)));
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    let chevron = chevron_selector("local", &record.id);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(
                d,
                ok(0, vec![linked_info(A, "feature"), linked_info(C, "fix")]),
                cx,
            );
            cx.notify();
        })
    });

    click(cx, chevron);

    // Use the 55% viewport cap to hit exact rendered widths at the default UI scale.
    for (viewport_width, sidebar_width) in [(346., 190.), (247., 136.)] {
        cx.simulate_resize(size(px(viewport_width), px(600.)));
        cx.run_until_parked();
        let sidebar = cx.debug_bounds("sidebar").unwrap();
        let label = cx.debug_bounds("worktrees-header").unwrap();
        let add = cx.debug_bounds("new-worktree").unwrap();
        let refresh = cx.debug_bounds("refresh-worktrees").unwrap();
        assert_eq!(sidebar.size.width, px(sidebar_width));
        assert_eq!(add.size, size(button_px, button_px));
        assert_eq!(refresh.size, add.size);
        assert_eq!(add.origin.y, refresh.origin.y);
        assert!((label.center().y - add.center().y).abs() <= px(1.));
        assert!(label.size.width > px(0.) && sidebar.left() <= label.left());
        assert!(label.right() <= add.left() && add.right() <= refresh.left());
        assert!(refresh.right() <= sidebar.right());
        let control = cx.debug_bounds(chevron).unwrap();
        let edit = cx
            .debug_bounds(room_selector("edit", "local", &record.id))
            .unwrap();
        assert!(edit.right() <= control.left() && control.right() <= sidebar.right());
        for id in ["worktree-/api/linked", "worktree-/api/work é"] {
            assert!(cx.debug_bounds(id).unwrap().origin.y >= add.bottom().max(label.bottom()));
        }
        assert!(cx.debug_bounds("repo-heading").is_none());
    }
}

#[gpui::test]
fn offline_worktrees_keep_header_and_saved_tabs_without_actions(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            d.bridge.test_worktrees = None;
            assert!(d.machines[0].has_live_catalog());
            assert_eq!(d.worktree_status("local"), Some("offline"));
            cx.notify();
        })
    });
    // Start offline: GPUI's debug bounds can retain selectors after removal.
    click(cx, chevron_selector("local", &record.id));
    for id in [
        "worktrees-header",
        "worktree-status:offline",
        "worktree-status:saved tabs",
    ] {
        assert!(cx.debug_bounds(id).is_some(), "missing {id}");
    }
    for id in [
        "new-worktree",
        "refresh-worktrees",
        "remove-worktree-/api/linked",
        "repo-heading",
        add_selector("local", &record.id),
    ] {
        assert!(cx.debug_bounds(id).is_none(), "unexpected {id}");
    }
    click(cx, "worktree-/api/linked");
    cx.update(|_, app| assert_eq!(active(view.read(app)), Some(&scope(0, A))));
}

#[gpui::test]
fn empty_scopes_create_exact_parameters_and_share_the_room_cap(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    for tab in &mut record.tabs {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| view.update(app, |d, cx| {
        respond(d, ok(0, vec![linked_info(A, "main"), linked_info(C, "feature")]), cx);
        d.agents = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "default_agent_id": "pi", "agents": [{"id": "pi", "label": "Pi", "argv": ["pi"], "default_cwd": "/default"}]
        })).unwrap();
        cx.notify();
    }));
    assert!(cx.debug_bounds("empty-worktree-scope").is_some());
    click(cx, "scope-empty-terminal");
    cx.update(|_, app| {
        let (_, command) = request(view.read(app));
        assert!(matches!(command, WorktreeCommand::Tab(TabCreateParams { room_id: Some(id), worktree_scope: None, space_cwd: None, .. }) if id == record.id));
    });
    click(cx, chevron_selector("local", &record.id));
    click(cx, "worktree-/api/work é");
    assert!(cx.debug_bounds("empty-worktree-scope").is_some());
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-t"
    } else {
        "ctrl-t"
    });
    click(cx, "scope-empty-agent");
    cx.update(|_, app| {
        for profile in [None, Some("pi")] {
            let (_, command) = request(view.read(app));
            assert!(matches!(command, WorktreeCommand::Tab(TabCreateParams { worktree_scope: Some(s), space_cwd: Some(cwd), agent_profile, .. })
                if s == scope(0, C) && cwd == C && agent_profile.as_deref() == profile));
        }
    });
    for n in 4..=16 {
        let mut tab = tab_rec(n, true);
        tab.worktree_scope = Some(scope(0, A));
        record.layout.as_mut().unwrap().append_tab(tab.id.clone());
        record.tabs.push(tab);
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| assert_eq!(view.read(app).room().unwrap().tabs.len(), 16));
    assert!(cx.debug_bounds("scope-full").is_some());
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-t"
    } else {
        "ctrl-t"
    });
    cx.update(|_, app| {
        assert!(
            view.read(app)
                .bridge
                .test_worktrees
                .as_ref()
                .unwrap()
                .requests
                .borrow()
                .is_empty()
        )
    });
    click(cx, "worktree-/api/linked");
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.room_mut().unwrap().select_tab_by_id(&record.tabs[2].id);
            d.close_focused_tab(window, cx);
            assert_eq!(active(d), Some(&scope(0, A)));
        })
    });
}

#[gpui::test]
fn inventory_rejects_late_replies_and_distinguishes_errors_from_empty(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            let (stale, _) = request(d);
            let mut remote = d.machines[0].profile.clone();
            remote.id = "remote".into();
            d.machines.push(MachineView::new(remote));
            d.active_host_id = "remote".into();
            d.sync_worktree_context();
            d.select_sidebar_scope(&stale.key, None, window, cx);
            assert!(!d.apply_worktree_reply(
                stale.clone(),
                Err(RpcError::new(ErrorKind::Unavailable, "late failure", None)),
                cx,
            ));
            assert!(!d.apply_worktree_reply(stale, reply(None), cx,));
            d.sync_worktree_inventory();
            let (stale, _) = request(d);
            d.bridge.test_worktrees.as_mut().unwrap().generation += 1;
            assert!(!d.apply_worktree_reply(
                stale,
                Err(RpcError::new(
                    ErrorKind::Unavailable,
                    "stale reconnect",
                    None
                )),
                cx,
            ));
            d.sync_worktree_inventory();
            respond(
                d,
                RepoWorktreesResult {
                    repo_id: repo(0).id,
                    status: RepoWorktreesStatus::Error {
                        code: RepoWorktreesErrorCode::GitNotInstalled,
                        message: "Git not found".into(),
                    },
                },
                cx,
            );
            cx.notify();
        })
    });
    click(cx, chevron_selector("local", &record.id));
    assert!(
        cx.debug_bounds("worktree-status:git_not_installed: Git not found")
            .is_some()
    );
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
    let message = "Host did not return inventory for this repository.";
    for unexpected in [None, Some(ok(1, vec![linked_info(B, "web")]))] {
        click(cx, "refresh-worktrees");
        cx.update(|_, app| {
            view.update(app, |d, cx| {
                let (ticket, _) = request(d);
                let key = ticket.key.clone();
                assert!(d.apply_worktree_reply(ticket, reply(unexpected), cx));
                assert_eq!(d.worktree_inventory(&key), Some(&Err(message.into())));
                cx.notify();
            })
        });
        assert!(
            cx.debug_bounds("worktree-status:Host did not return inventory for this repository.")
                .is_some()
        );
        assert!(cx.debug_bounds("worktree-/web/linked").is_none());
    }
    click(cx, "refresh-worktrees");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let ticket = respond(d, ok(0, vec![]), cx);
            assert_silent_empty_repo(d, &ticket.key);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
    cx.simulate_keystrokes("f6 down escape");
    cx.update(|_, app| assert_eq!(active(view.read(app)), None));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.machines[0].conn_state = ConnectionState::Disconnected("test".into());
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("worktree-status:offline").is_none());
    assert!(cx.debug_bounds("offline-machine-placeholder").is_some());
}

#[gpui::test]
fn saved_linked_rows_stay_clickable_and_keep_sidebar_order_on_inventory_failure(
    cx: &mut TestAppContext,
) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    // Catalog order differs from the sidebar's sorted saved paths.
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, C));
    }
    let mut a = tab_rec(4, true);
    a.worktree_scope = Some(scope(0, A));
    record.layout.as_mut().unwrap().append_tab(a.id.clone());
    record.tabs.push(a);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    let chevron = chevron_selector("local", &record.id);
    click(cx, chevron);
    assert!(
        cx.debug_bounds("worktree-status:Loading worktrees…")
            .is_some()
    );
    assert!(cx.debug_bounds("worktree-status:saved tabs").is_some());
    assert!(cx.debug_bounds("worktree-/api/linked").is_some());
    assert!(cx.debug_bounds("worktree-/api/work é").is_some());
    assert!(cx.debug_bounds("remove-worktree-/api/linked").is_none());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(
                d,
                RepoWorktreesResult {
                    repo_id: repo(0).id,
                    status: RepoWorktreesStatus::Error {
                        code: RepoWorktreesErrorCode::GitCommandFailed,
                        message: "try again".into(),
                    },
                },
                cx,
            );
            cx.notify();
        })
    });
    assert!(
        cx.debug_bounds("worktree-status:git_command_failed: try again")
            .is_some()
    );
    assert!(cx.debug_bounds(chevron).is_some());
    assert!(cx.debug_bounds("worktree-status:saved tabs").is_some());
    assert!(cx.debug_bounds("remove-worktree-/api/work é").is_none());
    let first = cx.debug_bounds("worktree-/api/linked").unwrap();
    let second = cx.debug_bounds("worktree-/api/work é").unwrap();
    assert!(first.origin.y < second.origin.y);
    click(cx, "worktree-/api/work é");
    cx.update(|_, app| assert_eq!(active(view.read(app)), Some(&scope(0, C))));
    cx.simulate_keystrokes("f6 up");
    cx.update(|_, app| assert_eq!(active(view.read(app)), Some(&scope(0, A))));
    cx.simulate_keystrokes("up");
    cx.update(|_, app| assert_eq!(active(view.read(app)), None));
    cx.simulate_keystrokes("escape");

    click(cx, "refresh-worktrees");
    assert!(
        cx.debug_bounds("worktree-status:Loading worktrees…")
            .is_some()
    );
    cx.simulate_keystrokes("f6 down");
    cx.update(|_, app| assert_eq!(active(view.read(app)), Some(&scope(0, A))));
}

#[gpui::test]
fn actual_forms_use_typed_actions_and_force_requires_explicit_confirmation(
    cx: &mut TestAppContext,
) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    let mut a = tab_rec(4, true);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(d, ok(0, vec![]), cx);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("worktree-/api/linked").is_none());
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
    let chevron = chevron_selector("local", &record.id);
    assert!(cx.debug_bounds(chevron).is_none());
    hover_room(cx, "local", &record.id);
    click(cx, add_selector("local", &record.id));
    cx.simulate_keystrokes("alt-right alt-right");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let Some(ActiveOverlay::Worktree(modal)) = &d.active_overlay else {
                panic!()
            };
            assert!(!d.worktrees.expanded_rooms.contains(&modal.key));
            assert_eq!(modal.mode, 2);
            for (input, value) in modal.inputs.iter().zip([A, "HEAD~2"]) {
                input.update(cx, |input, _| input.set_worktree_value(value));
            }
            cx.notify();
        })
    });
    click(cx, "submit-worktree");
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Create(WorktreeCreateParams { repo_id, path, branch_mode: WorktreeBranchMode::Detached { target }, .. }) if repo_id == repo(0).id && path == A && target == "HEAD~2"));
        let created = WorktreeInfo { branch: None, detached: true, ..linked_info(A, "main") };
        let key = ticket.key.clone();
        assert!(d.apply_worktree_reply(ticket, Ok(WorktreeReply::Created(WorktreeCreateResult {
            worktree: created.clone(), repo_worktrees: ok(0, vec![created.clone()]),
        })), cx));
        d.sync_worktree_inventory();
        assert!(d.worktrees.expanded_rooms.contains(&key));
        respond(d, ok(0, vec![created]), cx);
        a.worktree_scope = Some(scope(0, A));
        record.tabs.push(a.clone());
        record.layout.as_mut().unwrap().append_tab(a.id.clone());
        catalog(d, &record, cx);
        cx.notify();
    }));
    click(cx, "worktree-/api/linked");
    click(cx, "remove-worktree-/api/linked");
    assert!(cx.debug_bounds("worktree-form").is_some());
    click(cx, "submit-worktree");
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Remove(WorktreeRemoveParams { force_level: 0, worktree_path, .. }) if worktree_path == A));
        assert!(d.apply_worktree_reply(ticket, Err(RpcError::with_code(ErrorKind::InvalidParams, "git_command_failed",
            "fatal: cannot remove a locked working tree\nuse 'remove -f -f' to override or unlock first", None)), cx));
        assert_eq!(active(d), Some(&scope(0, A)));
        cx.notify();
    }));
    assert!(cx.debug_bounds("worktree-error").is_some());
    cx.simulate_keystrokes("enter");
    cx.update(|_, app| {
        view.update(app, |d, _| {
            // The inventory may refresh after the refusal; plain Enter must not force a write.
            assert!(
                d.bridge
                    .test_worktrees
                    .as_ref()
                    .unwrap()
                    .requests
                    .borrow()
                    .iter()
                    .all(|(_, cmd)| matches!(cmd, WorktreeCommand::List(_)))
            );
            d.bridge
                .test_worktrees
                .as_ref()
                .unwrap()
                .requests
                .borrow_mut()
                .clear();
        })
    });
    click(cx, "submit-worktree");
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Remove(WorktreeRemoveParams { force_level: 2, worktree_path, .. }) if worktree_path == A));
        assert!(d.apply_worktree_reply(ticket, Ok(WorktreeReply::Removed(WorktreeRemoveResult {
            removed_path: A.into(), git_removed: true, catalog_saved: false, catalog_save_error: Some("disk full".into()),
            reclassified_tabs: vec![], repo_worktrees: ok(0, vec![]),
        })), cx));
        assert!(d.notice.as_deref().unwrap().contains("do not retry removal"));
        assert!(d.active_overlay.is_none());
        record.tabs.last_mut().unwrap().worktree_scope = None;
        catalog(d, &record, cx);
        assert_eq!(active(d), None);
        assert_eq!(d.room().unwrap().focused_tab_id(), Some(a.id.as_str()));
        d.sync_worktree_inventory();
        let ticket = respond(d, ok(0, vec![]), cx);
        assert_silent_empty_repo(d, &ticket.key);
        cx.notify();
    }));
    cx.simulate_keystrokes("f6 down escape");
    cx.update(|_, app| assert_eq!(active(view.read(app)), None));
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
    assert!(cx.debug_bounds("detach-repo").is_none());
}

#[gpui::test]
fn room_row_worktree_controls_align_icons_and_separate_selection(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let rooms = [
        room_rec(1, vec![tab_rec(1, true)]),
        RoomRecord {
            repo: Some(repo(0)),
            ..room_rec(2, vec![tab_rec(2, true)])
        },
        RoomRecord {
            repo: Some(repo(1)),
            ..room_rec(3, vec![tab_rec(3, true)])
        },
    ];
    let [plain, empty, linked] = rooms.each_ref().map(|r| r.id.as_str());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            let mut catalog = Catalog::empty("local");
            catalog.rooms = rooms.to_vec();
            d.apply_catalog("local", 1, 1, catalog, cx);
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_eq!(
                respond(d, ok(0, vec![main_info(MAIN)]), cx).key.room_id,
                empty
            );
            assert_eq!(
                respond(d, ok(1, vec![linked_info(B, "web")]), cx)
                    .key
                    .room_id,
                linked
            );
            assert_no_requests(d);
            cx.notify();
        })
    });

    let icon_bounds = [plain, empty, linked]
        .map(|id| cx.debug_bounds(room_selector("icon", "local", id)).unwrap());
    assert_eq!(icon_bounds.map(|b| b.left()), [icon_bounds[0].left(); 3]);
    let empty_edit = room_selector("edit", "local", empty);
    let edit_before_hover = cx.debug_bounds(empty_edit).unwrap();
    let empty_add = add_selector("local", empty);
    assert!(cx.debug_bounds(empty_add).is_none());

    // Pick another room first so the no-repo body click must actually change selection.
    click(cx, room_selector("row", "local", linked));
    hover_room(cx, "local", plain);
    assert!(cx.debug_bounds(chevron_selector("local", plain)).is_none());
    assert!(cx.debug_bounds(add_selector("local", plain)).is_none());
    click(cx, room_selector("row", "local", plain));
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(d.active_room_id.as_deref(), Some(plain));
        assert_eq!(active(d), None);
        assert!(d.active_overlay.is_none());
        assert_no_requests(d);
    });

    hover_room(cx, "local", empty);
    assert!(cx.debug_bounds(chevron_selector("local", empty)).is_none());
    assert_eq!(cx.debug_bounds(empty_edit), Some(edit_before_hover));
    assert!(cx.debug_bounds(empty_add).unwrap().left() >= edit_before_hover.right());
    click(cx, room_selector("row", "local", empty));
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(d.active_room_id.as_deref(), Some(empty));
        assert_eq!(active(d), None);
        assert!(d.active_overlay.is_none());
        assert!(d.worktrees.expanded_rooms.is_empty());
    });
    click(cx, empty_add);
    assert!(cx.debug_bounds("worktree-form").is_some());
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(
            matches!(&d.active_overlay, Some(ActiveOverlay::Worktree(modal))
            if modal.key.room_id == empty && matches!(modal.action, WorktreeAction::Create(_)))
        );
        assert!(d.worktrees.expanded_rooms.is_empty());
    });
    cx.simulate_keystrokes("escape");
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.active_overlay.is_none());
        assert!(d.worktrees.expanded_rooms.is_empty());
        assert_no_requests(d);
    });

    let chevron = chevron_selector("local", linked);
    let control = cx.debug_bounds(chevron).unwrap();
    assert!(
        control.left()
            >= cx
                .debug_bounds(room_selector("edit", "local", linked))
                .unwrap()
                .right()
    );
    assert!(control.left() > icon_bounds[2].right());
    for expanded in [true, false] {
        click(cx, chevron);
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(
                d.worktrees
                    .expanded_rooms
                    .iter()
                    .any(|key| key.room_id == linked),
                expanded
            );
            assert_eq!(d.active_room_id.as_deref(), Some(empty));
            assert_eq!(active(d), None);
            assert!(d.active_overlay.is_none());
            assert_no_requests(d);
        });
    }
}

#[gpui::test]
fn loading_and_offline_empty_repo_hide_both_chevron_and_add(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    let key = cx.update(|_, app| {
        let d = view.read(app);
        let (ticket, cmd) = request(d);
        assert!(matches!(cmd, WorktreeCommand::List(_)));
        assert!(d.worktree_inventory(&ticket.key).is_none());
        ticket.key
    });
    for offline in [false, true] {
        if offline {
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.bridge.test_worktrees = None;
                    assert_eq!(d.worktree_status("local"), Some("offline"));
                    cx.notify();
                })
            });
        }
        hover_room(cx, "local", &record.id);
        assert!(
            cx.debug_bounds(chevron_selector("local", &record.id))
                .is_none()
        );
        assert!(cx.debug_bounds(add_selector("local", &record.id)).is_none());
        cx.simulate_keystrokes("f6 right");
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.worktrees.keyboard);
            assert!(!d.worktrees.expanded_rooms.contains(&key));
            assert!(d.active_overlay.is_none());
        });
        cx.simulate_keystrokes("escape");
    }
}

#[gpui::test]
fn keyboard_right_on_empty_repo_opens_create_modal(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    let key = cx.update(|_, app| {
        view.update(app, |d, cx| {
            let ticket = respond(d, ok(0, vec![]), cx);
            assert_silent_empty_repo(d, &ticket.key);
            cx.notify();
            ticket.key
        })
    });
    cx.simulate_keystrokes("f6 right");
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(
            matches!(&d.active_overlay, Some(ActiveOverlay::Worktree(modal))
            if modal.key == key && matches!(modal.action, WorktreeAction::Create(_)))
        );
        assert!(!d.worktrees.expanded_rooms.contains(&key));
        assert_no_requests(d);
    });
}

#[gpui::test]
fn collapsed_machine_defers_worktree_inventory_probe(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = room_rec(2, vec![tab_rec(2, true)]);
    record.repo = Some(repo(0));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            let mut profile = d.machines[0].profile.clone();
            profile.id = "remote".into();
            let mut machine = MachineView::new(profile);
            machine.conn_state = ConnectionState::Connected {
                host_id: "remote".into(),
                conn_id: 1,
                features: vec![],
            };
            d.machines.push(machine);
            let mut catalog = Catalog::empty("remote");
            catalog.rooms.push(record.clone());
            d.apply_catalog("remote", 1, 1, catalog, cx);
            assert!(d.machines[1].has_live_catalog());
            // The first nonempty catalog opens the section; collapse it before rendering.
            d.machines[1].collapsed = true;
            cx.notify();
        })
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_no_requests(d);
            d.machines[1].collapsed = false;
            cx.notify();
        })
    });
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert_eq!(ticket.key.host_id, "remote");
        assert!(matches!(command, WorktreeCommand::List(WorktreeListParams { room_id }) if room_id == record.id));
        cx.notify();
    }));
    cx.update(|_, app| assert_no_requests(view.read(app)));
}

#[gpui::test]
fn scoped_layout_edits_keep_inactive_trees_and_closing_a_scope_keeps_the_room(
    cx: &mut TestAppContext,
) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    record.tabs[0].worktree_scope = Some(scope(0, A));
    let mut extra = tab_rec(4, true);
    extra.worktree_scope = Some(scope(0, A));
    let mut b = tab_rec(5, true);
    b.worktree_scope = Some(scope(0, C));
    record.tabs.extend([extra.clone(), b.clone()]);
    let layout = record.layout.as_mut().unwrap();
    layout.append_tab(extra.id.clone());
    layout.append_tab(b.id.clone());
    cx.update(|window, app| view.update(app, |d, cx| {
        mock(d);
        catalog(d, &record, cx);
        let key = RoomKey { host_id: "local".into(), room_id: record.id.clone() };
        d.select_sidebar_scope(&key, Some(scope(0, A)), window, cx);
        let drag = tab_drag(d, &record.tabs[0].id);
        assert!(d.insert_tab_group(&drag, 2));
        let inactive_split = record.layout.as_ref().unwrap().groups[1].clone();
        let bridge = d.bridge.test_worktrees.as_ref().unwrap();
        let saved = bridge.layouts.borrow()[0].clone();
        assert_eq!(saved.2, d.machines[0].catalog_seq);
        assert_eq!(saved.3.groups[1], inactive_split);
        assert_eq!(saved.3.groups[3], PaneNode::leaf(b.id.clone()));
        assert_eq!(saved.3.groups[2], PaneNode::leaf(record.tabs[0].id.clone()));
        assert!(layout_matches_tabs(&saved.3, &record.tabs));

        d.select_sidebar_scope(&key, None, window, cx);
        d.room_mut().unwrap().select_tab_by_id(&record.tabs[2].id);
        d.split_focused(SplitAxis::Vertical);
        d.finish_split(crate::split_picker::Choice::Terminal, window, cx);
        let (request_ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Split(params) if params.as_child && params.anchor_tab_id == record.tabs[2].id));
        d.unsplit_focused();
        let saved = d.bridge.test_worktrees.as_ref().unwrap().layouts.borrow()[1].3.clone();
        assert_eq!(saved.groups[0], PaneNode::leaf(extra.id.clone()));
        assert_eq!(saved.groups[3], PaneNode::leaf(record.tabs[0].id.clone()));
        assert_eq!(saved.groups[4], PaneNode::leaf(b.id.clone()));
        assert!(layout_matches_tabs(&saved, &record.tabs));
        assert_eq!(d.room().unwrap().focused_tab_id(), Some(record.tabs[2].id.as_str()));

        d.select_sidebar_scope(&key, Some(scope(0, C)), window, cx);
        assert!(!d.apply_worktree_reply(request_ticket, Err(RpcError::new(ErrorKind::Unavailable, "late split", None)), cx));
        d.close_focused_tab(window, cx);
        assert_eq!(d.active_room_id.as_ref(), Some(&record.id));
        assert_eq!(active(d), Some(&scope(0, C)));
        assert_eq!(d.room().unwrap().focused_tab_id(), None);
        assert!(d.room().unwrap().tabs.iter().any(crate::TabView::is_selectable));
        assert!(d.room().unwrap().layout.groups.iter().any(|g| g.contains(&b.id)));
        record.tabs.pop();
        record.layout.as_mut().unwrap().remove_tab(&b.id);
        catalog(d, &record, cx);
        assert_eq!(d.active_room_id.as_ref(), Some(&record.id));
        assert_eq!(active(d), Some(&scope(0, C)));
        assert_eq!(d.room().unwrap().focused_tab_id(), None);
    }));
}

fn tab_drag(d: &Desktop, id: &str) -> crate::TabDrag {
    let room = d.room().unwrap();
    crate::TabDrag {
        host_id: d.active_host_id.clone(),
        conn_id: d.connection_id(&d.active_host_id).unwrap(),
        room_id: room.id.clone(),
        scope: room.active_scope.clone(),
        primary_tab_id: id.into(),
        label: "test".into(),
    }
}

#[gpui::test]
fn tab_drag_insertion_preserves_interleaved_raw_trees_and_focus(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            let mut record = split_room_rec();
            record.repo = Some(repo(0));
            record.tabs[1].worktree_scope = Some(scope(0, A));
            record.tabs[2].worktree_scope = Some(scope(0, A));
            record.tabs.extend((4..=8).map(|i| tab_rec(i, true)));
            let [a, _, _, b, c, closing, b_focused, b_closing] =
                std::array::from_fn::<_, 8, _>(|i| record.tabs[i].id.clone());
            let layout = record.layout.as_mut().unwrap();
            for id in [&b, &c, &closing] {
                layout.append_tab(id.clone());
            }
            assert!(
                layout
                    .split_leaf(&b, SplitAxis::Vertical, b_focused.clone(), 6100)
                    .unwrap()
            );
            assert!(
                layout
                    .split_leaf(&b_focused, SplitAxis::Horizontal, b_closing.clone(), 4200)
                    .unwrap()
            );
            catalog(d, &record, cx);
            let original = record.layout.as_ref().unwrap().groups.clone();
            let room = d.room_mut().unwrap();
            for tab in &mut room.tabs {
                tab.closing = tab.id == closing || tab.id == b_closing;
            }
            assert!(room.select_tab_in_scope(&b_focused));
            room.zoomed_tab_id = Some(b_focused.clone());
            for (step, (source, before, order, selected)) in [
                (&a, 3, [2, 1, 3, 0, 4], 0), // A after C: [B, X, C, A, closing]
                (&a, 0, [0, 1, 2, 3, 4], 2),
                (&c, 0, [3, 1, 0, 2, 4], 3), // C before A: [C, X, A, B, closing]
                (&a, 3, [3, 1, 2, 0, 4], 2),
                (&a, 1, [3, 1, 0, 2, 4], 3),
            ]
            .into_iter()
            .enumerate()
            {
                let drag = tab_drag(d, source);
                assert!(d.insert_tab_group(&drag, before));
                let room = d.room().unwrap();
                assert_eq!(room.layout.groups, order.map(|i| original[i].clone()));
                assert_eq!(room.selected_group, selected);
                assert_eq!(room.focused_tab_id(), Some(b_focused.as_str()));
                assert_eq!(room.zoomed_tab_id.as_ref(), Some(&b_focused));
                assert_eq!(room.tabs.iter().filter(|t| t.closing).count(), 2);
                assert!(layout_matches_tabs(&room.layout, &record.tabs));
                let writes = d.bridge.test_worktrees.as_ref().unwrap().layouts.borrow();
                assert_eq!(writes.len(), step + 1);
                assert_eq!(
                    writes[step],
                    (
                        "local".into(),
                        record.id.clone(),
                        Some(1),
                        room.layout.clone()
                    )
                );
            }
        })
    });
}

#[gpui::test]
fn tab_drag_rejects_ineligible_and_stale_drops_without_mutation(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |d, _| {
            mock(d);
            let a = split_room_rec().tabs[0].id.clone();
            let drag = tab_drag(d, &a);
            let layout = d.room().unwrap().layout.clone();
            let assert_unchanged = |d: &Desktop| {
                assert_eq!(d.room().unwrap().layout, layout);
                assert!(
                    d.bridge
                        .test_worktrees
                        .as_ref()
                        .unwrap()
                        .layouts
                        .borrow()
                        .is_empty()
                );
            };
            for slot in [0, 1, 3] {
                assert!(!d.insert_tab_group(&drag, slot));
            }
            for stale in [
                crate::TabDrag {
                    host_id: "other-host".into(),
                    ..drag.clone()
                },
                crate::TabDrag {
                    conn_id: drag.conn_id + 1,
                    ..drag.clone()
                },
                crate::TabDrag {
                    room_id: "other-room".into(),
                    ..drag.clone()
                },
                crate::TabDrag {
                    scope: Some(scope(0, A)),
                    ..drag.clone()
                },
                crate::TabDrag {
                    primary_tab_id: "missing".into(),
                    ..drag.clone()
                },
            ] {
                assert!(!d.insert_tab_group(&stale, 2));
            }
            let seq = d.machines[0].catalog_seq.take();
            assert!(!d.insert_tab_group(&drag, 2));
            d.machines[0].catalog_seq = seq;
            d.layout.pane_drag = Some(crate::PaneDrag {
                host_id: drag.host_id.clone(),
                room_id: drag.room_id.clone(),
                group_idx: 1,
                path: Default::default(),
                axis: SplitAxis::Horizontal,
                parent_origin: 0.,
                parent_extent: 100.,
                canvas_origin: 0.,
                grab_offset: 0.,
                dirty: false,
            });
            assert!(!d.insert_tab_group(&drag, 2));
            d.layout.pane_drag = None;
            d.room_mut().unwrap().tabs[0].closing = true;
            assert!(!d.insert_tab_group(&drag, 2));
            let b = tab_drag(d, &split_room_rec().tabs[1].id);
            assert!(!d.insert_tab_group(&b, 1)); // one remaining visible group
            let sc = Some(scope(0, A));
            d.room_mut().unwrap().active_scope = sc.clone();
            assert!(!d.insert_tab_group(
                &crate::TabDrag {
                    scope: sc.clone(),
                    ..b.clone()
                },
                1
            )); // zero
            for tab in &mut d.room_mut().unwrap().tabs {
                tab.worktree_scope = sc.clone();
                tab.closing = false;
            }
            let wt = d.bridge.test_worktrees.take();
            assert!(!d.insert_tab_group(&crate::TabDrag { scope: sc, ..drag }, 2));
            d.bridge.test_worktrees = wt;
            assert_unchanged(d);
        })
    });
}

const FIRST_TAB: &str = "terminal-tab-ses_00000000000000000000000001";
const SPLIT_TAB: &str = "terminal-tab-ses_00000000000000000000000002";
const THIRD_GROUP: &str = "terminal-tab-ses_00000000000000000000000004";

fn tab_bounds(cx: &mut VisualTestContext, id: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(id)
        .unwrap_or_else(|| panic!("missing {id}"))
}

fn drag_to(cx: &mut VisualTestContext, from: Point<Pixels>, to: Point<Pixels>) {
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
}

fn drop_at(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
}

fn layout_writes(d: &Desktop) -> usize {
    d.bridge
        .test_worktrees
        .as_ref()
        .unwrap()
        .layouts
        .borrow()
        .len()
}

#[gpui::test]
fn tab_drag_active_and_inactive_commit_only_on_drop_and_roll_back(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let record = split_room_rec();
    let original = record.layout.unwrap();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            mock(d);
            d.focus.focus(window);
            cx.notify();
        })
    });
    for (step, (source, destination, original_at_end)) in [
        (FIRST_TAB, SPLIT_TAB, 0), // first attempt will be rejected
        (FIRST_TAB, SPLIT_TAB, 0),
        (SPLIT_TAB, FIRST_TAB, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let from = tab_bounds(cx, source).center();
        let dest = tab_bounds(cx, destination);
        let to = point(dest.right() - px(2.), dest.center().y);
        let focus_seq = cx.update(|_, app| view.read(app).focus_ctl.focus_seq);
        drag_to(cx, from, to);
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(layout_writes(d), step);
            assert_eq!(
                d.layout.tab_drag.as_ref().unwrap().insert_before_vis,
                Some(2)
            );
        });
        assert!(cx.debug_bounds("tab-insertion-cue").is_some());
        assert_eq!(tab_bounds(cx, destination), dest);
        drop_at(cx, to);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                assert_eq!(layout_writes(d), step + 1);
                assert!(d.layout.tab_drag.is_none() && d.active_overlay.is_none());
                assert_eq!(d.focus_ctl.focus_seq, focus_seq);
                assert!(d.focus.is_focused(window));
                assert!(d.test_tab_requests.is_empty());
                let room = d.room().unwrap();
                assert_eq!(room.layout.groups[1], original.groups[original_at_end]);
                assert_eq!(room.focused_tab_id(), Some(record.tabs[1].id.as_str()));
                if step == 0 {
                    let layout = d.bridge.test_worktrees.as_ref().unwrap().layouts.borrow()[0]
                        .3
                        .clone();
                    assert_eq!(room.layout, layout);
                    d.handle_host_event(
                        "local",
                        None,
                        crate::BridgeEvent::LayoutSaveFailed {
                            room_id: record.id.clone(),
                            attempted: layout,
                            connection: None,
                            message: "test rejection".into(),
                        },
                        &mut crate::HostBridge::new(&[]).take_inbox(),
                        cx,
                    );
                    assert_eq!(d.room().unwrap().layout, original);
                    assert_eq!(
                        d.room().unwrap().focused_tab_id(),
                        Some(record.tabs[1].id.as_str())
                    );
                    assert_eq!(
                        d.notice.as_deref(),
                        Some("Failed to save layout: test rejection")
                    );
                    assert_eq!(layout_writes(d), 1);
                    cx.notify();
                }
            })
        });
    }
}

#[gpui::test]
fn tab_drag_close_click_outside_escape_and_blur(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let layout = split_room_rec().layout.unwrap();
    let pty_bytes = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            mock(d);
            d.focus.focus(window);
            d.room_mut().unwrap().focused_tab_mut().unwrap().mode = crate::ControlMode::Control;
            window.activate_window();
            let bytes = pty_bytes.clone();
            d.test_input_sink = Some(Box::new(move |_, _, packet| {
                bytes.set(bytes.get() + packet.len())
            }));
            cx.notify();
        })
    });
    let first = tab_bounds(cx, FIRST_TAB);
    let before_first = point(first.left() + px(2.), first.center().y);
    let split = tab_bounds(cx, SPLIT_TAB).center();
    let close = tab_bounds(cx, "close-tab").center();
    drag_to(cx, close, before_first);
    cx.update(|_, app| assert!(!app.has_active_drag()));
    drop_at(cx, before_first);
    let outside = point(first.center().x, first.bottom() + px(40.));
    drag_to(cx, split, before_first);
    assert!(cx.debug_bounds("tab-insertion-cue").is_some());
    cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("tab-insertion-cue").is_none());
    drop_at(cx, outside);
    drag_to(cx, split, before_first);
    cx.simulate_keystrokes("escape");
    drop_at(cx, before_first);
    assert_eq!(pty_bytes.get(), 0);
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.test_tab_requests.is_empty());
        assert_eq!(d.room().unwrap().layout, layout);
        assert_eq!(layout_writes(d), 0);
        assert!(
            d.active_overlay.is_none() && d.layout.tab_drag.is_none() && !app.has_active_drag()
        );
    });
    cx.update(|window, _| assert!(window.is_window_active()));
    drag_to(cx, split, before_first);
    cx.deactivate_window();
    cx.update(|window, app| assert!(!window.is_window_active() && !app.has_active_drag()));
    drop_at(cx, before_first);
    cx.update(|_, app| assert_eq!(layout_writes(view.read(app)), 0));
    click(cx, FIRST_TAB);
    cx.update(|_, app| assert_eq!(view.read(app).room().unwrap().selected_group, 0));
    click(cx, FIRST_TAB);
    cx.update(|_, app| {
        assert!(matches!(
            view.read(app).active_overlay,
            Some(ActiveOverlay::RenameModal(_))
        ))
    });
    click(cx, "rename-cancel");
    click(cx, "close-tab");
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.test_tab_requests.iter().any(|request| matches!(request, crate::TestTabRequest::CloseCascade { parent, peek: false, .. } if parent.tab_id == split_room_rec().tabs[0].id)));
        assert_eq!(layout_writes(d), 0);
    });
}

#[gpui::test]
fn tab_drag_scope_switch_cancels_and_worktree_accepts_trailing_space(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repo = Some(repo(0));
    for i in 4..=5 {
        let mut tab = tab_rec(i, true);
        tab.worktree_scope = Some(scope(0, A));
        record.layout.as_mut().unwrap().append_tab(tab.id.clone());
        record.tabs.push(tab);
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    let from = tab_bounds(cx, FIRST_TAB).center();
    let target = tab_bounds(cx, SPLIT_TAB);
    drag_to(cx, from, point(target.right() - px(2.), target.center().y));
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            assert!(cx.has_active_drag());
            let key = RoomKey {
                host_id: "local".into(),
                room_id: record.id.clone(),
            };
            d.select_sidebar_scope(&key, Some(scope(0, A)), window, cx);
            cx.notify();
        })
    });
    cx.run_until_parked();
    let last = tab_bounds(cx, "terminal-tab-ses_00000000000000000000000005");
    let trailing = point(last.right() + px(12.), last.center().y);
    assert!(tab_bounds(cx, "tab-scroll").contains(&trailing));
    drop_at(cx, trailing);
    cx.update(|_, app| {
        assert!(!app.has_active_drag());
        assert_eq!(layout_writes(view.read(app)), 0);
    });
    let from = tab_bounds(cx, THIRD_GROUP).center();
    drag_to(cx, from, trailing);
    assert!(cx.debug_bounds("tab-insertion-cue").is_some());
    drop_at(cx, trailing);
    cx.update(|_, app| {
        let d = view.read(app);
        let original = &record.layout.as_ref().unwrap().groups;
        let groups = &d.room().unwrap().layout.groups;
        assert_eq!(
            groups,
            &[
                original[0].clone(),
                original[1].clone(),
                original[3].clone(),
                original[2].clone()
            ]
        );
        assert_eq!(layout_writes(d), 1);
    });
}

#[gpui::test]
fn tab_drag_palette_shortcut_cancels_before_mouse_up(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            mock(d);
            d.focus.focus(window);
            cx.notify();
        })
    });
    let from = tab_bounds(cx, FIRST_TAB).center();
    let target = tab_bounds(cx, SPLIT_TAB);
    let to = point(target.right() - px(2.), target.center().y);
    drag_to(cx, from, to);
    cx.update(|_, app| assert!(app.has_active_drag()));
    assert!(cx.debug_bounds("tab-insertion-cue").is_some());
    cx.simulate_keystrokes("secondary-shift-k");
    cx.run_until_parked();
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(matches!(
            d.active_overlay,
            Some(ActiveOverlay::PluginCommandPalette(_))
        ));
        assert!(d.layout.tab_drag.is_none() && !app.has_active_drag());
    });
    assert!(cx.debug_bounds("tab-insertion-cue").is_none());
    cx.simulate_keystrokes("escape"); // Remove occlusion before trying the original drop.
    drop_at(cx, to);
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.active_overlay.is_none());
        assert_eq!(layout_writes(d), 0);
        assert_eq!(d.room().unwrap().layout, split_room_rec().layout.unwrap());
    });
}

#[gpui::test]
fn tab_drag_rejects_connection_replaced_before_render(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            cx.notify();
        })
    });
    let from = tab_bounds(cx, FIRST_TAB).center();
    let target = tab_bounds(cx, SPLIT_TAB);
    let to = point(target.right() - px(2.), target.center().y);
    drag_to(cx, from, to);
    let record = split_room_rec();
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert!(cx.has_active_drag());
            let drag = d.layout.tab_drag.as_ref().unwrap().source.clone();
            assert_eq!(drag.conn_id, 1);
            let mut inbox = crate::HostBridge::new(&[]).take_inbox();
            for state in [
                ConnectionState::Disconnected("test".into()),
                ConnectionState::Connected {
                    host_id: "local".into(),
                    conn_id: 2,
                    features: vec![],
                },
            ] {
                d.handle_host_event(
                    "local",
                    None,
                    crate::BridgeEvent::StateChanged(state),
                    &mut inbox,
                    cx,
                );
            }
            let mut replacement = Catalog::empty("local");
            replacement.rooms.push(record.clone());
            d.apply_catalog("local", 2, 1, replacement, cx);
            assert!(d.tab_drag_allowed());
            assert_eq!(d.active_room_id.as_ref(), Some(&drag.room_id));
            assert_eq!(active(d), drag.scope.as_ref());
            // The old payload fails even though the strip is eligible again before the next frame.
            assert!(!d.insert_tab_group(&drag, 2));
            assert_eq!(layout_writes(d), 0);
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| assert!(!app.has_active_drag()));
    drop_at(cx, to);
    cx.update(|_, app| {
        let d = view.read(app);
        assert!(d.layout.tab_drag.is_none());
        assert_eq!(layout_writes(d), 0);
        assert_eq!(d.room().unwrap().layout, record.layout.unwrap());
    });
}

#[gpui::test]
fn tab_drag_scrolled_strip_uses_painted_midpoints(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.simulate_resize(size(px(460.), px(560.)));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            let mut record = split_room_rec();
            record.tabs.extend((4..=7).map(|i| tab_rec(i, true)));
            for tab in &mut record.tabs {
                tab.name = Some("A long fixed tab title to overflow the strip".into());
            }
            for tab in &record.tabs[3..] {
                record.layout.as_mut().unwrap().append_tab(tab.id.clone());
            }
            catalog(d, &record, cx);
            d.room_mut()
                .unwrap()
                .select_tab_in_scope(&record.tabs[0].id);
            cx.notify();
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            let offset = d.layout.tab_scroll.bounds_for_item(1).unwrap().left()
                - d.layout.tab_scroll.bounds().left();
            assert!(offset > px(0.) && d.layout.tab_scroll.max_offset().width > offset);
            d.layout.tab_scroll.set_offset(point(-offset, px(0.)));
            window.refresh();
            cx.notify();
        })
    });
    cx.run_until_parked();
    let source = tab_bounds(cx, SPLIT_TAB);
    let destination = tab_bounds(cx, THIRD_GROUP);
    let viewport = tab_bounds(cx, "tab-scroll");
    let to = point(destination.center().x + px(2.), destination.center().y);
    assert!(
        viewport.contains(&source.center()) && viewport.contains(&to),
        "{viewport:?} {source:?} {destination:?}"
    );
    drag_to(cx, source.center(), to);
    drop_at(cx, to);
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(layout_writes(d), 1);
        let room = d.room().unwrap();
        assert_eq!(room.layout.groups[1], PaneNode::leaf(tab_rec(4, true).id));
        assert_eq!(
            room.layout.groups[2],
            split_room_rec().layout.unwrap().groups[1]
        );
    });
}

#[test]
fn host_path_validation_and_unbranched_labels_are_platform_independent() {
    for path in [
        "/",
        "/api/work é",
        r"C:\repo",
        "D:/repo",
        r"\\server\share\repo",
        r"\\?\D:\repo",
        r"\\?\UNC\server\share\repo",
    ] {
        assert!(is_absolute_host_path(path), "{path:?}");
    }
    for path in [
        "",
        "/api/\0repo",
        "repo/.git",
        "C:",
        r"C:repo",
        r"\rooted-but-drive-relative",
        r"\\server",
        r"\\.\pipe\repo",
        r"\\?\GLOBALROOT\Device\repo",
        r"\\?\UNC\server",
    ] {
        assert!(!is_absolute_host_path(path), "{path:?}");
    }
    assert_eq!(worktree_label(r"C:\projects\detached\", None), "detached");
    assert_eq!(worktree_label("/projects/detached/", None), "detached");
    assert_eq!(worktree_label(r"C:\repo", Some("refs/heads/main")), "main");
}

#[test]
fn refuses_force_on_unrelated_git_errors_and_layout_on_incomplete_or_mixed_tabs() {
    let error = |message| {
        RpcError::with_code(
            ErrorKind::InvalidParams,
            "git_command_failed",
            message,
            None,
        )
    };
    assert_eq!(
        next_force(
            &error(
                "fatal: '/api/linked' contains modified or untracked files, use --force to delete it"
            ),
            A,
            0
        ),
        Some(1)
    );
    assert_eq!(
        next_force(&error("fatal: '/api/main' is a main working tree"), A, 0),
        None
    );
    assert_eq!(
        next_force(
            &error(
                "fatal: '/other' contains modified or untracked files, use --force to delete it"
            ),
            A,
            0
        ),
        None
    );
    let mut room = split_room_rec();
    let layout = room.layout.as_ref().unwrap();
    assert!(layout_matches_tabs(layout, &room.tabs));
    assert!(!layout_matches_tabs(
        &RoomLayout {
            groups: vec![layout.groups[0].clone()]
        },
        &room.tabs
    ));
    room.tabs[2].worktree_scope = Some(scope(0, A));
    assert!(!layout_matches_tabs(layout, &room.tabs));
}

mod scope_transition {
    use super::super::{
        WorktreeCommand, WorktreeConnection, WorktreeHost, WorktreeModal, WorktreeState,
        WorktreeTicket, controller::sync_worktree_context,
    };
    use crate::{
        MachineView, RoomKey, RoomView, layout::TabDrag, modal_input::ModalTextInput,
        ui_scale::UiScale,
    };
    use ddg_agents_proto::host::{PaneNode, RoomId, RoomLayout};
    use gpui::{AnyElement, Context, Div, Entity, FocusHandle, Stateful, Window};
    #[derive(Default)]
    struct MockWorktreeHost {
        state: WorktreeState,
        room: Option<RoomView>,
        invalidated: usize,
        dismissals: Vec<bool>,
    }
    impl WorktreeHost for MockWorktreeHost {
        fn worktree_state(&self) -> &WorktreeState {
            &self.state
        }
        fn worktree_state_mut(&mut self) -> &mut WorktreeState {
            &mut self.state
        }
        fn machine(&self, _host: &str) -> Option<&MachineView> {
            unreachable!()
        }
        fn machines(&self) -> &[MachineView] {
            unreachable!()
        }
        fn active_host_id(&self) -> &str {
            "local"
        }
        fn room(&self) -> Option<&RoomView> {
            self.room.as_ref()
        }
        fn room_mut(&mut self) -> Option<&mut RoomView> {
            unreachable!()
        }
        fn worktree_connection(&self, _host: &str) -> Option<WorktreeConnection> {
            unreachable!()
        }
        fn request_worktree(&self, _ticket: WorktreeTicket, _command: WorktreeCommand) {
            unreachable!()
        }
        fn has_overlay(&self) -> bool {
            unreachable!()
        }
        fn has_peek(&self) -> bool {
            unreachable!()
        }
        fn worktree_modal(&self) -> Option<&WorktreeModal> {
            None
        }
        fn worktree_modal_mut(&mut self) -> Option<&mut WorktreeModal> {
            unreachable!()
        }
        fn set_worktree_modal(&mut self, _modal: WorktreeModal) {
            unreachable!()
        }
        fn clear_overlay(&mut self) {
            unreachable!()
        }
        fn dismiss_scope_overlay(&mut self, changed_room: bool) {
            self.dismissals.push(changed_room)
        }
        fn set_worktree_notice(&mut self, _notice: String) {
            unreachable!()
        }
        fn invalidate_tab_drag(&mut self) {
            self.invalidated += 1
        }
        fn is_active_connected(&self) -> bool {
            true
        }
        fn show_machine_sections(&self) -> bool {
            unreachable!()
        }
        fn record_focus_control(&mut self) {
            unreachable!()
        }
        fn ensure_selected_attached(&mut self) {
            unreachable!()
        }
        fn prepare_scope_switch(
            &mut self,
            _key: &RoomKey,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            unreachable!()
        }
        fn is_pane_dragging(&self) -> bool {
            unreachable!()
        }
        fn schedule_room_icons(&mut self) {
            unreachable!()
        }
        fn root_focus(&self) -> FocusHandle {
            unreachable!()
        }
        fn new_worktree_input(&self, _cx: &mut Context<Self>) -> Entity<ModalTextInput> {
            unreachable!()
        }
        fn sync_terminal_interaction(
            &mut self,
            _window: Option<&mut Window>,
            _cx: &mut Context<Self>,
        ) {
            unreachable!()
        }
        fn tab_drag_source(&self, _drag: &TabDrag) -> Option<(Vec<(usize, PaneNode)>, usize)> {
            unreachable!()
        }
        fn set_room_layout(
            &self,
            _host: &str,
            _room: RoomId,
            _seq: Option<u64>,
            _layout: RoomLayout,
        ) {
            unreachable!()
        }
        fn ui_scale(&self) -> UiScale {
            unreachable!()
        }
        fn render_room_row(
            &self,
            _host: &str,
            _room: &RoomView,
            _indented: bool,
            _compact: bool,
            _cx: &mut Context<Self>,
        ) -> Stateful<Div> {
            unreachable!()
        }
        fn sidebar_label(&self, _id: &'static str, _label: &'static str) -> Div {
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
        fn add_tab(&mut self) {
            unreachable!()
        }
        fn launch_default(&mut self, _location: usize) {
            unreachable!()
        }
    }
    #[test]
    fn scope_transition_preserves_keyboard_only_within_the_same_room() {
        let key = RoomKey {
            host_id: "local".into(),
            room_id: "room".into(),
        };
        let mut state = WorktreeState::default();
        assert!(
            state
                .update_context(Some((key.clone(), None)))
                .unwrap()
                .changed_room
        );
        state.keyboard = true;
        let scope = super::scope(0, super::A);
        assert!(
            !state
                .update_context(Some((key.clone(), Some(scope.clone()))))
                .unwrap()
                .changed_room
        );
        assert!(state.keyboard);
        assert!(state.update_context(Some((key, Some(scope)))).is_none());
        assert!(state.update_context(None).unwrap().changed_room);
        assert!(!state.keyboard);
    }
    #[test]
    fn worktree_controller_only_invalidates_drag_on_context_change() {
        let mut host = MockWorktreeHost::default();
        let record = crate::tests::room_rec(7, vec![]);
        host.room = Some(RoomView::from_record(&record, vec![]));
        sync_worktree_context(&mut host);
        sync_worktree_context(&mut host);
        assert_eq!(host.invalidated, 1);
        assert_eq!(host.dismissals, [true]);
    }
}
