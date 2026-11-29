use super::*;
use serde_json::json;

const V2: &[u8] = include_bytes!("../../tests/fixtures/catalog-v2-before-worktrees.json");
const REPO_ID: &str = "repo_0123456789abcdef";

fn scoped_catalog() -> Catalog {
    let mut catalog = Catalog::from_json_bytes(V2).unwrap();
    let room = &mut catalog.rooms[0];
    room.repos.push(AttachedRepoRecord {
        id: REPO_ID.into(),
        common_dir: r"\\?\C:\src\api\.git".into(),
        label: "api".into(),
    });
    for tab in &mut room.tabs {
        tab.worktree_scope = Some(WorktreeScope {
            repo_id: REPO_ID.into(),
            worktree_path: r"\\?\UNC\server\share\작업 tree".into(),
        });
    }
    catalog
}

fn legacy_catalog_round_trip(bytes: &[u8]) -> Vec<u8> {
    // Pre-worktree v2 records from ded80b3, including icon and plugin provenance.
    #[derive(Serialize, Deserialize)]
    struct LegacyTabRecord {
        id: TabId,
        run_generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_host_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_profile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        space_cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        title: String,
        #[serde(default)]
        executor: ExecutorSpec,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pty_id: Option<u32>,
        runtime: TabRuntimeState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_origin: Option<PluginTabOrigin>,
    }

    #[derive(Serialize, Deserialize)]
    struct LegacyRoomRecord {
        id: RoomId,
        kind: RoomKind,
        visibility: RoomVisibility,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        auto_name: String,
        tabs: Vec<LegacyTabRecord>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        layout: Option<RoomLayout>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<RoomIconMeta>,
    }

    #[derive(Serialize, Deserialize)]
    struct LegacyCatalog {
        schema_version: u32,
        host_id: String,
        rooms: Vec<LegacyRoomRecord>,
    }

    let legacy = serde_json::from_slice::<LegacyCatalog>(bytes).unwrap();
    serde_json::to_vec(&legacy).unwrap()
}

#[test]
fn old_and_new_catalogs_round_trip_with_only_scope_loss_on_downgrade() {
    let old = Catalog::from_json_bytes(V2).unwrap();
    assert_eq!(json!(old), serde_json::from_slice::<Value>(V2).unwrap());
    assert_eq!(
        old,
        Catalog::from_json_bytes(&legacy_catalog_round_trip(V2)).unwrap()
    );

    let scoped = scoped_catalog();
    let bytes = serde_json::to_vec(&scoped).unwrap();
    assert_eq!(scoped, Catalog::from_json_bytes(&bytes).unwrap());
    let saved = serde_json::from_slice::<Value>(&legacy_catalog_round_trip(&bytes)).unwrap();
    assert_eq!(saved, serde_json::from_slice::<Value>(V2).unwrap());
    assert_eq!(old, Catalog::from_json_bytes(&serde_json::to_vec(&saved).unwrap()).unwrap());
}

