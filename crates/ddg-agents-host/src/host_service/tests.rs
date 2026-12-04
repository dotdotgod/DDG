use super::*;

#[path = "attachment_tests.rs"]
mod attachment_tests;
mod room_icons_tests;
mod resume_tests;
use ddg_agents_proto::frame::{HEADER_LEN, decode_header};
use ddg_agents_proto::rpc::{Request, Response};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

pub(super) const VISIBLE: &str = "rm_00000000000000000000000001";
pub(super) const BACKGROUND: &str = "rm_bg_test";
pub(crate) const PARENT: &str = "ses_00000000000000000000000001";
pub(super) const CHILD: &str = "ses_00000000000000000000000002";

pub(crate) struct Fixture {
    pub(crate) host: Arc<HostService>,
    pub(crate) peer: BufReader<UnixStream>,
    root: PathBuf,
}

impl Fixture {
    pub(crate) async fn new(catalog: Catalog) -> Self {
        let root = std::env::temp_dir().join(format!("u{}", &paths::random_hex()[4..16]));
        std::fs::create_dir(&root).unwrap();
        let paths = Paths {
            state_dir: root.clone(),
            run_dir: root.clone(),
            plugins_dir: root.join("plugins"),
            host_sock: root.join("host.sock"),
            terminal_sock: root.join("term.sock"),
            catalog_file: root.join("catalog.json"),
            lock_file: root.join("lock"),
        };
        let listener = UnixListener::bind(&paths.terminal_sock).unwrap();
        let connect = TermConn::connect(&paths, "test-host");
        let handshake = async {
            // ensure_terminal_server probes with a disposable connection before the hello.
            let _probe = listener.accept().await.unwrap();
            let (peer, _) = listener.accept().await.unwrap();
            let mut peer = BufReader::new(peer);
            let mut line = String::new();
            peer.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req.method, "hello");
            let hello = Response::ok(
                req.id,
                json!(HelloResult {
                    protocol_version: PROTOCOL_VERSION,
                    server_id: "test".into(),
                    boot_generation: 1,
                    conn_id: 1,
                    features: Vec::new(),
                    app_version: None,
                    platform: None,
                    holder_protocol_version: None,
                    holder_instance: None,
                    active_pty_count: None,
                }),
            );
            peer.get_mut()
                .write_all(format!("{}\n", json!(hello)).as_bytes())
                .await
                .unwrap();
            peer
        };
        let (term, peer) = tokio::join!(connect, handshake);
        let audit_path = root.join("host.log");
        File::create(&audit_path)
            .unwrap()
            .set_permissions(Permissions::from_mode(0o644))
            .unwrap();
        let host = Arc::new(HostService {
            resume_adapters: Default::default(),
            recovery_slots: Semaphore::new(2),
            recovery_batch: Arc::new(Semaphore::new(1)),
            audit: Mutex::new(open_audit(&audit_path).unwrap()),
            host_id: "test".into(),
            attachments: Default::default(),
            paths,
            plugins: PluginHost::empty(),
            relay: Relay::default(),
            state: Mutex::new(HostState {
                persisted_icon_refs: room_icons::refs(&catalog),
                catalog,
                catalog_save_pending: false,
                activities: HashMap::new(),
                seq: 0,
                reset_notice: None,
                subs: vec![],
                clients: vec![],
                tokens: TokenStore::default(),
                resume: crate::resume_store::ResumeStore::load(&root.join("agent_resume.json"), "test").unwrap(),
                recovery: crate::resume_policy::RecoveryState::new("test"),
                ops: Operations::default(),
                term: term.unwrap(),
            }),
            next_conn_id: AtomicU64::new(1),
            stop: Notify::new(),
            reload_gate: Arc::new(RwLock::new(())),
            worktrees: tokio::sync::Mutex::new(()),
            icon_ops: Arc::new(Semaphore::new(8)),
            icon_writes: Arc::new(Semaphore::new(2)),
            icon_blob_stage: Arc::new(tokio::sync::Mutex::new(())),
        });
        host.attachments.initialize(&host.paths.state_dir);
        HostService::restore_activities(&mut host.lock(), &[]);
        Self { host, peer, root }
    }

    pub(crate) async fn expect(&mut self, method: &str) -> Request {
        let mut header = [0; HEADER_LEN];
        tokio::time::timeout(Duration::from_secs(2), self.peer.read_exact(&mut header))
            .await
            .unwrap()
            .unwrap();
        let (channel, kind, len) = decode_header(&header).unwrap();
        assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
        let mut payload = vec![0; len];
        self.peer.read_exact(&mut payload).await.unwrap();
        let req: Request = serde_json::from_slice(&payload).unwrap();
        assert_eq!(req.method, method);
        req
    }

    pub(crate) async fn reply(&mut self, req: Request, value: Value) {
        self.respond(Response::ok(req.id, value)).await;
    }

    pub(crate) async fn respond(&mut self, response: Response) {
        let reply = serde_json::to_vec(&response).unwrap();
        self.peer
            .get_mut()
            .write_all(&encode_frame(CONTROL_CHANNEL, FrameKind::Data, &reply).unwrap())
            .await
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[tokio::test]
async fn relay_rejects_operator_only_methods() {
    let f = Fixture::new(fixture_catalog()).await;
    let (tx, mut outgoing) = mpsc::unbounded_channel();
    let wire = f.host.relay.attach(1, 2, tx, true, || false).unwrap();
    let (ready, go) = tokio::sync::oneshot::channel();
    let relay = tokio::spawn(wire.run(f.host.clone(), 1, go));
    ready.send(()).unwrap();
    for method in ["host.agent_presets_detect", "host.room_update", "host.room_icon_get",
        "host.tab_close_with_children",
        "host.attachment_stage_begin", "host.attachment_stage_chunk",
        "host.attachment_stage_commit", "host.attachment_stage_abort",
        "host.session_bind_agent", "host.session_unbind_agent", "host.tab_resume",
        "host.tab_set_resume_excluded", "host.recovery_snapshot", "host.recovery_start",
        "host.recovery_cancel", "host.resume_policy_get", "host.resume_policy_set"] {
        assert!(!crate::hub::allowed(method));
        let req = RelayFrame::Request {
            envelope: RelayEnvelope {
                hop: 1,
                request_id: method.into(),
                method: method.into(),
                params: json!({"from_session_id": CHILD}),
                from_host_id: "hub".into(),
            },
        };
        let mut payload = serde_json::to_vec(&req).unwrap();
        payload.push(b'\n');
        assert!(f.host.relay.feed(1, Frame::data(2, payload)).is_none());
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(1), outgoing.recv())
                .await
                .unwrap()
                .unwrap();
            let (channel, kind, _) = decode_header(frame[..HEADER_LEN].try_into().unwrap()).unwrap();
            assert_eq!(channel, 2);
            if kind == FrameKind::Credit {
                continue;
            }
            assert_eq!(kind, FrameKind::Data);
            let reply: RelayFrame = serde_json::from_slice(&frame[HEADER_LEN..]).unwrap();
            assert!(matches!(reply, RelayFrame::Error { request_id, error }
                if request_id == method && error.data.kind == ErrorKind::PermissionDenied));
            break;
        }
    }
    f.host.relay.detach(1, None);
    relay.await.unwrap();
}

#[tokio::test]
async fn ut_host_02_plugin_reverse_calls_cannot_detect_presets() {
    let f = Fixture::new(fixture_catalog()).await;
    let manual = f.root.join("manual");
    let dir = manual.join("boundary");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        json!({
            "name": "boundary", "version": "1", "command": ["sh", "probe.sh"],
            "capabilities": ["host_read", "host_write", "pty_observe", "pty_control"],
            "timeout_ms": 1500,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(dir.join("probe.sh"), r#"
IFS= read -r hello || exit 1
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"name":"boundary","version":"1","methods":[{"name":"ext.boundary.check"}]}}'
IFS= read -r check || exit 1
for method in host.agent_presets_detect pty.probe_bins; do
    printf '{"jsonrpc":"2.0","id":9,"method":"%s","params":{}}\n' "$method"
    IFS= read -r reply || exit 1
    case "$reply" in
        *'"code":-32008'*) ;;
        *) printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":false}'; exit ;;
    esac
done
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":true}'
"#).unwrap();
    let plugins = &f.host.plugins;
    let host = Arc::downgrade(&f.host);
    plugins.load_dir(&manual, host.clone()).await;
    let approved = plugins.trust_prepare(&manual, "boundary").unwrap();
    plugins.trust_commit(
        ddg_agents_proto::plugin::admin::TrustCommitParams {
            stage_id: approved.stage_id,
            expected_tree_sha256: approved.package_tree_sha256,
            expected_old_state: approved.old_state,
        },
        host,
    ).await.unwrap();
    assert_eq!(
        f.host
            .plugins
            .call_ext("ext.boundary.check", json!({}))
            .await
            .unwrap(),
        json!(true)
    );
}

