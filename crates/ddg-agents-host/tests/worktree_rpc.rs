#![cfg(unix)]

mod common;

use common::{HostClient, HostSandbox, code, eventually, executor, git, git_repo};
use ddg_agents_proto::host::{
    PaneNode, RepoWorktreesErrorCode, RepoWorktreesStatus, RoomLayout,
    RoomRecord, TabAttachResult, TabCloseResult, TabRuntimeState, TabSplitResult, WorktreeInfo,
};
use ddg_agents_proto::terminal::ControlMode;
use serde_json::{Value, json};
use std::{fs, path::Path};

fn value(host: &mut HostClient, method: &str, params: Value) -> Value {
    host.call(method, params).unwrap()
}

fn create_room(host: &mut HostClient, path: &Path) -> RoomRecord {
    host.call::<ddg_agents_proto::host::RoomCreateResult>(
        "host.room_create",
        json!({"cols":80,"rows":24,"space_cwd":path,"executor":executor("exec cat")}),
    ).unwrap().room
}

fn auto_repo(host: &mut HostClient, room_id: &str) -> String {
    eventually(|| room(host, room_id).repos.first().map(|repo| repo.id.clone()))
}

fn inventory(status: &Value) -> Vec<WorktreeInfo> {
    match serde_json::from_value(status.clone()).unwrap() {
        RepoWorktreesStatus::Ok { items } => items,
        other => panic!("expected Git inventory, got {other:?}"),
    }
}

fn room(host: &mut HostClient, id: &str) -> RoomRecord {
    host.catalog()
        .catalog
        .rooms
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
}

