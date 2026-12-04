use super::{
    ActiveOverlay, AttachedRepoRecord, Catalog, ConnectionState, Desktop, HostTransport,
    MachineView, NavDir, PaneNode, RepoWorktreesErrorCode, RepoWorktreesResult,
    RepoWorktreesStatus, RoomAttachRepoParams, RoomDetachRepoParams, RoomKey, RoomLayout,
    RoomRecord, RpcError, SplitAxis, TabCreateParams, WorktreeBranchMode, WorktreeCommand,
    WorktreeCreateParams, WorktreeCreateResult, WorktreeInfo, WorktreeListParams,
    WorktreeListResult, WorktreeRemoveParams, WorktreeRemoveResult, WorktreeReply, WorktreeScope,
    WorktreeTicket, is_absolute_host_path, layout_matches_tabs, next_force, worktree_label,
};
use crate::host_bridge::TestWorktrees;
use crate::tests::{
    headless::{click_settings_control as click, connected_terminals, desktop},
    split_room_rec, tab_rec,
};
use ddg_agents_proto::rpc::ErrorKind;
use gpui::TestAppContext;

const A: &str = "/api/main";
const B: &str = "/web/main";
const C: &str = "/api/work é";

fn repo(index: usize) -> AttachedRepoRecord {
    let label = ["api", "web"][index];
    AttachedRepoRecord {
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

fn info(path: &str) -> WorktreeInfo {
    WorktreeInfo {
        path: path.into(),
        head_sha: None,
        branch: Some("refs/heads/main".into()),
        is_main: true,
        detached: false,
        bare: false,
        locked: None,
        prunable: None,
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

fn respond(d: &mut Desktop, repos: Vec<RepoWorktreesResult>, cx: &mut gpui::Context<Desktop>) -> WorktreeTicket {
    let (ticket, command) = request(d);
    assert!(matches!(
        command,
        WorktreeCommand::List(WorktreeListParams { repo_id: None, .. })
    ));
    assert!(d.apply_worktree_reply(
        ticket.clone(),
        Ok(WorktreeReply::List(WorktreeListResult { repos })),
        cx,
    ));
    ticket
}

fn mock(d: &mut Desktop) {
    connected_terminals(d);
    d.bridge.test_worktrees = Some(TestWorktrees {
        generation: 1,
        supported: true,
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
    assert!(cx.debug_bounds("room-worktrees-chevron").is_none());
    let mut record = split_room_rec();
    record.repos = vec![repo(0)];
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            assert_eq!(active(d), None);
            respond(d, vec![ok(0, vec![info(A)])], cx);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("repo-heading").is_none());
    click(cx, "worktree-/api/main");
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
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| {
        assert_eq!(active(view.read(app)), Some(&scope(0, A)));
        assert_eq!(
            view.read(app).room().unwrap().focused_tab_id(),
            Some(record.tabs[2].id.as_str())
        );
    });
    record.repos.push(repo(1));
    let mut b = tab_rec(4, true);
    b.worktree_scope = Some(scope(1, B));
    record.tabs.push(b.clone());
    record.layout.as_mut().unwrap().append_tab(b.id.clone());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let c = WorktreeInfo {
                is_main: false,
                detached: true,
                locked: Some(String::new()),
                prunable: Some("missing".into()),
                ..info(C)
            };
            respond(d, vec![ok(0, vec![info(A), c]), ok(1, vec![info(B)])], cx);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("repo-heading").is_some());
    for badge in [
        "worktree-status:main",
        "worktree-status:detached",
        "worktree-status:locked",
        "worktree-status:prunable",
    ] {
        assert!(cx.debug_bounds(badge).is_some());
    }
    click(cx, "worktree-/web/main");
    cx.update(|_, app| {
        assert_eq!(
            view.read(app).room().unwrap().focused_tab_id(),
            Some(b.id.as_str())
        )
    });
    cx.simulate_keystrokes("f6 up up up");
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
    record.repos = vec![repo(0)];
    for tab in &mut record.tabs[1..] {
        tab.worktree_scope = Some(scope(0, A));
    }
    cx.update(|_, app| view.update(app, |d, cx| {
        mock(d);
        catalog(d, &record, cx);
        cx.notify();
    }));
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| view.update(app, |d, cx| {
        respond(d, vec![ok(0, vec![info(A)])], cx);
        cx.notify();
    }));
    click(cx, "worktree-/api/main");
    cx.update(|_, app| view.update(app, |d, cx| {
        assert_eq!(active(d), Some(&scope(0, A)));
        let key = RoomKey { host_id: "local".into(), room_id: record.id.clone() };
        record.repos = vec![repo(1)];
        for tab in &mut record.tabs {
            tab.worktree_scope = None;
        }
        catalog(d, &record, cx);
        assert_eq!(active(d), None);
        assert!(d.worktrees.expanded_rooms.contains(&key));
        assert_eq!(d.room().unwrap().repos, [repo(1)]);
        assert_eq!(d.room().unwrap().tabs[1].channel, Some(11));
        cx.notify();
    }));
    cx.run_until_parked();
    cx.update(|_, app| view.update(app, |d, cx| {
        let ticket = respond(d, vec![ok(1, vec![info(B)])], cx);
        let inventory = &d.worktrees.inventory[&ticket.key];
        assert_eq!(inventory.repos, [repo(1).id]);
        assert_eq!(inventory.result, Some(Ok(vec![ok(1, vec![info(B)])])));
        cx.notify();
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("worktree-/web/main").is_some());
}

#[gpui::test]
fn empty_scopes_create_exact_parameters_and_share_the_room_cap(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repos = vec![repo(0)];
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
    assert!(cx.debug_bounds("empty-worktree-scope").is_some());
    click(cx, "scope-empty-terminal");
    cx.update(|_, app| {
        let (_, command) = request(view.read(app));
        assert!(matches!(command, WorktreeCommand::Tab(TabCreateParams { room_id: Some(id), worktree_scope: None, space_cwd: None, .. }) if id == record.id));
    });
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| view.update(app, |d, cx| {
        respond(d, vec![ok(0, vec![info(A), info(C)])], cx);
        d.agents = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "default_agent_id": "pi", "agents": [{"id": "pi", "label": "Pi", "argv": ["pi"], "default_cwd": "/default"}]
        })).unwrap();
        cx.notify();
    }));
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
    click(cx, "worktree-/api/main");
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
    record.repos = vec![repo(0)];
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            catalog(d, &record, cx);
            cx.notify();
        })
    });
    click(cx, "room-worktrees-chevron");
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
            assert!(!d.apply_worktree_reply(
                stale,
                Ok(WorktreeReply::List(WorktreeListResult { repos: vec![] })),
                cx,
            ));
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
                vec![RepoWorktreesResult {
                    repo_id: repo(0).id,
                    status: RepoWorktreesStatus::Error {
                        code: RepoWorktreesErrorCode::GitNotInstalled,
                        message: "Git not found".into(),
                    },
                }],
                cx,
            );
            cx.notify();
        })
    });
    assert!(
        cx.debug_bounds("worktree-status:git_not_installed: Git not found")
            .is_some()
    );
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
    click(cx, "refresh-worktrees");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(d, vec![ok(0, vec![])], cx);
            cx.notify();
        })
    });
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_some());
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.bridge.test_worktrees.as_mut().unwrap().supported = false;
            cx.notify();
        })
    });
    assert!(
        cx.debug_bounds("worktree-status:host_update_required")
            .is_some()
    );
    assert!(cx.debug_bounds("worktree-status:No worktrees.").is_none());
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
fn actual_forms_use_typed_actions_and_force_requires_explicit_confirmation(
    cx: &mut TestAppContext,
) {
    const WINDOWS_REPO: &str = r"C:\projects\linked é";
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            mock(d);
            let mut icons = crate::host_bridge::TestRoomIcons::default();
            icons.connections.insert("local".into(), crate::host_bridge::TestRoomIcons::connection("local", 1, true));
            d.bridge.test_room_icons = Some(icons);
            d.machines[0].profile.transport = HostTransport::Ssh {
                target: "mock.example".into(),
                port: None,
                known_hosts_file: None,
                identity_file: None,
            };
            cx.notify();
        })
    });
    cx.update(|window, app| view.update(app, |d, cx| {
        let key = RoomKey { host_id: "local".into(), room_id: d.room().unwrap().id.clone() };
        d.open_rename(crate::RenameTarget::Room(key), String::new(), window, cx);
    }));
    cx.run_until_parked();
    assert!(cx.debug_bounds("room-repo-choose").is_none());
    click(cx, "room-repo-path-input");
    cx.update(|window, app| {
        use gpui::EntityInputHandler as _;
        let Some(ActiveOverlay::RenameModal(state)) = &view.read(app).active_overlay else { panic!() };
        let input = state.room_edit.as_ref().unwrap().repo_input.clone();
        input.update(app, |input, cx| input.replace_text_in_range(None, WINDOWS_REPO, window, cx));
    });
    click(cx, "room-repo-attach");
    let mut record = split_room_rec();
    record.repos = vec![repo(0)];
    let mut a = tab_rec(4, true);
    a.worktree_scope = Some(scope(0, A));
    record.tabs.push(a.clone());
    record.layout.as_mut().unwrap().append_tab(a.id.clone());
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Attach(RoomAttachRepoParams { path, .. }) if path == WINDOWS_REPO));
        catalog(d, &record, cx);
        d.worktrees.expanded_rooms.insert(ticket.key.clone());
        d.sync_worktree_inventory();
        assert!(d.bridge.test_worktrees.as_ref().unwrap().requests.borrow().is_empty());
        d.worktrees.expanded_rooms.remove(&ticket.key);
        assert!(d.apply_worktree_reply(ticket, Ok(WorktreeReply::Attached), cx));
        let Some(ActiveOverlay::RenameModal(state)) = &d.active_overlay else { panic!() };
        let edit = state.room_edit.as_ref().unwrap();
        assert_eq!(edit.repo_input.read(cx).value(), "");
        assert_eq!(edit.repo_notice.as_deref(), Some("Repository attached."));
        cx.notify();
    }));
    click(cx, "rename-cancel");
    click(cx, "room-worktrees-chevron");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            respond(d, vec![ok(0, vec![info(A)])], cx);
            cx.notify();
        })
    });
    click(cx, "new-worktree");
    cx.simulate_keystrokes("alt-right alt-right");
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            let Some(ActiveOverlay::Worktree(modal)) = &d.active_overlay else {
                panic!()
            };
            assert_eq!(modal.mode, 2);
            for (input, value) in modal.inputs.iter().zip([C, "HEAD~2"]) {
                input.update(cx, |input, _| input.set_worktree_value(value));
            }
            cx.notify();
        })
    });
    click(cx, "submit-worktree");
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Create(WorktreeCreateParams { path, branch_mode: WorktreeBranchMode::Detached { target }, .. }) if path == C && target == "HEAD~2"));
        assert!(d.apply_worktree_reply(ticket, Ok(WorktreeReply::Created(WorktreeCreateResult {
            worktree: info(C), repo_worktrees: ok(0, vec![info(A), info(C)]),
        })), cx));
        d.sync_worktree_inventory();
        respond(d, vec![ok(0, vec![info(A), info(C)])], cx);
        cx.notify();
    }));
    click(cx, "worktree-/api/main");
    click(cx, "remove-worktree-/api/main");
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
            reclassified_tabs: vec![], repo_worktrees: ok(0, vec![info(C)]),
        })), cx));
        assert!(d.notice.as_deref().unwrap().contains("do not retry removal"));
        assert!(d.active_overlay.is_none());
        record.tabs.last_mut().unwrap().worktree_scope = None;
        catalog(d, &record, cx);
        assert_eq!(active(d), None);
        assert_eq!(d.room().unwrap().focused_tab_id(), Some(a.id.as_str()));
        cx.notify();
    }));
    click(cx, "detach-repo");
    click(cx, "submit-worktree");
    cx.update(|_, app| view.update(app, |d, cx| {
        let (ticket, cancel_refresh) = request(d);
        assert!(matches!(cancel_refresh, WorktreeCommand::List(_)));
        assert!(matches!(request(d).1, WorktreeCommand::Detach(RoomDetachRepoParams { repo_id, .. }) if repo_id == repo(0).id));
        assert!(!d.apply_worktree_reply(ticket, Err(RpcError::new(ErrorKind::Unavailable, "late error", None)), cx));
        cx.notify();
    }));
}