pub(crate) fn fixture_catalog() -> Catalog {
    let mut catalog = Catalog::empty("test");
    let mut visible = standard_room(VISIBLE.to_owned(), None, None);
    visible.tabs.push(running_tab(PARENT, 10, None));
    let mut hidden = CreateTarget::Background(BACKGROUND.to_owned())
        .new_room(None)
        .unwrap();
    hidden
        .tabs
        .push(running_tab(CHILD, 11, Some(PARENT.into())));
    catalog.rooms = vec![visible, hidden];
    catalog
}

#[tokio::test]
async fn worktree_bridge_rejects_a_valid_plugin_origin_pty_token() {
    let mut catalog = fixture_catalog();
    catalog.rooms[1].tabs[0].plugin_origin = Some(PluginTabOrigin::ReverseRpc {
        plugin_name: "test".into(),
        source_digest: "a".repeat(64),
    });
    let f = Fixture::new(catalog).await;
    let (agent, plugin) = {
        let mut st = f.host.lock();
        (
            st.tokens.issue(PARENT, 1).unwrap(),
            st.tokens.issue(CHILD, 1).unwrap(),
        )
    };
    let mut p = json!({"room_id": VISIBLE, "session_token": plugin});
    assert_eq!(f.host.authenticate_local(&p).unwrap().session_id, CHILD);
    for method in [
        "host.session_room_attach_repo",
        "host.session_room_detach_repo",
        "host.session_worktree_list",
        "host.session_worktree_create",
        "host.session_worktree_remove",
    ] {
        assert_eq!(
            f.host.session_rpc(method, p.clone()).await.unwrap_err().data.kind,
            ErrorKind::PermissionDenied,
            "{method}"
        );
    }
    p["worktree_scope"] = json!({"repo_id":"repo_0000000000000000","worktree_path":"/tmp"});
    assert_eq!(
        f.host.session_rpc("host.session_create", p).await.unwrap_err().data.kind,
        ErrorKind::PermissionDenied,
    );
    let list = f.host.session_rpc(
        "host.session_worktree_list",
        json!({"room_id": VISIBLE, "session_token": agent}),
    ).await.unwrap();
    assert_eq!(list, json!({"repos": []}));
}

fn running_tab(id: &str, pty_id: u32, parent: Option<String>) -> TabRecord {
    TabRecord {
        resume: None,
        worktree_scope: None,
        id: id.into(),
        pty_id: Some(pty_id),
        runtime: TabRuntimeState::Running {
            pty_id,
            pid: pty_id + 100,
        },
        run_generation: 1,
        agent_profile: None,
        parent_session_id: parent,
        parent_host_id: None,
        plugin_origin: None,
        space_cwd: None,
        last_cwd: None,
        name: None,
        title: String::new(),
        executor: ExecutorSpec::DefaultShell,
    }
}

const SECOND: &str = "ses_00000000000000000000000003";
const GRANDCHILD: &str = "ses_00000000000000000000000004";
const UNRELATED: &str = "ses_00000000000000000000000005";
const VISIBLE_CHILD: &str = "ses_00000000000000000000000006";
const REMOTE: &str = "ses_00000000000000000000000007";
const OVERLAY: &str = "ses_00000000000000000000000008";
const PROMOTED: &str = "ses_00000000000000000000000009";
const NEW_CHILD: &str = "ses_00000000000000000000000010";
const DEPARTED: &str = "ses_00000000000000000000000011";
const FAILED: &str = "ses_00000000000000000000000012";
const OTHER: &str = "ses_00000000000000000000000013";
const GRANDPARENT: &str = "ses_00000000000000000000000014";

fn approved(tab_id: &str) -> CloseTargetRef {
    CloseTargetRef {
        tab_id: tab_id.into(),
        run_generation: 1,
    }
}

fn close_batch(children: &[&str]) -> TabCloseWithChildrenParams {
    TabCloseWithChildrenParams {
        host_id: "test".into(),
        request_id: "approved-batch".into(),
        parent: approved(PARENT),
        children: children.iter().map(|id| approved(id)).collect(),
    }
}

fn start_batch(
    f: &Fixture,
    params: TabCloseWithChildrenParams,
) -> tokio::task::JoinHandle<Result<TabCloseWithChildrenResult, RpcError>> {
    let host = f.host.clone();
    tokio::spawn(async move { host.tab_close_with_children(params).await })
}

fn promote(id: &str) -> TabMoveParams {
    TabMoveParams {
        tab_id: id.into(),
        target: SessionMoveTarget::NewRoom { name: None },
    }
}

fn restart_params(id: &str) -> TabRestartParams {
    TabRestartParams {
        tab_id: id.into(),
        cols: 80,
        rows: 24,
        default_size: false,
    }
}

fn natural_exit(id: &str, pty_id: u32) -> PtyEvent {
    PtyEvent::Exited {
        pty_id,
        session_id: id.into(),
        run_generation: 1,
        exit_code: Some(7),
        signal: None,
    }
}

#[tokio::test]
async fn parent_close_validation_does_not_consume_id_or_reserve() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let valid = close_batch(&[CHILD]);
    let invalid = [
        (
            TabCloseWithChildrenParams {
                request_id: "  ".into(),
                ..valid.clone()
            },
            ErrorKind::InvalidParams,
        ),
        (
            TabCloseWithChildrenParams {
                request_id: "é".repeat(129),
                ..valid.clone()
            },
            ErrorKind::InvalidParams,
        ),
        (
            TabCloseWithChildrenParams {
                host_id: "wrong".into(),
                ..valid.clone()
            },
            ErrorKind::Conflict,
        ),
        (
            TabCloseWithChildrenParams {
                parent: CloseTargetRef {
                    run_generation: 0,
                    ..valid.parent.clone()
                },
                ..valid.clone()
            },
            ErrorKind::InvalidParams,
        ),
        (
            TabCloseWithChildrenParams {
                children: vec![approved(CHILD); MAX_CLOSE_CHILDREN + 1],
                ..valid.clone()
            },
            ErrorKind::InvalidParams,
        ),
        (
            TabCloseWithChildrenParams {
                children: vec![CloseTargetRef {
                    run_generation: 0,
                    ..approved(CHILD)
                }],
                ..valid.clone()
            },
            ErrorKind::InvalidParams,
        ),
        (close_batch(&[PARENT]), ErrorKind::InvalidParams),
        (close_batch(&[CHILD, CHILD]), ErrorKind::InvalidParams),
    ];
    for (params, kind) in invalid {
        assert_eq!(
            f.host
                .tab_close_with_children(params)
                .await
                .unwrap_err()
                .data
                .kind,
            kind
        );
    }
    {
        let st = f.host.lock();
        assert!(st.ops.close_batch_requests.is_empty());
        assert!(st.ops.in_flight_closes.is_empty());
    }
    let parent_only = close_batch(&[]);
    let task = start_batch(&f, parent_only);
    let parent = f.expect("pty.kill").await;
    assert_eq!(parent.params["pty_id"], 10);
    f.reply(parent, json!({})).await;
    assert_eq!(
        task.await.unwrap().unwrap(),
        TabCloseWithChildrenResult {
            removed_room: true,
            children: vec![]
        }
    );
    assert!(f.host.lookup_tab_any(CHILD).is_ok());
}