#[test]
fn catalog_validates_repo_records_and_registered_scope_identity() {
    let valid = scoped_catalog();
    assert!(valid.validate().is_ok());
    for id in [
        "repo_ABCDEf1234567890",
        "repo_123",
        "repo_0123456789abcdeg",
        "0123456789abcdef",
    ] {
        let mut cat = valid.clone();
        cat.rooms[0].repos[0].id = id.into();
        assert!(
            cat.validate()
                .unwrap_err()
                .contains("invalid or duplicate repo id")
        );
    }
    let mut cat = valid.clone();
    let mut other = cat.rooms[0].repos[0].clone();
    other.common_dir = "/src/web/.git".into();
    cat.rooms[0].repos.push(other);
    assert!(cat.validate().unwrap_err().contains("duplicate repo id"));
    cat.rooms[0].repos[1].id = "repo_0000000000000002".into();
    cat.rooms[0].repos[1].common_dir = cat.rooms[0].repos[0].common_dir.clone();
    assert!(cat.validate().unwrap_err().contains("duplicate common_dir"));

    let mut cat = valid.clone();
    for n in 1..MAX_REPOS_PER_ROOM {
        cat.rooms[0].repos.push(AttachedRepoRecord {
            id: format!("repo_{n:016x}"),
            common_dir: format!("/src/{n}/.git"),
            label: n.to_string(),
        });
    }
    assert!(cat.validate().is_ok());
    cat.rooms[0].repos.push(valid.rooms[0].repos[0].clone());
    assert!(cat.validate().unwrap_err().contains("repo limit"));

    let mut cat = valid.clone();
    let repo = cat.rooms[0].repos.pop().unwrap();
    assert!(
        cat.validate()
            .unwrap_err()
            .contains("invalid worktree scope")
    );
    cat.rooms[1].id = "rm_00000000000000000000000002".into();
    cat.rooms[1].kind = RoomKind::Standard;
    cat.rooms[1].visibility = RoomVisibility::Visible;
    cat.rooms[1].repos.push(repo);
    assert!(
        cat.validate()
            .unwrap_err()
            .contains("invalid worktree scope")
    );

    let mut cat = valid.clone();
    cat.rooms[1].repos = valid.rooms[0].repos.clone();
    assert!(cat.validate().unwrap_err().contains("background room"));
    cat.rooms[1].repos.clear();
    cat.rooms[1].tabs[0].worktree_scope = valid.rooms[0].tabs[0].worktree_scope.clone();
    assert!(cat.validate().unwrap_err().contains("background room"));
}

#[test]
fn validates_paths_without_using_the_clients_platform() {
    for path in [
        "/",
        "/src/한 글",
        "C:/repo",
        r"C:\repo",
        r"\\srv\share\repo",
        r"\\?\D:\repo",
        r"\\?\UNC\srv\share\repo",
    ] {
        assert!(is_absolute_host_path(path), "{path}");
    }
    for path in [
        "",
        "repo/.git",
        "C:",
        r"C:repo",
        r"\rooted-but-drive-relative",
        r"\\server",
        r"\\.\pipe\x",
        r"\\?\UNC\server",
        "/p\0ath",
    ] {
        let mut cat = scoped_catalog();
        let room = &mut cat.rooms[0];
        room.repos[0].common_dir = path.into();
        assert!(
            cat.validate()
                .unwrap_err()
                .contains("invalid or duplicate common_dir"),
            "{path:?}"
        );
        let room = &mut cat.rooms[0];
        room.repos[0].common_dir = "/src/api/.git".into();
        for tab in &mut room.tabs {
            tab.worktree_scope.as_mut().unwrap().worktree_path = path.into();
        }
        assert!(
            cat.validate()
                .unwrap_err()
                .contains("invalid worktree scope"),
            "{path:?}"
        );
    }
}

#[test]
fn pane_groups_allow_different_scopes_only_in_separate_groups() {
    let mut cat = scoped_catalog();
    let room = &mut cat.rooms[0];
    let layout = room.layout.take();
    let tab = &mut room.tabs[1];
    tab.worktree_scope.as_mut().unwrap().worktree_path = "/another/worktree".into();
    assert!(cat.validate().is_ok(), "standalone groups may differ");
    cat.rooms[0].layout = layout;
    assert_eq!(
        cat.validate().unwrap_err(),
        crate::rpc::error_code::INVALID_LAYOUT_SCOPE
    );
    cat.rooms[0].tabs[1].worktree_scope = None;
    assert_eq!(
        cat.validate().unwrap_err(),
        crate::rpc::error_code::INVALID_LAYOUT_SCOPE
    );
}