#[gpui::test]
fn scoped_layout_edits_keep_inactive_trees_and_closing_a_scope_keeps_the_room(
    cx: &mut TestAppContext,
) {
    let (view, cx) = desktop(cx);
    let mut record = split_room_rec();
    record.repos = vec![repo(0), repo(1)];
    record.tabs[0].worktree_scope = Some(scope(0, A));
    let mut extra = tab_rec(4, true);
    extra.worktree_scope = Some(scope(0, A));
    let mut b = tab_rec(5, true);
    b.worktree_scope = Some(scope(1, B));
    record.tabs.extend([extra.clone(), b.clone()]);
    let layout = record.layout.as_mut().unwrap();
    layout.append_tab(extra.id.clone());
    layout.append_tab(b.id.clone());
    cx.update(|window, app| view.update(app, |d, cx| {
        mock(d);
        catalog(d, &record, cx);
        let key = RoomKey { host_id: "local".into(), room_id: record.id.clone() };
        d.select_sidebar_scope(&key, Some(scope(0, A)), window, cx);
        d.reorder_scoped_group(1);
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
        let (request_ticket, command) = request(d);
        assert!(matches!(command, WorktreeCommand::Split(params) if params.anchor_tab_id == record.tabs[2].id));
        d.unsplit_focused();
        let saved = d.bridge.test_worktrees.as_ref().unwrap().layouts.borrow()[1].3.clone();
        assert_eq!(saved.groups[0], PaneNode::leaf(extra.id.clone()));
        assert_eq!(saved.groups[3], PaneNode::leaf(record.tabs[0].id.clone()));
        assert_eq!(saved.groups[4], PaneNode::leaf(b.id.clone()));
        assert!(layout_matches_tabs(&saved, &record.tabs));
        assert_eq!(d.room().unwrap().focused_tab_id(), Some(record.tabs[2].id.as_str()));

        d.select_sidebar_scope(&key, Some(scope(1, B)), window, cx);
        assert!(!d.apply_worktree_reply(request_ticket, Err(RpcError::new(ErrorKind::Unavailable, "late split", None)), cx));
        d.close_focused_tab(window, cx);
        assert_eq!(d.active_room_id.as_ref(), Some(&record.id));
        assert_eq!(active(d), Some(&scope(1, B)));
        assert_eq!(d.room().unwrap().focused_tab_id(), None);
        assert!(d.room().unwrap().tabs.iter().any(crate::TabView::is_selectable));
        assert!(d.room().unwrap().layout.groups.iter().any(|g| g.contains(&b.id)));
        record.tabs.pop();
        record.layout.as_mut().unwrap().remove_tab(&b.id);
        catalog(d, &record, cx);
        assert_eq!(d.active_room_id.as_ref(), Some(&record.id));
        assert_eq!(active(d), Some(&scope(1, B)));
        assert_eq!(d.room().unwrap().focused_tab_id(), None);
    }));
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
                "fatal: '/api/main' contains modified or untracked files, use --force to delete it"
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