#[tokio::test]
async fn parent_close_targets_frozen_direct_hidden_runs_and_replays_exact_body() {
    let mut catalog = fixture_catalog();
    let mut remote = running_tab(REMOTE, 16, Some(PARENT.into()));
    remote.parent_host_id = Some("other-host".into());
    let mut overlay = running_tab(OVERLAY, 17, Some(PARENT.into()));
    overlay.plugin_origin = Some(PluginTabOrigin::ActionTui {
        plugin_name: "test".into(),
        action_id: "action".into(),
        mode: PluginTuiMode::Overlay,
        source_digest: "a".repeat(64),
        scope_room_id: None,
        scope_tab_id: None,
    });
    catalog.rooms[0]
        .tabs
        .push(running_tab(VISIBLE_CHILD, 15, Some(PARENT.into())));
    catalog.rooms[1].tabs.extend([
        running_tab(SECOND, 12, Some(PARENT.into())),
        running_tab(GRANDCHILD, 13, Some(CHILD.into())),
        running_tab(UNRELATED, 14, None),
        remote,
        overlay,
        running_tab(PROMOTED, 18, Some(PARENT.into())),
    ]);
    let mut f = Fixture::new(catalog).await;
    let params = close_batch(&[
        SECOND,
        GRANDCHILD,
        UNRELATED,
        VISIBLE_CHILD,
        REMOTE,
        OVERLAY,
        PROMOTED,
        CHILD,
    ]);
    f.host.tab_move(promote(PROMOTED)).unwrap();
    f.host.lock().catalog.rooms[1]
        .tabs
        .push(running_tab(NEW_CHILD, 19, Some(PARENT.into())));
    let task = start_batch(&f, params.clone());
    let parent = f.expect("pty.kill").await;
    assert_eq!(parent.params["pty_id"], 10);
    assert_eq!(
        f.host
            .tab_close_with_children(params.clone())
            .await
            .unwrap_err()
            .message,
        "idempotent request is already in flight"
    );
    let mut reordered = params.clone();
    reordered.children.swap(0, 1);
    assert_eq!(
        f.host
            .tab_close_with_children(reordered.clone())
            .await
            .unwrap_err()
            .message,
        "request_id already used with different parameters"
    );
    for id in [PARENT, CHILD, SECOND] {
        assert_eq!(
            f.host.tab_move(promote(id)).unwrap_err().message,
            "session lifecycle operation in flight"
        );
        assert_eq!(
            f.host
                .tab_restart_with_visibility(restart_params(id), false)
                .await
                .unwrap_err()
                .message,
            "session lifecycle operation in flight"
        );
    }
    f.reply(parent, json!({})).await;
    for id in [12, 11] {
        let child = f.expect("pty.kill").await;
        assert_eq!(child.params["pty_id"], id);
        f.reply(child, json!({})).await;
    }
    let result = task.await.unwrap().unwrap();
    use ChildCloseSkipReason::*;
    assert_eq!(
        result
            .children
            .iter()
            .map(|c| c.skip_reason)
            .collect::<Vec<_>>(),
        [
            None,
            Some(NotEligible),
            Some(NotEligible),
            Some(Promoted),
            Some(NotEligible),
            Some(NotEligible),
            Some(Promoted),
            None
        ]
    );
    assert_eq!(result.children[0].status, ChildCloseStatus::Ended);
    assert_eq!(result.children[7].status, ChildCloseStatus::Ended);
    assert_eq!(
        f.host.tab_close_with_children(params).await.unwrap(),
        result
    );
    assert_eq!(
        f.host
            .tab_close_with_children(reordered)
            .await
            .unwrap_err()
            .message,
        "request_id already used with different parameters"
    );
    for id in [
        GRANDCHILD,
        UNRELATED,
        VISIBLE_CHILD,
        REMOTE,
        OVERLAY,
        PROMOTED,
        NEW_CHILD,
    ] {
        assert!(f.host.lookup_tab_any(id).is_ok(), "{id}");
    }
    for id in [PARENT, CHILD, SECOND] {
        assert!(f.host.lookup_tab_any(id).is_err(), "{id}");
    }
}

#[tokio::test]
async fn parent_close_skips_an_earlier_restart_and_natural_exit() {
    let mut catalog = fixture_catalog();
    catalog.rooms[1]
        .tabs
        .push(running_tab(DEPARTED, 12, Some(PARENT.into())));
    let mut f = Fixture::new(catalog).await;
    let params = close_batch(&[CHILD, DEPARTED]);
    let host = f.host.clone();
    let restart = tokio::spawn(async move {
        host.tab_restart_with_visibility(restart_params(CHILD), false)
            .await
    });
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 11);
    f.reply(kill, json!({})).await;
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": 13, "pid": 113})).await;
    assert_eq!(restart.await.unwrap().unwrap().tab.run_generation, 2);
    let host = f.host.clone();
    let term = host.term().unwrap();
    let exit = tokio::spawn(async move {
        let note = Notification::new("pty.event", json!({"event": natural_exit(DEPARTED, 12)}));
        host.handle_pty_event_line(&term, &serde_json::to_vec(&note).unwrap())
            .await;
    });
    let notice = f.expect("session.send").await;
    f.reply(notice, json!({})).await;
    exit.await.unwrap();
    let task = start_batch(&f, params);
    let parent = f.expect("pty.kill").await;
    assert_eq!(parent.params["pty_id"], 10);
    f.reply(parent, json!({})).await;
    let outcomes = task.await.unwrap().unwrap().children;
    assert_eq!(
        outcomes
            .iter()
            .map(|c| (c.status, c.skip_reason))
            .collect::<Vec<_>>(),
        [
            (
                ChildCloseStatus::Skipped,
                Some(ChildCloseSkipReason::GenerationChanged)
            ),
            (
                ChildCloseStatus::Skipped,
                Some(ChildCloseSkipReason::AlreadyEnded)
            ),
        ]
    );
    assert_eq!(f.host.lookup_tab_any(CHILD).unwrap().run_generation, 2);
}

#[tokio::test]
async fn parent_close_does_not_touch_children_if_parent_restarted_or_exited() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let params = close_batch(&[CHILD]);
    let host = f.host.clone();
    let restart = tokio::spawn(async move {
        host.tab_restart_with_visibility(restart_params(PARENT), false)
            .await
    });
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 10);
    assert_eq!(
        f.host
            .tab_close_with_children(params.clone())
            .await
            .unwrap_err()
            .message,
        "session lifecycle operation in flight"
    );
    f.reply(kill, json!({})).await;
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": 13, "pid": 113})).await;
    assert_eq!(restart.await.unwrap().unwrap().tab.run_generation, 2);
    let err = f
        .host
        .tab_close_with_children(params.clone())
        .await
        .unwrap_err();
    assert_eq!(err.data.code.as_deref(), Some("generation_mismatch"));
    let mut event = natural_exit(PARENT, 13);
    if let PtyEvent::Exited { run_generation, .. } = &mut event {
        *run_generation = 2;
    }
    f.event(event).await;
    let mut current = params;
    current.parent.run_generation = 2;
    assert_eq!(
        f.host
            .tab_close_with_children(current)
            .await
            .unwrap_err()
            .message,
        "parent session is no longer running"
    );
    assert!(f.host.lookup_tab_any(CHILD).is_ok());
    assert!(f.host.lock().ops.close_batch_requests.is_empty());
    assert!(f.host.lock().ops.in_flight_closes.is_empty());
}

#[tokio::test]
async fn parent_close_hidden_parent_and_partial_child_failure_continue_in_order() {
    let mut catalog = fixture_catalog();
    let parent = catalog.rooms[0].tabs.pop().unwrap();
    catalog.rooms[1]
        .tabs
        .extend([parent, running_tab(FAILED, 12, Some(PARENT.into()))]);
    let mut f = Fixture::new(catalog).await;
    let task = start_batch(&f, close_batch(&[FAILED, CHILD]));
    let parent = f.expect("pty.kill").await;
    assert_eq!(parent.params["pty_id"], 10);
    f.reply(parent, json!({})).await;
    let failed = f.expect("pty.kill").await;
    assert_eq!(failed.params["pty_id"], 12);
    let token = f.host.lock().tokens.issue(FAILED, 1).unwrap();
    f.event(natural_exit(FAILED, 12)).await;
    f.respond(Response::err(failed.id, internal("kill refused")))
        .await;
    let child = f.expect("pty.kill").await;
    assert_eq!(child.params["pty_id"], 11);
    f.reply(child, json!({})).await;
    assert_eq!(
        json!(task.await.unwrap().unwrap()),
        json!({"removed_room": false, "children": [
            {"tab_id": FAILED, "run_generation": 1, "status": "failed", "error": "kill refused"},
            {"tab_id": CHILD, "run_generation": 1, "status": "ended"},
        ]})
    );
    assert!(f.host.lookup_tab_any(FAILED).is_err());
    assert!(f.host.lock().tokens.verify(&token).is_err());
    assert!(f.host.lock().ops.deferred_exits.is_empty());
}