fn scoped(room: &str, repo: &str, path: &Path, command: &str) -> Value {
    json!({"room_id":room,"worktree_scope":{"repo_id":repo,"worktree_path":path},
        "executor":executor(command),"cols":80,"rows":24})
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn operator_inventory_remove_and_reclassify_preserve_layout_and_lease() {
    let mut sb = HostSandbox::new("worktree");
    sb.start_host();
    let mut host = sb.connect();
    let root = sb.root.canonicalize().unwrap();
    let api = root.join("api");
    let web = root.join("web");
    git_repo(&api);
    git_repo(&web);
    let ext = root.join("외부 worktree\nline with spaces ");
    let stale = root.join("prunable");
    git(
        &api,
        &["worktree", "add", "--detach", "--", text(&ext), "HEAD"],
    );
    git(
        &api,
        &["worktree", "add", "--detach", "--", text(&stale), "HEAD"],
    );
    fs::rename(&stale, root.join("externally-moved")).unwrap();
    let first = create_room(&mut host, &ext);
    let second = create_room(&mut host, &api);
    let web_room = create_room(&mut host, &web);
    let (r1, r2) = (first.id.as_str(), second.id.as_str());
    let aid = auto_repo(&mut host, r1);
    let wid = auto_repo(&mut host, &web_room.id);
    assert_ne!(aid, wid);
    assert_eq!(auto_repo(&mut host, r2), aid);
    assert_eq!(room(&mut host, r1).repos.len(), 1);
    assert_eq!(room(&mut host, r1).repos[0].label, "api");
    let list = value(&mut host, "host.worktree_list", json!({"room_id":r1}));
    let web_list = value(&mut host, "host.worktree_list", json!({"room_id":web_room.id}));
    let api_items = inventory(&list["repos"][0]["status"]);
    let web_items = inventory(&web_list["repos"][0]["status"]);
    for (items, main) in [(&api_items, &api), (&web_items, &web)] {
        assert!(items[0].is_main);
        assert_eq!(items[0].path, text(main));
        assert_eq!(items[0].branch.as_deref(), Some("main"));
    }
    assert!(api_items.iter().any(|w| w.path == text(&ext) && w.detached));
    assert!(
        api_items
            .iter()
            .any(|w| w.path == text(&stale) && w.prunable.is_some())
    );
    for path in [&web, &stale, &root] {
        let mut params = scoped(r1, &aid, path, "exec cat");
        params["space_cwd"] = json!(api);
        assert_eq!(
            code(host.call::<Value>("host.tab_create", params).unwrap_err()),
            "invalid_params"
        );
    }
    let create = |host: &mut HostClient, path: &Path, mode: Value| {
        host.call::<Value>(
            "host.worktree_create",
            json!({"room_id":r1,"repo_id":aid,"path":path,"branch_mode":mode}),
        )
    };
    let added = root.join("feature branch worktree");
    for (path, mode) in [
        (
            added.clone(),
            json!({"kind":"new_branch","branch":"--force"}),
        ),
        (added.clone(), json!({"kind":"detached","target":"--force"})),
        (
            api.join(".git/forbidden"),
            json!({"kind":"detached","target":"HEAD"}),
        ),
    ] {
        assert_eq!(
            code(create(&mut host, &path, mode).unwrap_err()),
            "invalid_params"
        );
        assert!(!path.exists());
    }
    assert_eq!(
        create(
            &mut host,
            &added,
            json!({"kind":"new_branch","branch":"feature","start_point":"HEAD"})
        )
        .unwrap()["worktree"]["branch"],
        "feature"
    );
    let mut launch = scoped(r1, &aid, &ext, "exec cat");
    launch["source_tab_id"] = json!(first.tabs[0].id);
    launch["default_home_cwd"] = json!(true);
    launch["name"] = json!("Worktree alias");
    let left = value(&mut host, "host.tab_create", launch);
    assert_eq!(left["tab"]["name"], "Worktree alias");
    let other = value(
        &mut host,
        "host.tab_create",
        scoped(r2, &aid, &ext, "exec cat"),
    );
    assert_eq!(left["tab"]["space_cwd"], json!(ext));
    let split: TabSplitResult = host
        .call(
            "host.tab_split",
            json!({"anchor_tab_id":left["tab"]["id"],
        "axis":"horizontal","executor":executor("exec cat"),"cols":80,"rows":24}),
        )
        .unwrap();
    assert_eq!(
        json!(split.tab.worktree_scope),
        left["tab"]["worktree_scope"]
    );
    let before = room(&mut host, r1);
    let before_other = room(&mut host, r2);
    let mixed = RoomLayout {
        groups: vec![
            PaneNode::Split {
                axis: ddg_agents_proto::host::SplitAxis::Horizontal,
                ratio_bp: 5000,
                first: Box::new(PaneNode::leaf(first.tabs[0].id.clone())),
                second: Box::new(PaneNode::leaf(split.tab.id.clone())),
            },
            PaneNode::leaf(before.tabs[1].id.clone()),
        ],
    };
    assert_eq!(
        code(
            host.call::<Value>("host.room_set_layout", json!({"room_id":r1,"layout":mixed}))
                .unwrap_err()
        ),
        "invalid_layout_scope"
    );
    let left_id = &left["tab"]["id"];
    let att: TabAttachResult = host
        .call(
            "host.tab_attach",
            json!({"tab_id":left_id,"cols":80,"rows":24}),
        )
        .unwrap();
    assert_eq!(att.mode, ControlMode::Control);
    let mut watcher = sb.connect();
    let att: TabAttachResult = watcher
        .call(
            "host.tab_attach",
            json!({"tab_id":left_id,"cols":80,"rows":24,"want_control":false}),
        )
        .unwrap();
    assert_eq!(att.mode, ControlMode::Readonly);

    let remove = |host: &mut HostClient, path: &Path, force| {
        host.call::<Value>(
            "host.worktree_remove",
            json!({"room_id":r1,"repo_id":aid,"worktree_path":path,"force_level":force}),
        )
    };
    fs::write(ext.join("untracked"), "keep until explicitly forced").unwrap();
    assert!(
        remove(&mut host, &ext, 0)
            .unwrap_err()
            .message
            .contains("modified or untracked")
    );
    assert!(
        remove(&mut host, &api, 2)
            .unwrap_err()
            .message
            .contains("main working tree")
    );
    assert_eq!(
        code(remove(&mut host, &root, 2).unwrap_err()),
        "invalid_params"
    );
    assert_eq!(
        code(remove(&mut host, &ext, 3).unwrap_err()),
        "invalid_params"
    );
    assert_eq!(
        room(&mut host, r1).tabs[1].worktree_scope,
        before.tabs[1].worktree_scope
    );
    assert!(ext.join("untracked").is_file());
    let removed = remove(&mut host, &ext, 1).unwrap();
    assert_eq!(removed["git_removed"], true);
    assert_eq!(removed["catalog_saved"], true);
    assert_eq!(
        removed["reclassified_tabs"],
        json!([left_id, split.tab.id, other["tab"]["id"]])
    );
    assert!(!ext.exists());
    for (now, old) in [
        (room(&mut host, r1), before),
        (room(&mut host, r2), before_other),
    ] {
        assert_eq!(now.layout, old.layout);
        for (a, b) in now.tabs.iter().zip(&old.tabs) {
            assert_eq!(
                (&a.id, a.pty_id, a.run_generation),
                (&b.id, b.pty_id, b.run_generation)
            );
            assert!(a.worktree_scope.is_none());
        }
    }
    assert_eq!(
        value(
            &mut host,
            "host.tab_release_control",
            json!({"tab_id":left_id})
        )["released"],
        true
    );
    assert!(
        watcher
            .call::<Value>("host.tab_screen", json!({"tab_id":left_id}))
            .is_ok()
    );
    assert_eq!(
        code(
            host.call::<Value>(
                "host.tab_split",
                json!({"anchor_tab_id":left_id,
        "axis":"horizontal","executor":executor("exec cat"),"cols":80,"rows":24})
            )
            .unwrap_err()
        ),
        "invalid_params"
    );

    git(
        &api,
        &[
            "worktree",
            "lock",
            "--reason",
            "private lock note",
            "--",
            text(&added),
        ],
    );
    let list = value(
        &mut host,
        "host.worktree_list",
        json!({"room_id":r1,"repo_id":aid}),
    );
    assert!(
        inventory(&list["repos"][0]["status"])
            .iter()
            .any(|w| w.path == text(&added) && w.locked.as_deref() == Some("private lock note"))
    );
    for level in [0, 1] {
        let error = remove(&mut host, &added, level).unwrap_err();
        assert!(error.message.contains("locked working tree"));
        assert!(!error.message.contains("private lock note"));
    }
    assert_eq!(remove(&mut host, &added, 2).unwrap()["git_removed"], true);
    assert_eq!(
        git(&api, &["branch", "--list", "feature"]).trim(),
        "feature"
    );
    fs::create_dir(&added).unwrap();
    let reused = create(
        &mut host,
        &added,
        json!({"kind":"existing_branch","branch":"feature"}),
    )
    .unwrap();
    assert_eq!(reused["worktree"]["branch"], "feature");
}

#[test]
fn only_successful_inventory_reconciles_after_external_removal_or_partial_save() {
    let mut sb = HostSandbox::new("worktree-recovery");
    sb.start_host();
    let mut host = sb.connect();
    let root = sb.root.canonicalize().unwrap();
    let repo = root.join("repo");
    let ext = root.join("ext");
    let partial = root.join("partial");
    git_repo(&repo);
    for path in [&ext, &partial] {
        git(
            &repo,
            &["worktree", "add", "--detach", "--", text(path), "HEAD"],
        );
    }
    let r1 = create_room(&mut host, &repo).id;
    let r2 = create_room(&mut host, &repo).id;
    let id = auto_repo(&mut host, &r1);
    assert_eq!(auto_repo(&mut host, &r2), id);
    for room in [&r1, &r2] {
        for path in [&ext, &partial] {
            value(
                &mut host,
                "host.tab_create",
                scoped(room, &id, path, "exec cat"),
            );
        }
    }
    let catalog = sb.state.join("catalog.json");
    let backup = sb.state.join("backup.json");
    fs::rename(&catalog, &backup).unwrap();
    fs::create_dir(&catalog).unwrap();
    let removed = value(
        &mut host,
        "host.worktree_remove",
        json!({"room_id":r1,"repo_id":id,"worktree_path":partial}),
    );
    assert!(!partial.exists());
    assert_eq!(removed["git_removed"], true);
    assert_eq!(removed["catalog_saved"], false);
    assert!(removed["catalog_save_error"].as_str().is_some());
    assert_eq!(removed["reclassified_tabs"], json!([]));
    fs::remove_dir(&catalog).unwrap();
    fs::rename(&backup, &catalog).unwrap();
    git(&repo, &["worktree", "remove", "--", text(&ext)]);
    fs::rename(repo.join(".git"), repo.join("metadata-offline")).unwrap();
    let list = |host: &mut HostClient| value(host, "host.worktree_list", json!({"room_id":r1}));
    assert!(matches!(
        serde_json::from_value(list(&mut host)["repos"][0]["status"].clone()).unwrap(),
        RepoWorktreesStatus::Error {
            code: RepoWorktreesErrorCode::PathMissing,
            ..
        }
    ));
    for id in [&r1, &r2] {
        assert!(
            room(&mut host, id).tabs[1..]
                .iter()
                .all(|t| t.worktree_scope.is_some())
        );
    }
    fs::rename(repo.join("metadata-offline"), repo.join(".git")).unwrap();
    let inaccessible_entry = repo.join(".git/worktrees/incomplete-record");
    fs::create_dir_all(&inaccessible_entry).unwrap();
    assert!(matches!(
        serde_json::from_value(list(&mut host)["repos"][0]["status"].clone()).unwrap(),
        RepoWorktreesStatus::Error {
            code: RepoWorktreesErrorCode::GitCommandFailed,
            ..
        }
    ));
    assert!(
        room(&mut host, &r1).tabs[1..]
            .iter()
            .all(|tab| tab.worktree_scope.is_some())
    );
    fs::remove_dir(inaccessible_entry).unwrap();
    assert_eq!(inventory(&list(&mut host)["repos"][0]["status"]).len(), 1);
    for id in [&r1, &r2] {
        let tabs = room(&mut host, id).tabs;
        assert!(
            tabs.iter()
                .all(|t| t.worktree_scope.is_none() && t.pty_id.is_some() && t.run_generation == 1)
        );
    }
    assert!(!ext.exists() && !partial.exists());
}

#[test]
fn replacing_first_tab_and_closing_scoped_tabs_never_remove_git_worktrees() {
    let mut sb = HostSandbox::new("worktree-lifetime");
    sb.start_host();
    let mut host = sb.connect();
    let root = sb.root.canonicalize().unwrap();
    let repo = root.join("repo");
    let other = root.join("other");
    git_repo(&repo);
    git_repo(&other);
    let visible = create_room(&mut host, &repo);
    let r = &visible.id;
    let a = auto_repo(&mut host, r);
    let c = value(
        &mut host,
        "host.tab_create",
        scoped(r, &a, &repo, "exec true"),
    );
    let c = c["tab"]["id"].as_str().unwrap();
    eventually(|| {
        matches!(
            room(&mut host, r).tabs[1].runtime,
            TabRuntimeState::Exited { .. }
        )
        .then_some(())
    });
    assert_eq!(
        room(&mut host, r).tabs[1]
            .worktree_scope
            .as_ref()
            .unwrap()
            .repo_id,
        a
    );
    let close = |host: &mut HostClient, id: &str| {
        host.call::<TabCloseResult>("host.tab_close", json!({"tab_id":id}))
            .unwrap()
    };
    assert!(!close(&mut host, c).removed_room);
    let next = value(&mut host, "host.tab_create", json!({"room_id":r,"space_cwd":other,
        "executor":executor("exec cat"),"cols":80,"rows":24}));
    let linked = root.join("linked");
    git(&repo, &["worktree", "add", "--detach", "--", text(&linked), "HEAD"]);
    let d = value(&mut host, "host.tab_create", scoped(r, &a, &linked, "exec cat"));
    assert!(!close(&mut host, &visible.tabs[0].id).removed_room);
    let current = eventually(|| {
        let current = room(&mut host, r);
        (current.repos.len() == 1 && current.repos[0].label == "other").then_some(current)
    });
    assert_eq!(current.tabs[0].id, next["tab"]["id"]);
    assert!(current.tabs[1].worktree_scope.is_none());
    assert_eq!(json!(current.tabs[1].pty_id), d["tab"]["pty_id"]);
    assert_eq!(current.tabs[1].space_cwd.as_deref(), Some(text(&linked)));
    assert!(!close(&mut host, d["tab"]["id"].as_str().unwrap()).removed_room);
    assert!(close(&mut host, next["tab"]["id"].as_str().unwrap()).removed_room);
    assert!(linked.join(".git").exists());
    assert!(
        !host
            .catalog()
            .catalog
            .rooms
            .iter()
            .any(|room| &room.id == r)
    );
    assert!(repo.join(".git").exists() && other.join(".git").exists());
}