#[test]
fn worktree_inventory_and_partial_remove_wire_contract() {
    let report = json!({"repos": [
        {"repo_id": REPO_ID, "status": {"kind": "ok", "items": []}},
        {"repo_id": "repo_0000000000000000", "status": {
            "kind": "error", "code": "not_a_git_repo", "message": "not a Git repository"
        }}
    ]});
    let decoded: WorktreeListResult = serde_json::from_value(report.clone()).unwrap();
    assert!(
        matches!(&decoded.repos[0].status, RepoWorktreesStatus::Ok { items } if items.is_empty())
    );
    assert!(matches!(
        &decoded.repos[1].status,
        RepoWorktreesStatus::Error {
            code: RepoWorktreesErrorCode::NotAGitRepo,
            ..
        }
    ));
    assert_eq!(json!(decoded), report);
    for status in [
        json!({"kind":"ok"}),
        json!({"kind":"ok","items":[],"code":"git_command_failed"}),
        json!({"kind":"error","code":"git_command_failed","message":"failed","items":[]}),
    ] {
        assert!(serde_json::from_value::<RepoWorktreesStatus>(status).is_err());
    }
    let info = json!({"path":"/worktree", "is_main":false, "detached":true, "bare":false, "locked":"", "prunable":"gone"});
    assert_eq!(
        json!(serde_json::from_value::<WorktreeInfo>(info.clone()).unwrap()),
        info
    );
    let partial = json!({
        "removed_path":"/worktree", "git_removed":true, "catalog_saved":false,
        "catalog_save_error":"save failed", "reclassified_tabs":[], "repo_worktrees":report["repos"][0]
    });
    assert_eq!(
        json!(serde_json::from_value::<WorktreeRemoveResult>(partial.clone()).unwrap()),
        partial
    );
}

#[test]
fn worktree_create_and_remove_params_round_trip() {
    let room = "rm_00000000000000000000000001";
    for mode in [
        json!({"kind":"existing_branch", "branch":"main"}),
        json!({"kind":"new_branch", "branch":"feature"}),
        json!({"kind":"new_branch", "branch":"feature", "start_point":"main"}),
        json!({"kind":"detached", "target":"HEAD"}),
    ] {
        let create =
            json!({"room_id":room, "repo_id":REPO_ID, "path":"/작업 tree", "branch_mode":mode});
        assert_eq!(
            json!(serde_json::from_value::<WorktreeCreateParams>(create.clone()).unwrap()),
            create
        );
        let mut authenticated = create;
        assert!(
            serde_json::from_value::<SessionWorktreeCreateParams>(authenticated.clone()).is_err()
        );
        authenticated["session_token"] = json!("test-token");
        assert!(serde_json::from_value::<WorktreeCreateParams>(authenticated.clone()).is_err());
        assert_eq!(
            json!(
                serde_json::from_value::<SessionWorktreeCreateParams>(authenticated.clone())
                    .unwrap()
            ),
            authenticated
        );
    }
    let mut remove = json!({"room_id":room, "repo_id":REPO_ID, "worktree_path":"/작업 tree"});
    assert_eq!(
        serde_json::from_value::<WorktreeRemoveParams>(remove.clone())
            .unwrap()
            .force_level,
        0
    );
    for level in [0, 1, 2, 3, 256, -1] {
        remove["force_level"] = json!(level);
        let supported = (0..=2).contains(&level);
        assert_eq!(
            serde_json::from_value::<WorktreeRemoveParams>(remove.clone()).is_ok(),
            supported
        );
        let mut authenticated = remove.clone();
        authenticated["session_token"] = json!("test-token");
        assert_eq!(
            serde_json::from_value::<SessionWorktreeRemoveParams>(authenticated).is_ok(),
            supported
        );
    }
}

#[test]
fn scoped_create_params_are_additive_on_both_routes() {
    fn check<T: serde::de::DeserializeOwned + Serialize>(mut legacy: Value, scope: &Value) {
        let params: T = serde_json::from_value(legacy.clone()).unwrap();
        assert!(json!(params).get("worktree_scope").is_none());
        legacy["worktree_scope"] = scope.clone();
        let params: T = serde_json::from_value(legacy).unwrap();
        assert_eq!(&json!(params)["worktree_scope"], scope);
    }
    let scope = json!({"repo_id":REPO_ID,"worktree_path":"/worktree"});
    check::<TabCreateParams>(json!({"cols":80,"rows":24}), &scope);
    check::<SessionCreateParams>(json!({"session_token":"test-token"}), &scope);
}