#[tokio::test]
async fn parent_close_deferred_child_exit_survives_parent_success_failure_or_cancellation() {
    for action in ["success", "failure", "cancel"] {
        let mut catalog = fixture_catalog();
        catalog.rooms[1]
            .tabs
            .push(running_tab(OTHER, 12, Some(PARENT.into())));
        let mut f = Fixture::new(catalog).await;
        let token = f.host.lock().tokens.issue(CHILD, 1).unwrap();
        let params = close_batch(&[CHILD, OTHER]);
        let task = start_batch(&f, params.clone());
        let parent = f.expect("pty.kill").await;
        assert_eq!(parent.params["pty_id"], 10);
        f.event(natural_exit(CHILD, 11)).await;
        assert!(f.host.lookup_tab_any(CHILD).is_ok());
        match action {
            "success" => {
                f.reply(parent, json!({})).await;
                let other = f.expect("pty.kill").await;
                assert_eq!(other.params["pty_id"], 12);
                f.reply(other, json!({})).await;
                let result = task.await.unwrap().unwrap();
                assert_eq!(result.children[0].status, ChildCloseStatus::Skipped);
                assert_eq!(
                    result.children[0].skip_reason,
                    Some(ChildCloseSkipReason::AlreadyEnded)
                );
                assert_eq!(result.children[1].status, ChildCloseStatus::Ended);
            }
            "failure" | "cancel" => {
                let task = if action == "cancel" {
                    task.abort();
                    assert!(task.await.unwrap_err().is_cancelled());
                    None
                } else {
                    f.respond(Response::err(parent.id, internal("parent kill refused")))
                        .await;
                    Some(task)
                };
                let notice = f.expect("session.send").await;
                assert_eq!(notice.params["to_session_id"], PARENT);
                assert_eq!(
                    f.host.tab_move(promote(CHILD)).unwrap_err().message,
                    "session lifecycle operation in flight"
                );
                f.reply(notice, json!({})).await;
                if let Some(task) = task {
                    assert_eq!(
                        task.await.unwrap().unwrap_err().message,
                        "parent kill refused"
                    );
                } else {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while f.host.lock().ops.in_flight_closes.contains(CHILD) {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                }
                assert!(
                    f.host
                        .tab_close_with_children(params)
                        .await
                        .unwrap_err()
                        .message
                        .starts_with("previous request outcome uncertain: ")
                );
                f.host.tab_move(promote(OTHER)).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(f.host.lookup_tab_any(CHILD).is_err());
        assert!(f.host.lock().tokens.verify(&token).is_err());
        let st = f.host.lock();
        assert!(st.ops.in_flight_closes.is_empty());
        assert!(st.ops.deferred_exits.is_empty());
    }
}

#[tokio::test]
async fn parent_close_does_not_send_a_saved_pty_id_to_replacement_core() {
    let mut catalog = fixture_catalog();
    let mut parent = catalog.rooms[0].tabs.pop().unwrap();
    parent.parent_session_id = Some(GRANDPARENT.into());
    catalog.rooms[1].tabs.push(parent);
    catalog.rooms[0]
        .tabs
        .push(running_tab(GRANDPARENT, 12, None));
    let mut f = Fixture::new(catalog).await;
    let mut replacement = Fixture::new(fixture_catalog()).await;
    let task = start_batch(&f, close_batch(&[CHILD]));
    let parent = f.expect("pty.kill").await;
    assert_eq!(parent.params["pty_id"], 10);
    f.reply(parent, json!({})).await;
    // Disconnect during the parent's exit notice, after kill and before child I/O.
    let notice = f.expect("session.send").await;
    assert_eq!(notice.params["to_session_id"], GRANDPARENT);
    let old_term = f.host.term().unwrap();
    let new_term = replacement.host.term().unwrap();
    {
        let mut st = f.host.lock();
        old_term.close();
        st.term = new_term;
    }
    let result = task.await.unwrap().unwrap();
    assert_eq!(result.children[0].status, ChildCloseStatus::Failed);
    assert_eq!(
        result.children[0].error.as_deref(),
        Some("terminal connection closed")
    );
    assert!(f.host.lookup_tab_any(PARENT).is_err());
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(20), replacement.peer.read(&mut byte))
            .await
            .is_err()
    );
    assert!(f.host.lookup_tab_any(CHILD).is_ok());
}

fn tab_create(key: &str) -> TabCreateParams {
    TabCreateParams {
        worktree_scope: None,
        source_tab_id: None,
        default_home_cwd: false,
        default_size: false,
        agent_profile: None,
        request_id: Some(key.into()),
        room_id: Some(VISIBLE.into()),
        background: false,
        space_cwd: None,
        name: None,
        title: None,
        executor: ExecutorSpec::DefaultShell,
        cols: 80,
        rows: 24,
    }
}

#[tokio::test]
async fn tab_create_from_plugin_source_inherits_context_or_host_home() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let internal = f.root.join("package");
    let context = f.root.join("context");
    for dir in [&internal, &context] {
        std::fs::create_dir(dir).unwrap();
    }
    let internal = internal.to_str().unwrap();
    let context = context.to_str().unwrap();
    let home = resolve_host_home_dir().unwrap();

    for (key, launch_cwd, expected) in [
        ("plugin-context", Some(context), context),
        ("plugin-home", None, home.as_str()),
    ] {
        {
            let mut st = f.host.lock();
            let source = &mut st.catalog.rooms[0].tabs[0];
            source.pty_id = None;
            source.runtime = TabRuntimeState::StoppedAfterReboot;
            source.plugin_origin = Some(PluginTabOrigin::ReverseRpc {
                plugin_name: "fixture".into(),
                source_digest: "fixture".into(),
            });
            source.space_cwd = launch_cwd.map(str::to_owned);
            source.last_cwd = Some(internal.into());
        }
        let host = f.host.clone();
        let created = tokio::spawn(async move {
            host.tab_create(TabCreateParams {
                source_tab_id: Some(PARENT.into()),
                default_home_cwd: true,
                ..tab_create(key)
            })
            .await
            .unwrap()
        });
        let spawn = f.expect("pty.spawn").await;
        assert_ne!(spawn.params["cwd"], internal);
        assert_eq!(spawn.params["cwd"], expected);
        let pty_id = if launch_cwd.is_some() { 12 } else { 13 };
        f.reply(spawn, json!({"pty_id": pty_id, "pid": 100 + pty_id})).await;
        assert_eq!(created.await.unwrap().tab.space_cwd.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn inflight_keys_and_tab_limits_hold_until_failed_commit_is_compensated() {
    let mut catalog = fixture_catalog();
    for _ in 1..MAX_TABS_PER_ROOM - 1 {
        catalog.rooms[0]
            .tabs
            .push(new_tab(None, ExecutorSpec::DefaultShell, None, None, None).unwrap());
    }
    let mut f = Fixture::new(catalog).await;
    std::fs::create_dir(&f.host.paths.catalog_file).unwrap();
    let host = f.host.clone();
    let attempt = tokio::spawn(async move {
        let mut params = tab_create("same");
        params.name = Some("uncommitted name".into());
        host.tab_create(params).await
    });
    let spawn = f.expect("pty.spawn").await;
    let failed_token = spawn.params["env"]["DDG_SESSION_TOKEN"].clone();
    let retry = tokio::time::timeout(
        Duration::from_secs(1),
        f.host.tab_create(tab_create("same")),
    )
    .await
    .expect("in-flight idempotency must not block")
    .unwrap_err();
    assert_eq!(retry.data.kind, ErrorKind::Conflict);
    let another = f.host.tab_create(tab_create("another")).await.unwrap_err();
    assert_eq!(another.data.code.as_deref(), Some("room_tab_limit"));
    let promote = f.host.session_move(
        CHILD,
        SessionMoveTarget::ExistingRoom {
            room_id: VISIBLE.into(),
        },
    );
    assert_eq!(
        promote.unwrap_err().data.code.as_deref(),
        Some("room_tab_limit")
    );
    f.reply(
        spawn,
        json!(PtySpawnResult {
            pty_id: 23,
            pid: 123
        }),
    )
    .await;
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 23);
    let revoked = f
        .host
        .authenticate_local(&json!({"session_token":failed_token}))
        .unwrap_err();
    assert_eq!(revoked.data.code.as_deref(), Some("token_revoked"));
    assert_eq!(
        f.host.lock().catalog.rooms[0].tabs.len(),
        MAX_TABS_PER_ROOM - 1
    );
    f.reply(
        kill,
        json!(PtyKillResult {
            exit_code: None,
            signal: Some(15)
        }),
    )
    .await;
    assert_eq!(
        attempt.await.unwrap().unwrap_err().data.kind,
        ErrorKind::Internal
    );

    std::fs::remove_dir(&f.host.paths.catalog_file).unwrap();
    let host = f.host.clone();
    let retry = tokio::spawn(async move { host.tab_create(tab_create("same")).await });
    let spawn = f.expect("pty.spawn").await;
    f.reply(
        spawn,
        json!(PtySpawnResult {
            pty_id: 24,
            pid: 124
        }),
    )
    .await;
    let tab = retry.await.unwrap().unwrap().tab;
    assert_eq!(tab.pty_id, Some(24));
    assert_eq!(tab.name, None);
    assert!(f.host.lock().ops.in_flight_creates.is_empty());
    let promote = f.host.session_move(
        CHILD,
        SessionMoveTarget::ExistingRoom {
            room_id: VISIBLE.into(),
        },
    );
    assert_eq!(
        promote.unwrap_err().data.code.as_deref(),
        Some("room_tab_limit")
    );
    let st = f.host.lock();
    assert_eq!(st.catalog.rooms[0].tabs.len(), MAX_TABS_PER_ROOM);
    assert_eq!(st.catalog.rooms[1].tabs[0].id, CHILD);
}

#[tokio::test]
async fn ambiguous_spawn_failure_is_compensated_by_session_and_generation() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    let attempt = tokio::spawn(async move { host.tab_create(tab_create("retry")).await });
    let spawn = f.expect("pty.spawn").await;
    let session = spawn.params["session_id"].clone();
    let fail = RpcError::new(ErrorKind::Unavailable, "spawn outcome unknown", None);
    f.respond(Response::err(spawn.id, fail.clone())).await;
    let list = f.expect("pty.list").await;
    let live = json!({"pty_id": 42, "session_id": session, "run_generation": 1, "pid": 142, "cols": 80, "rows": 24});
    let unrelated = json!({"pty_id": 43, "session_id": session, "run_generation": 2, "pid": 143, "cols": 80, "rows": 24});
    f.reply(list, json!({"ptys": [unrelated, live]})).await;
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 42);
    f.reply(kill, json!({"signal": 15})).await;
    assert_eq!(attempt.await.unwrap().unwrap_err(), fail);
    let st = f.host.lock();
    assert_eq!(st.catalog.rooms[0].tabs.len(), 1);
    assert!(
        st.ops.idempotency.is_empty()
            && st.ops.in_flight_creates.is_empty()
            && st.ops.spawning.is_empty()
    );
}

#[tokio::test]
async fn split_checks_depth_before_spawn_and_compensates_if_layout_changes() {
    let mut catalog = fixture_catalog();
    let room = &mut catalog.rooms[0];
    let mut deep = RoomLayout::default_for_tabs(&room.tabs);
    for _ in 0..MAX_SPLIT_DEPTH {
        let tab = new_tab(None, ExecutorSpec::DefaultShell, None, None, None).unwrap();
        assert!(
            deep.split_leaf(
                PARENT,
                SplitAxis::Horizontal,
                tab.id.clone(),
                DEFAULT_SPLIT_RATIO_BP
            )
            .unwrap()
        );
        room.tabs.push(tab);
    }
    let mut f = Fixture::new(catalog).await;
    let params = TabSplitParams {
        default_size: false,
        agent_profile: None,
        request_id: Some("split".into()),
        anchor_tab_id: PARENT.into(),
        axis: SplitAxis::Vertical,
        ratio_bp: None,
        space_cwd: None,
        title: None,
        executor: ExecutorSpec::DefaultShell,
        cols: 80,
        rows: 24,
    };
    let host = f.host.clone();
    let initial = params.clone();
    let attempt = tokio::spawn(async move { host.tab_split(initial).await });
    let spawn = f.expect("pty.spawn").await;
    f.host
        .room_set_layout(RoomSetLayoutParams {
            room_id: VISIBLE.into(),
            layout: Some(deep.clone()),
        })
        .unwrap();
    f.reply(spawn, json!({"pty_id": 42, "pid": 99})).await;
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 42);
    f.reply(kill, json!({"signal": 15})).await;
    let error = attempt.await.unwrap().unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::InvalidParams);
    assert!(error.message.contains("depth"));

    let retry = f.host.tab_split(params);
    let error = tokio::time::timeout(Duration::from_secs(1), retry)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::InvalidParams);
    assert!(error.message.contains("depth"));
    let st = f.host.lock();
    assert_eq!(st.catalog.rooms[0].tabs.len(), MAX_SPLIT_DEPTH + 1);
    assert_eq!(st.catalog.rooms[0].layout.as_ref(), Some(&deep));
    assert_eq!(st.seq, 1);
    assert!(st.ops.in_flight_creates.is_empty() && st.ops.idempotency.is_empty());
}

#[tokio::test]
async fn background_reservations_enforce_64_and_close_restart_exclude_each_other() {
    let mut catalog = fixture_catalog();
    for _ in 1..MAX_BACKGROUND_TABS - 1 {
        catalog.rooms[1]
            .tabs
            .push(new_tab(None, ExecutorSpec::DefaultShell, None, None, None).unwrap());
    }
    let f = Fixture::new(catalog).await;
    let target = CreateTarget::Background(BACKGROUND.into());
    let guard = f.host.reserve_create(&target, CHILD, false).unwrap();
    assert!(matches!(f.host.reserve_create(&target, CHILD, false), Err(e) if e == tab_limit()));
    drop(guard);
    assert!(f.host.reserve_create(&target, CHILD, false).is_ok());
    let (close, _, _) = f.host.reserve_lifecycle(CHILD, false, false).unwrap();
    assert!(
        matches!(f.host.reserve_lifecycle(CHILD, false, true), Err(e) if e.data.kind == ErrorKind::Conflict)
    );
    drop(close);
    let (restart, _, _) = f.host.reserve_lifecycle(CHILD, false, true).unwrap();
    assert!(
        matches!(f.host.reserve_lifecycle(CHILD, false, false), Err(e) if e.data.kind == ErrorKind::Conflict)
    );
    drop(restart);
    assert!(f.host.reserve_lifecycle(CHILD, false, false).is_ok());
}

#[tokio::test]
async fn q2_notifies_before_deletion_and_revokes_after_catalog_update() {
    let mut catalog = fixture_catalog();
    catalog.rooms[1].tabs[0].parent_host_id = Some("test".into());
    let mut f = Fixture::new(catalog).await;
    let token = f.host.lock().tokens.issue(CHILD, 1).unwrap();
    let (notices, mut events) = mpsc::unbounded_channel();
    f.host.register_client(1, notices);
    let (sub, mut catalog) = mpsc::unbounded_channel();
    f.host.catalog_subscribe(1, 2, sub);
    let event = Notification::new(
        "pty.event",
        json!({"event": PtyEvent::Exited {
            pty_id: 11, session_id: CHILD.into(), run_generation: 1, exit_code: Some(7), signal: None,
        }}),
    );
    let host = f.host.clone();
    let exiting = tokio::spawn(async move {
        host.handle_pty_event_line(&host.term().unwrap(), &serde_json::to_vec(&event).unwrap())
            .await;
    });
    let send = f.expect("session.send").await;
    assert_eq!(send.params["to_session_id"], PARENT);
    assert_eq!(send.params["kind"], "session_exited");
    assert_eq!(send.params["exit_code"], 7);
    let event = events.try_recv().unwrap();
    let payload: Notification = serde_json::from_slice(&event[HEADER_LEN..]).unwrap();
    assert_eq!(payload.method, "host.session_exited");
    assert!(catalog.try_recv().is_err());
    assert!(f.host.lock().tokens.verify(&token).is_ok());
    assert_eq!(f.host.lock().catalog.rooms[1].tabs[0].id, CHILD);
    assert!(!f.host.lock().activities.contains_key(CHILD));
    let err = f
        .host
        .tab_mark_seen(TabMarkSeenParams {
            tab_id: CHILD.into(),
            run_generation: 1,
            seen_seq: 0,
        })
        .unwrap_err();
    assert_eq!(err.data.code.as_deref(), Some("session_not_found"));
    f.reply(
        send,
        json!({"message_id": "msg_00000000000000000000000001"}),
    )
    .await;
    exiting.await.unwrap();
    let change: Notification = serde_json::from_slice(&catalog.try_recv().unwrap()).unwrap();
    assert_eq!(change.method, "host.catalog_changed");
    assert_eq!(change.params["catalog"]["rooms"][1]["tabs"], json!([]));
    assert_eq!(
        f.host
            .lock()
            .tokens
            .verify(&token)
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("token_revoked")
    );
}

#[tokio::test]
async fn terminal_titles_are_sanitized_and_stale_generations_are_ignored() {
    let f = Fixture::new(fixture_catalog()).await;
    let term = f.host.term().unwrap();
    for (generation, title) in [(1, "clean\n\u{061c} title"), (2, "stale")] {
        let note = Notification::new(
            "pty.event",
            json!({"event": PtyEvent::TitleChanged {
                pty_id: 10, session_id: PARENT.into(), run_generation: generation, title: title.into(),
            }}),
        );
        f.host
            .handle_pty_event_line(&term, &serde_json::to_vec(&note).unwrap())
            .await;
        assert_eq!(f.host.lookup_tab_any(PARENT).unwrap().title, "clean title");
    }
}

#[tokio::test]
async fn tab_rename_persists_sanitizes_and_preserves_live_title() {
    let f = Fixture::new(fixture_catalog()).await;
    let rename = |tab_id: &str, name| f.host.tab_rename(TabRenameParams { tab_id: tab_id.into(), name });
    assert_eq!(rename("missing", None).unwrap_err().data.kind, ErrorKind::NotFound);
    assert_eq!(rename(CHILD, Some("hidden".into())).unwrap_err().data.kind, ErrorKind::PermissionDenied);

    let (tx, mut deltas) = mpsc::unbounded_channel();
    f.host.catalog_subscribe(1, 1, tx);
    let alias = format!("한{}", "x".repeat(77));
    let result = rename(PARENT, Some(format!(" \n\u{202e}{alias} overflow"))).unwrap();
    assert_eq!(result.tab.name.as_deref(), Some(alias.as_str()));
    let notice: Notification = serde_json::from_slice(&deltas.try_recv().unwrap()).unwrap();
    assert_eq!(notice.method, "host.catalog_changed");
    let file = &f.host.paths.catalog_file;
    let (saved, _) = load_catalog(file, "test").unwrap();
    assert_eq!(saved.rooms[0].tabs[0].name.as_deref(), Some(alias.as_str()));
    let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
    assert!(!crate::hub::allowed("host.tab_rename"));
    assert!(f.host.session_rpc("host.tab_rename", json!({
        "session_token": token, "tab_id": PARENT, "name": "denied"
    })).await.is_err());
    let listed = f.host.session_rpc("host.session_list", json!({"session_token": token})).await.unwrap();
    assert_eq!(listed["sessions"][0]["name"], alias);
    f.event(PtyEvent::TitleChanged {
        pty_id: 10,
        session_id: PARENT.into(),
        run_generation: 1,
        title: "OSC live title".into(),
    }).await;
    let tab = f.host.lookup_tab_any(PARENT).unwrap();
    assert_eq!(tab.name.as_deref(), Some(alias.as_str()));
    assert_eq!(tab.title, "OSC live title");

    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
    assert!(rename(PARENT, Some("not committed".into())).is_err());
    assert_eq!(f.host.lookup_tab_any(PARENT).unwrap().name, tab.name);
    std::fs::remove_dir(file).unwrap();

    let cleared = rename(PARENT, Some(" \t\n\u{2066} ".into())).unwrap();
    assert_eq!(cleared.tab.name, None);
    assert_eq!(cleared.tab.title, tab.title);
    let (saved, _) = load_catalog(file, "test").unwrap();
    assert_eq!(saved.rooms[0].tabs[0].name, None);
}

#[tokio::test]
async fn metadata_saves_only_changes_and_retries_failed_publish() {
    use std::os::unix::fs::MetadataExt;

    let f = Fixture::new(fixture_catalog()).await;
    let (tx, mut deltas) = mpsc::unbounded_channel();
    f.host.catalog_subscribe(1, 2, tx);
    let file = &f.host.paths.catalog_file;
    let title = |title: &str| PtyEvent::TitleChanged {
        pty_id: 10,
        session_id: PARENT.into(),
        run_generation: 1,
        title: title.into(),
    };
    let cwd = |cwd: &str| PtyEvent::CwdChanged {
        pty_id: 10,
        session_id: PARENT.into(),
        run_generation: 1,
        cwd: cwd.into(),
    };
    f.event(title("clean\u{061c} title")).await;
    let original = File::open(file).unwrap();
    f.event(cwd("/tmp/pro\u{202e}ject")).await;
    let saved = File::open(file).unwrap();
    assert_ne!(
        saved.metadata().unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    let (catalog, _) = load_catalog(file, "test").unwrap();
    let room = &catalog.rooms[0];
    assert_eq!(room.tabs[0].title, "clean title");
    assert_eq!(
        room.tabs[0].last_cwd.as_deref(),
        Some("/tmp/pro\u{202e}ject")
    );
    assert_eq!(room.auto_name, "project");
    for _ in 0..2 {
        let note: Notification = serde_json::from_slice(&deltas.try_recv().unwrap()).unwrap();
        assert_eq!(note.method, "host.catalog_changed");
    }
    f.event(title("clean title")).await;
    f.event(cwd("/tmp/pro\u{202e}ject")).await;
    assert!(deltas.try_recv().is_err());
    assert_eq!(
        file.metadata().unwrap().ino(),
        saved.metadata().unwrap().ino()
    );

    std::fs::remove_file(file).unwrap();
    std::fs::create_dir(file).unwrap();
    f.event(title("needs retry")).await;
    assert!(f.host.lock().catalog_save_pending);
    assert_eq!(f.host.lookup_tab_any(PARENT).unwrap().title, "needs retry");
    assert!(deltas.try_recv().is_ok());
    std::fs::remove_dir(file).unwrap();
    f.event(title("needs\u{061c} retry")).await;
    assert!(!f.host.lock().catalog_save_pending);
    assert!(deltas.try_recv().is_err());
    let (catalog, _) = load_catalog(file, "test").unwrap();
    assert_eq!(catalog.rooms[0].tabs[0].title, "needs retry");
}

fn test_status(state: AgentState, progress: Option<u8>) -> AgentStatus {
    AgentStatus {
        state,
        kind: (state == AgentState::Blocked).then_some(BlockedKind::Permission),
        progress,
        app: None,
        title: None,
        msg: None,
        records: vec![],
        status_ms: 1,
    }
}

impl Fixture {
    pub(crate) async fn event(&self, event: PtyEvent) {
        let term = self.host.term().unwrap();
        let note = Notification::new("pty.event", json!({"event": event}));
        self.host
            .handle_pty_event_line(&term, &serde_json::to_vec(&note).unwrap())
            .await;
    }
}

#[tokio::test]
async fn activity_and_seen() {
    let mut catalog = fixture_catalog();
    catalog.rooms[1].tabs[0].parent_session_id = None;
    let f = Fixture::new(catalog).await;
    let (tx, mut deltas) = mpsc::unbounded_channel();
    let (control_tx, mut control) = mpsc::unbounded_channel();
    f.host.register_client(1, control_tx);
    let snapshot = f.host.catalog_subscribe(1, 2, tx);
    assert_eq!(snapshot.activities.len(), 2);
    assert!(
        snapshot
            .activities
            .iter()
            .all(|a| a.activity_seq == 0 && a.seen_seq == 0)
    );
    assert!(snapshot.activities.iter().any(|a| a.tab_id == CHILD));

    let file = &f.host.paths.catalog_file;
    save_catalog(file, &snapshot.catalog, None).unwrap();
    let bytes = std::fs::read(file).unwrap();
    let mtime = file.metadata().unwrap().modified().unwrap();
    let mut delta = || serde_json::from_slice::<Notification>(&deltas.try_recv().unwrap()).unwrap();

    for i in 0..10 {
        let state = match i {
            0..=5 => AgentState::Working,
            6 => AgentState::Blocked,
            7 => AgentState::Done,
            8 => AgentState::Error,
            _ => AgentState::Idle,
        };
        f.event(PtyEvent::AgentStatusChanged {
            pty_id: 11,
            session_id: CHILD.into(),
            run_generation: 1,
            status: Some(test_status(state, Some(i))),
        })
        .await;
        let note = delta();
        assert_eq!(note.method, "host.tab_activity_changed");
        assert_eq!(note.params["room_id"], BACKGROUND);
        assert_eq!(note.params["activity_seq"], if i <= 5 { 1 } else { i - 4 });
    }
    f.event(PtyEvent::ForegroundChanged {
        pty_id: 11,
        session_id: CHILD.into(),
        run_generation: 1,
        foreground: Some(ForegroundHint {
            pid: 111,
            comm: "pi".into(),
            script_hint: None,
        }),
    })
    .await;
    assert_eq!(delta().params["activity_seq"], 5);
    f.event(PtyEvent::ExternalInput {
        pty_id: 11,
        session_id: CHILD.into(),
        run_generation: 1,
        byte_len: 1,
        from_session_id: PARENT.into(),
        from_host_id: "test".into(),
        is_remote: false,
    })
    .await;
    assert_eq!(delta().params["activity_seq"], 6);
    let note: Notification =
        serde_json::from_slice(&control.try_recv().unwrap()[HEADER_LEN..]).unwrap();
    assert_eq!(note.method, "host.external_input");
    assert!(control.try_recv().is_err());
    assert_eq!(std::fs::read(file).unwrap(), bytes);
    assert_eq!(file.metadata().unwrap().modified().unwrap(), mtime);

    let mut seen = TabMarkSeenParams {
        tab_id: CHILD.into(),
        run_generation: 1,
        seen_seq: 3,
    };
    assert_eq!(f.host.tab_mark_seen(seen.clone()).unwrap().seen_seq, 3);
    let note = delta();
    assert_eq!(note.method, "host.tab_seen_changed");
    assert_eq!(note.params["seen_seq"], 3);
    seen.seen_seq = 100;
    assert_eq!(f.host.tab_mark_seen(seen.clone()).unwrap().seen_seq, 6);
    assert_eq!(delta().params["seen_seq"], 6);
    seen.seen_seq = 2;
    assert_eq!(f.host.tab_mark_seen(seen.clone()).unwrap().seen_seq, 6);
    seen.run_generation = 2;
    assert_eq!(
        f.host
            .tab_mark_seen(seen.clone())
            .unwrap_err()
            .data
            .code
            .as_deref(),
        Some("generation_mismatch")
    );
    assert!(deltas.try_recv().is_err());

    f.event(PtyEvent::Exited {
        pty_id: 11,
        session_id: CHILD.into(),
        run_generation: 1,
        exit_code: Some(0),
        signal: None,
    })
    .await;
    assert!(!f.host.lock().activities.contains_key(CHILD));
    assert_eq!(
        serde_json::from_slice::<Notification>(&deltas.try_recv().unwrap())
            .unwrap()
            .method,
        "host.catalog_changed"
    );
    assert_eq!(
        f.host.tab_mark_seen(seen).unwrap_err().data.code.as_deref(),
        Some("session_not_found")
    );
}

#[tokio::test]
async fn activity_and_seen_rebuilds_from_pty_info() {
    let f = Fixture::new(fixture_catalog()).await;
    let foreground = ForegroundHint {
        pid: 41,
        comm: "pi".into(),
        script_hint: None,
    };
    let pty = |id: &str, pty_id, state| PtyInfo {
        awaiting_initial_fit: false,
        pty_id,
        session_id: id.into(),
        run_generation: 1,
        pid: 41,
        cols: 80,
        rows: 24,
        cwd: None,
        title: String::new(),
        controller: None,
        foreground: Some(foreground.clone()),
        agent_status: Some(test_status(state, None)),
    };
    let ptys = [
        pty(PARENT, 10, AgentState::Idle),
        pty(CHILD, 11, AgentState::Blocked),
    ];
    let mut st = f.host.lock();
    st.activities.clear(); // No activity survives a Host restart.
    HostService::restore_activities(&mut st, &ptys);
    assert_eq!(st.activities[PARENT].activity_seq, 0);
    assert_eq!(st.activities[PARENT].seen_seq, 0);
    let activity = &st.activities[CHILD];
    assert_eq!((activity.activity_seq, activity.seen_seq), (1, 0));
    assert_eq!(activity.agent_status, ptys[1].agent_status);
    assert_eq!(activity.foreground, ptys[1].foreground);
    drop(st);
    f.host
        .tab_mark_seen(TabMarkSeenParams {
            tab_id: CHILD.into(),
            run_generation: 1,
            seen_seq: 1,
        })
        .unwrap();
    let mut st = f.host.lock();
    f.host.reconcile(&mut st, &ptys);
    assert_eq!(
        (
            st.activities[CHILD].activity_seq,
            st.activities[CHILD].seen_seq
        ),
        (1, 1)
    );
}

#[tokio::test]
async fn lifecycle_and_security_promote_restart_exit_and_close() {
    let mut catalog = fixture_catalog();
    catalog.rooms[1].tabs[0].agent_profile = Some("pi".into());
    catalog.rooms[1].tabs[0].name = Some("Background alias".into());
    let mut f = Fixture::new(catalog).await;
    let (tx, mut deltas) = mpsc::unbounded_channel();
    f.host.catalog_subscribe(1, 1, tx);
    let mut delta = || serde_json::from_slice::<Notification>(&deltas.try_recv().unwrap()).unwrap();
    f.event(PtyEvent::AgentStatusChanged {
        pty_id: 11,
        session_id: CHILD.into(),
        run_generation: 1,
        status: Some(test_status(AgentState::Blocked, None)),
    })
    .await;
    assert_eq!(delta().params["activity_seq"], 1);
    f.event(PtyEvent::ForegroundChanged {
        pty_id: 11,
        session_id: CHILD.into(),
        run_generation: 1,
        foreground: Some(ForegroundHint {
            pid: 111,
            comm: "pi".into(),
            script_hint: None,
        }),
    })
    .await;
    delta();
    f.host
        .tab_mark_seen(TabMarkSeenParams {
            tab_id: CHILD.into(),
            run_generation: 1,
            seen_seq: 1,
        })
        .unwrap();
    delta();
    let previous = f.host.lock().activities[CHILD].clone();

    f.host
        .tab_move(TabMoveParams {
            tab_id: CHILD.into(),
            target: SessionMoveTarget::ExistingRoom {
                room_id: VISIBLE.into(),
            },
        })
        .unwrap();
    assert_eq!(delta().method, "host.catalog_changed");
    let promoted = delta();
    assert_eq!(promoted.method, "host.tab_activity_changed");
    assert_eq!(promoted.params["room_id"], VISIBLE);
    assert_eq!(f.host.lock().activities[CHILD], previous);
    assert_eq!(f.host.lookup_tab_any(CHILD).unwrap().name.as_deref(), Some("Background alias"));
    let (persisted, _) = load_catalog(&f.host.paths.catalog_file, "test").unwrap();
    let visible = persisted.rooms.iter().find(|room| room.id == VISIBLE).unwrap();
    assert_eq!(visible.visibility, RoomVisibility::Visible);
    let moved = visible.tabs.iter().find(|tab| tab.id == CHILD).unwrap();
    assert_eq!(moved.name.as_deref(), Some("Background alias"));
    assert_eq!(
        f.host
            .lookup_tab_any(CHILD)
            .unwrap()
            .agent_profile
            .as_deref(),
        Some("pi")
    );

    for (id, pty_id, exit_code, state) in [(CHILD, 11, 7, "error"), (PARENT, 10, 0, "done")] {
        f.event(PtyEvent::Exited {
            pty_id,
            session_id: id.into(),
            run_generation: 1,
            exit_code: Some(exit_code),
            signal: None,
        })
        .await;
        assert_eq!(delta().method, "host.catalog_changed");
        let exit = delta();
        assert_eq!(exit.method, "host.tab_activity_changed");
        assert_eq!(exit.params["agent_status"]["state"], state);
        assert!(exit.params["foreground"].is_null());
        assert_eq!(exit.params["activity_seq"], if id == CHILD { 2 } else { 1 });
    }

    f.host.tab_rename(TabRenameParams {
        tab_id: CHILD.into(), name: Some("before restart".into()),
    }).unwrap();
    assert_eq!(delta().method, "host.catalog_changed");
    let host = f.host.clone();
    let restart = tokio::spawn(async move {
        host.tab_restart_with_visibility(
            TabRestartParams {
                default_size: false,
                tab_id: CHILD.into(),
                cols: 80,
                rows: 24,
            },
            false,
        )
        .await
        .unwrap()
    });
    let spawn = f.expect("pty.spawn").await;
    assert_eq!(spawn.params["run_generation"], 2);
    f.host.tab_rename(TabRenameParams {
        tab_id: CHILD.into(), name: Some("during restart".into()),
    }).unwrap();
    assert_eq!(delta().method, "host.catalog_changed");
    f.reply(spawn, json!({"pty_id": 13, "pid": 113})).await;
    let restarted = restart.await.unwrap().tab;
    assert_eq!(restarted.run_generation, 2);
    assert_eq!(restarted.agent_profile.as_deref(), Some("pi"));
    assert_eq!(restarted.name.as_deref(), Some("during restart"));
    assert_eq!(delta().method, "host.catalog_changed");
    let reset = delta();
    assert_eq!(reset.params["run_generation"], 2);
    let activity = f.host.lock().activities[CHILD].clone();
    assert_eq!((activity.activity_seq, activity.seen_seq), (0, 0));
    assert!(activity.agent_status.is_none() && activity.foreground.is_none());

    f.host.tab_rename(TabRenameParams {
        tab_id: PARENT.into(), name: Some("not inherited".into()),
    }).unwrap();
    f.host
        .tab_close_with_visibility(
            TabCloseParams {
                tab_id: PARENT.into(),
                request_id: None,
            },
            false,
        )
        .await
        .unwrap();
    assert!(!f.host.lock().activities.contains_key(PARENT));
    assert!(f.host.lookup_tab_any(PARENT).is_err());
    let host = f.host.clone();
    let created = tokio::spawn(async move { host.tab_create(tab_create("new tab")).await.unwrap() });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": 14, "pid": 114})).await;
    let new_tab = created.await.unwrap().tab;
    assert_ne!(new_tab.id, PARENT);
    assert_eq!(new_tab.name, None);
}

#[tokio::test]
async fn authenticated_create_passes_dimensions_and_rejects_invalid_token() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let error = f
        .host
        .session_rpc(
            "host.session_create",
            json!({"session_token": "invalid-test-token", "host_id": "remote", "name": "   "}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.data.code.as_deref(), Some("token_invalid"));

    let host = f.host.clone();
    let parent = tokio::spawn(async move { host.tab_create(tab_create("dimension-parent")).await });
    let spawn = f.expect("pty.spawn").await;
    let token = spawn.params["env"]["DDG_SESSION_TOKEN"].clone();
    f.reply(spawn, json!({"pty_id": 21, "pid": 121})).await;
    let parent = parent.await.unwrap().unwrap().tab.id;

    let host = f.host.clone();
    let child_token = token.clone();
    let create = tokio::spawn(async move {
        host.session_rpc(
            "host.session_create",
            json!({
                "session_token": child_token, "cols": 112, "rows": 35,
                "room_id": VISIBLE, "name": "  \u{202e}별칭\n  ",
                "idempotency_key": "dimensions",
            }),
        )
        .await
        .unwrap()
    });
    let spawn = f.expect("pty.spawn").await;
    assert_eq!(spawn.params["cols"], 112);
    assert_eq!(spawn.params["rows"], 35);
    f.reply(spawn, json!({"pty_id": 22, "pid": 122})).await;
    let result = create.await.unwrap();
    assert_eq!(result["session"]["parent_session_id"], parent);
    assert_eq!(result["session"]["room_id"], VISIBLE);
    assert_eq!(result["session"]["name"], "별칭");
    let replay = tokio::time::timeout(
        Duration::from_secs(1),
        f.host.session_rpc(
            "host.session_create",
            json!({"session_token": token, "name": "replacement", "idempotency_key": "dimensions"}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(replay, result);

    let host = f.host.clone();
    let create = tokio::spawn(async move {
        host.session_rpc(
            "host.session_create",
            json!({"session_token": token, "name": " \n\u{2066} "}),
        ).await.unwrap()
    });
    let list = f.expect("pty.list").await;
    f.reply(list, json!({"ptys": []})).await;
    let spawn = f.expect("pty.spawn").await;
    assert_eq!(spawn.params["cols"], 80);
    assert_eq!(spawn.params["rows"], 24);
    f.reply(spawn, json!({"pty_id": 23, "pid": 123})).await;
    let blank = create.await.unwrap();
    assert_eq!(blank["session"]["visibility"], "hidden");
    assert!(blank["session"].get("name").is_none());

    let host = f.host.clone();
    let create = tokio::spawn(async move {
        let mut params = tab_create("named-background-exit");
        params.room_id = None;
        params.background = true;
        params.name = Some("exiting alias".into());
        host.tab_create(params).await.unwrap().tab
    });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": 24, "pid": 124})).await;
    let tab = create.await.unwrap();
    assert_eq!(tab.name.as_deref(), Some("exiting alias"));
    f.event(PtyEvent::Exited {
        pty_id: 24,
        session_id: tab.id.clone(),
        run_generation: 1,
        exit_code: Some(0),
        signal: None,
    }).await;
    assert!(f.host.lookup_tab_any(&tab.id).is_err());
}

#[tokio::test]
async fn v2_catalog_load_normalizes_only_names_without_resetting_tabs() {
    let mut catalog = fixture_catalog();
    let alias = "한".repeat(80);
    catalog.rooms[0].tabs[0].name = Some(format!("\u{202e}\t{alias}overflow"));
    catalog.rooms[1].tabs[0].name = Some(" \t\n\u{2066} ".into());
    let mut sibling = new_tab(None, ExecutorSpec::DefaultShell, None, None, Some("Sibling".into())).unwrap();
    sibling.title = "unchanged title".into();
    catalog.rooms[0].tabs.push(sibling.clone());

    let f = Fixture::new(catalog.clone()).await;
    let path = &f.host.paths.catalog_file;
    save_catalog(path, &catalog, None).unwrap();
    let (loaded, notice) = load_catalog(path, "test").unwrap();

    assert!(notice.is_none());
    catalog.rooms[0].tabs[0].name = Some(alias);
    catalog.rooms[1].tabs[0].name = None;
    assert_eq!(loaded, catalog);
    assert_eq!(loaded.rooms[0].tabs[1], sibling);
    assert!(path.is_file());
}

#[tokio::test]
async fn lifecycle_and_security_derives_remote_parent_and_never_notifies_local_collision() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    let create = tokio::spawn(async move {
        host.session_local(
            "host.session_create",
            json!({
                "parent_session_id":CHILD, "parent_host_id":"forged", "agent_profile":"pi",
                "name":null, "idempotency_key":"remote-create",
            }),
            &Caller {
                session_id: PARENT.into(),
                host_id: "remote".into(),
                is_remote: true,
            },
        )
        .await
        .unwrap()
    });
    let spawn = f.expect("pty.spawn").await;
    assert_eq!(spawn.params["cols"], 80);
    assert_eq!(spawn.params["rows"], 24);
    f.reply(spawn, json!({"pty_id": 12, "pid": 112})).await;
    let result = create.await.unwrap();
    assert!(result["session"].get("name").is_none());
    for (key, name) in [("remote-create", "   "), ("fresh", "forbidden")] {
        let denied = tokio::time::timeout(
            Duration::from_secs(1),
            f.host.session_local(
                "host.session_create",
                json!({"idempotency_key":key, "name":name}),
                &Caller {
                    session_id: PARENT.into(),
                    host_id: "remote".into(),
                    is_remote: true,
                },
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(denied.data.code.as_deref(), Some("permission_denied"));
    }
    let id = result["session"]["session_id"].as_str().unwrap();
    let tab = f.host.lookup_tab_any(id).unwrap();
    assert_eq!(tab.parent_session_id.as_deref(), Some(PARENT));
    assert_eq!(tab.parent_host_id.as_deref(), Some("remote"));
    assert_eq!(tab.agent_profile.as_deref(), Some("pi"));
    tokio::time::timeout(
        Duration::from_secs(1),
        f.event(PtyEvent::Exited {
            pty_id: 12,
            session_id: id.into(),
            run_generation: 1,
            exit_code: Some(0),
            signal: None,
        }),
    )
    .await
    .expect("must not call session.send to the matching local ID");
    assert!(f.host.lookup_tab_any(id).is_err());
    assert!(!f.host.lock().activities.contains_key(id));
}

#[tokio::test]
async fn lifecycle_and_security_rejects_invalid_executor_and_profile() {
    let f = Fixture::new(fixture_catalog()).await;
    let cases = [
        ("DDG_HOST_SOCK", "value"),
        ("ddg_session_token", "value"),
        ("Ddg_Foo", "value"),
        ("=", "value"),
        ("", "value"),
        ("K\0", "value"),
        ("K", "value\0"),
    ];
    for (key, value) in cases {
        let mut params = tab_create(key);
        params.executor = ExecutorSpec::Command {
            argv: vec!["cat".into()],
            env: [(key.into(), value.into())].into(),
        };
        let err = f.host.tab_create(params).await.unwrap_err();
        assert_eq!(err.data.kind, ErrorKind::InvalidParams);
    }
    let mut params = tab_create("profile");
    params.agent_profile = Some("../pi".into());
    assert_eq!(
        f.host.tab_create(params).await.unwrap_err().data.kind,
        ErrorKind::InvalidParams
    );

    let mut catalog = fixture_catalog();
    catalog.rooms[0].tabs[0].executor = ExecutorSpec::Command {
        argv: vec!["cat".into()],
        env: [
            ("ddg_custom".into(), "bad".into()),
            ("Ddg_Foo".into(), "bad".into()),
            ("SAFE".into(), "ok".into()),
        ]
        .into(),
    };
    save_catalog(&f.host.paths.catalog_file, &catalog, None).unwrap();
    let (loaded, _) = load_catalog(&f.host.paths.catalog_file, "test").unwrap();
    let ExecutorSpec::Command { env, .. } = &loaded.rooms[0].tabs[0].executor else {
        panic!("command")
    };
    assert_eq!(*env, [("SAFE".into(), "ok".into())].into());
}

#[tokio::test]
async fn audit_log_is_private_and_only_records_metadata() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
    let host = f.host.clone();
    let params = json!({"session_token": token, "to_session_id": CHILD, "data_b64": "c2VjcmV0LXBheWxvYWQ=", "from_session_id": CHILD});
    let send = tokio::spawn(async move { host.session_rpc("host.msg_send", params).await });
    let req = f.expect("session.send").await;
    assert_eq!(req.params["from_session_id"], PARENT);
    assert_eq!(req.params["from_host_id"], "test");
    assert!(req.params.get("session_token").is_none());
    f.reply(req, json!({"message_id": "msg_00000000000000000000000001"}))
        .await;
    send.await.unwrap().unwrap();
    f.host.audit("unit", "a\nb\u{202e}c");
    let path = f.root.join("host.log");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let audit = std::fs::read_to_string(path).unwrap();
    assert!(audit.contains(&format!("msg_send {PARENT}\n")));
    assert!(audit.ends_with("unit abc\n"));
    assert!(
        !audit.contains(&token)
            && !audit.contains("secret-payload")
            && !audit.contains("c2VjcmV0LXBheWxvYWQ=")
    );
}
