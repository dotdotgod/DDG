use super::*;
use crate::git_worktrees as git;

#[path = "attachment_tests.rs"]
mod attachment_tests;
mod room_icons_tests;
mod resume_tests;
use ddg_agents_proto::frame::{HEADER_LEN, decode_header};
use ddg_agents_proto::rpc::{Request, Response};
use std::{fs, path::PathBuf};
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
            // ensure_terminal_server probes with a disposable connection before hello.
            let _probe = listener.accept().await.unwrap();
            terminal_hello(&listener).await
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
                auto_repo_first_tabs: worktrees::first_tabs(&catalog),
                auto_repo_dirty: VecDeque::new(),
                auto_repo_dirty_set: HashSet::new(),
                auto_repo_in_flight: 0,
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
            stop: Arc::new(Notify::new()),
            auto_repo_notify: Arc::new(Notify::new()),
            auto_repo_idle: Notify::new(),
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

async fn terminal_hello(listener: &UnixListener) -> BufReader<UnixStream> {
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

fn auto_git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {:?}", output);
}

fn auto_repo(f: &Fixture, name: &str) -> PathBuf {
    let dir = f.root.join(name);
    fs::create_dir(&dir).unwrap();
    auto_git(&dir, &["init", "-q"]);
    auto_git(&dir, &["-c", "user.name=Fixture", "-c", "user.email=test@example.org",
        "commit", "-qm", "fixture", "--allow-empty"]);
    dir
}

fn auto_room(host: &HostService, id: &str) -> RoomRecord {
    host.lock().catalog.rooms.iter().find(|room| room.id == id).unwrap().clone()
}

async fn auto_idle(host: &HostService) {
    tokio::time::timeout(Duration::from_secs(15), host.wait_auto_repo_idle()).await.unwrap();
}

async fn auto_create(f: &mut Fixture, dir: &Path, pty: u32) -> RoomRecord {
    let host = f.host.clone();
    let p = parse(json!({"space_cwd":dir,"name":"Keep room","cols":80,"rows":24})).unwrap();
    let create = tokio::spawn(async move { host.room_create(p).await.unwrap().room });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": pty, "pid": 100 + pty})).await;
    create.await.unwrap()
}

async fn auto_add(f: &mut Fixture, room: Option<&str>, dir: &Path, pty: u32,
    scope: Option<WorktreeScope>) -> TabRecord {
    let host = f.host.clone();
    let p = parse(json!({"room_id":room,"space_cwd":dir,"worktree_scope":scope,
        "cols":80,"rows":24})).unwrap();
    let create = tokio::spawn(async move { host.tab_create(p).await.unwrap().tab });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id": pty, "pid": 100 + pty})).await;
    create.await.unwrap()
}

async fn auto_close(f: &mut Fixture, tab: &TabRecord) {
    let host = f.host.clone();
    let id = tab.id.clone();
    let close = tokio::spawn(async move { host.close(&id, false).await.unwrap() });
    let kill = cascade_kill(f, tab.pty_id.unwrap()).await;
    f.reply(kill, json!({})).await;
    close.await.unwrap();
}

fn auto_scope(repo: &AttachedRepoRecord, dir: &Path) -> WorktreeScope {
    WorktreeScope { repo_id: repo.id.clone(), worktree_path: dir.canonicalize().unwrap().display().to_string() }
}

async fn legacy_repo(dir: &Path, label: &str) -> AttachedRepoRecord {
    let git::AutoProbeOutcome::Repo(mut repo) = git::probe_auto_attach(dir.to_str().unwrap()).await else {
        panic!("fixture is not a Git repository: {dir:?}");
    };
    repo.label = label.into();
    repo
}

fn seed_legacy_repo(host: &HostService, room_id: &str, repo: AttachedRepoRecord) {
    let mut st = host.lock();
    st.catalog.rooms.iter_mut().find(|room| room.id == room_id).unwrap().repos.push(repo);
}

#[tokio::test]
async fn auto_repo_creation_and_first_tab_replacement_are_atomic() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let b = auto_repo(&f, "b");
    let subdir = a.join("subdir");
    fs::create_dir(&subdir).unwrap();
    let linked = f.root.join("linked");
    auto_git(&a, &["worktree", "add", "-q", "--detach", linked.to_str().unwrap(), "HEAD"]);
    let worker = f.host.watch_auto_repos();
    let room = auto_create(&mut f, &subdir, 70).await;
    let no_git = f.root.clone();
    let plain = auto_create(&mut f, &no_git, 71).await;
    let linked_room = auto_create(&mut f, &linked, 72).await;
    auto_idle(&f.host).await;
    let repo = auto_room(&f.host, &room.id).repos[0].clone();
    assert_eq!(repo.common_dir, a.join(".git").canonicalize().unwrap().to_str().unwrap());
    assert!(auto_room(&f.host, &plain.id).repos.is_empty());
    assert_eq!(auto_room(&f.host, &linked_room.id).repos, [repo.clone()]);

    let next = auto_add(&mut f, Some(&room.id), &b, 73, None).await;
    let scope = auto_scope(&repo, &linked);
    let scoped = auto_add(&mut f, Some(&room.id), &linked, 74, Some(scope.clone())).await;
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos, [repo.clone()]);
    let (tx, mut events) = mpsc::unbounded_channel();
    let sub = f.host.catalog_subscribe(1, 2, tx);
    auto_close(&mut f, &room.tabs[0]).await;
    auto_idle(&f.host).await;
    for revision in 1..=2 {
        let note: Notification = serde_json::from_slice(&events.try_recv().unwrap()).unwrap();
        assert_eq!(note.params["seq"], sub.seq + revision);
        let catalog: Catalog = serde_json::from_value(note.params["catalog"].clone()).unwrap();
        let room = catalog.rooms.iter().find(|r| r.id == room.id).unwrap();
        assert_eq!(room.tabs[0].id, next.id);
        assert_eq!(room.tabs[1].id, scoped.id);
        assert_eq!(room.tabs[1].runtime, scoped.runtime);
        if revision == 1 {
            assert_eq!(room.repos, [repo.clone()]);
            assert_eq!(room.tabs[1].worktree_scope.as_ref(), Some(&scope));
        } else {
            assert_eq!(room.repos.len(), 1);
            assert_eq!(room.repos[0].common_dir, b.join(".git").canonicalize().unwrap().to_str().unwrap());
            assert_eq!(room.tabs[1].worktree_scope, None);
        }
    }
    assert!(events.try_recv().is_err());
    assert!(linked.join(".git").exists());
    f.host.stop.notify_waiters();
    worker.await.unwrap();
}

#[tokio::test]
async fn auto_repo_manual_label_and_matching_scopes_survive_same_repo_and_unification() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "keep");
    let b = auto_repo(&f, "remove");
    let sub = a.join("subdir");
    fs::create_dir(&sub).unwrap();
    let plain = f.root.clone();
    let room = auto_create(&mut f, &a, 70).await;
    let retained = legacy_repo(&a, "Custom label").await;
    seed_legacy_repo(&f.host, &room.id, retained.clone());
    f.host.watch_auto_repos();
    auto_idle(&f.host).await;
    let next = auto_add(&mut f, Some(&room.id), &sub, 71, None).await;
    let keep_scope = auto_scope(&retained, &a);
    let scoped = auto_add(&mut f, Some(&room.id), &a, 72, Some(keep_scope.clone())).await;
    let seq = f.host.lock().seq;
    auto_close(&mut f, &room.tabs[0]).await;
    auto_idle(&f.host).await;
    assert_eq!(f.host.lock().seq, seq + 1, "same repo must not publish again");
    assert_eq!(auto_room(&f.host, &room.id).repos, [retained.clone()]);
    assert_eq!(f.host.lookup_tab_any(&scoped.id).unwrap().worktree_scope, Some(keep_scope.clone()));

    let removed = legacy_repo(&b, "Legacy second").await;
    seed_legacy_repo(&f.host, &room.id, removed.clone());
    let drop_scope = auto_scope(&removed, &b);
    let other = auto_add(&mut f, Some(&room.id), &b, 73, Some(drop_scope)).await;
    auto_add(&mut f, Some(&room.id), &plain, 74, None).await;
    auto_add(&mut f, Some(&room.id), &a, 75, Some(keep_scope.clone())).await;
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos, [retained.clone(), removed]);
    auto_close(&mut f, &next).await;
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos, [retained]);
    assert_eq!(f.host.lookup_tab_any(&scoped.id).unwrap().worktree_scope, Some(keep_scope));
    assert_eq!(f.host.lookup_tab_any(&other.id).unwrap().worktree_scope, None);
    auto_close(&mut f, &scoped).await;
    auto_idle(&f.host).await;
    auto_close(&mut f, &other).await;
    auto_idle(&f.host).await;
    let now = auto_room(&f.host, &room.id);
    assert!(now.repos.is_empty());
    assert!(now.tabs.iter().all(|t| t.worktree_scope.is_none()));
    assert_eq!(now.tabs.last().unwrap().pty_id, Some(75));
}

#[tokio::test]
async fn auto_repo_ignores_layout_osc7_split_and_background_then_handles_empty_and_promotion() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let b = auto_repo(&f, "b");
    f.host.watch_auto_repos();
    let room = auto_create(&mut f, &a, 70).await;
    auto_idle(&f.host).await;
    let repo = auto_room(&f.host, &room.id).repos[0].clone();
    let first = &room.tabs[0];
    let next = auto_add(&mut f, Some(&room.id), &b, 71, None).await;
    let layout = RoomLayout::default_for_tabs(&[next.clone(), first.clone()]);
    assert_eq!(layout.groups.len(), 2);
    f.host.room_set_layout(RoomSetLayoutParams { room_id: room.id.clone(), layout: Some(layout.clone()) }).unwrap();
    f.event(PtyEvent::CwdChanged { pty_id: 70, session_id: first.id.clone(), run_generation: 1,
        cwd: b.to_str().unwrap().into() }).await;
    let host = f.host.clone();
    let p = parse(json!({"anchor_tab_id":first.id,"axis":"horizontal","cols":80,"rows":24})).unwrap();
    let split = tokio::spawn(async move { host.tab_split(p).await.unwrap().tab });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id":72,"pid":172})).await;
    let split = split.await.unwrap();
    let background = auto_add(&mut f, None, &a, 73, None).await;
    auto_idle(&f.host).await;
    let live = auto_room(&f.host, &room.id);
    assert_eq!(live.tabs[0].id, first.id);
    assert_eq!(live.tabs[0].last_cwd.as_deref(), b.to_str());
    assert_eq!(live.tabs.last().unwrap().id, split.id);
    assert_eq!(live.repos, [repo.clone()]);
    assert!(find_tab(&f.host.lock().catalog, &background.id).unwrap().0.repos.is_empty());

    auto_close(&mut f, first).await;
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos[0].label, "b");
    auto_close(&mut f, &next).await;
    auto_close(&mut f, &split).await;
    auto_idle(&f.host).await;
    let empty = auto_room(&f.host, &room.id);
    assert!(empty.tabs.is_empty() && empty.repos.is_empty());
    let added = auto_add(&mut f, Some(&room.id), &b, 74, None).await;
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos[0].label, "b");
    auto_close(&mut f, &added).await;
    auto_idle(&f.host).await;
    f.host.session_move(&background.id, SessionMoveTarget::ExistingRoom { room_id: room.id.clone() }).unwrap();
    auto_idle(&f.host).await;
    assert_eq!(auto_room(&f.host, &room.id).repos, [repo]);
}

#[tokio::test]
async fn auto_repo_probe_failures_retain_previous_repo_and_audit_without_path() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let broken = auto_repo(&f, "broken");
    let broken_linked = f.root.join("broken-linked");
    auto_git(&broken, &["worktree", "add", "-q", "--detach", broken_linked.to_str().unwrap(), "HEAD"]);
    // Discovery from the linked checkout still works, but inventory at its
    // common directory reports the same NotAGitRepo code as a plain directory.
    fs::rename(broken.join(".git/HEAD"), broken.join(".git/head.backup")).unwrap();
    assert!(matches!(
        crate::git_worktrees::probe_auto_attach(broken_linked.to_str().unwrap()).await,
        crate::git_worktrees::AutoProbeOutcome::TransientError(RepoWorktreesErrorCode::NotAGitRepo, _)
    ));
    let missing = f.root.join("private-missing");
    fs::create_dir(&missing).unwrap();
    f.host.watch_auto_repos();
    let room = auto_create(&mut f, &a, 70).await;
    let missing_tab = auto_add(&mut f, Some(&room.id), &missing, 71, None).await;
    let broken_tab = auto_add(&mut f, Some(&room.id), &broken_linked, 72, None).await;
    fs::remove_dir(&missing).unwrap();
    let host = f.host.clone();
    let room_id = room.id.clone();
    let absent = tokio::spawn(async move {
        host.tab_create(parse(json!({"room_id":room_id,"cols":80,"rows":24})).unwrap()).await.unwrap()
    });
    let spawn = f.expect("pty.spawn").await;
    f.reply(spawn, json!({"pty_id":73,"pid":173})).await;
    absent.await.unwrap();
    auto_idle(&f.host).await;
    let retained = auto_room(&f.host, &room.id).repos;
    assert_eq!(retained.len(), 1);
    for first in [&room.tabs[0], &missing_tab, &broken_tab] {
        auto_close(&mut f, first).await;
        auto_idle(&f.host).await;
        assert_eq!(auto_room(&f.host, &room.id).repos, retained);
    }
    let audit = fs::read_to_string(f.root.join("host.log")).unwrap();
    for reason in ["PathMissing", "NotAGitRepo", "missing_cwd"] {
        assert!(audit.contains(&format!("auto_repo_probe_failed {} {reason}", room.id)), "{audit}");
    }
    assert!(!audit.contains("private-missing"));
}

#[tokio::test]
async fn auto_repo_stale_probe_cannot_publish_and_partial_delete_reconciles() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let b = auto_repo(&f, "b");
    let c = auto_repo(&f, "c");
    f.host.watch_auto_repos();
    let room = auto_create(&mut f, &a, 70).await;
    let second = auto_add(&mut f, Some(&room.id), &b, 71, None).await;
    let third = auto_add(&mut f, Some(&room.id), &c, 72, None).await;
    auto_idle(&f.host).await;
    let host = f.host.clone();
    let gate = host.worktrees.lock().await;
    let (tx, mut updates) = mpsc::unbounded_channel();
    host.catalog_subscribe(1, 2, tx);
    auto_close(&mut f, &room.tabs[0]).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.lock().auto_repo_in_flight == 0 {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    auto_close(&mut f, &second).await;
    drop(gate);
    auto_idle(&host).await;
    let mut labels = Vec::new();
    while let Ok(line) = updates.try_recv() {
        let note: Notification = serde_json::from_slice(&line).unwrap();
        labels.push(note.params["catalog"]["rooms"][0]["repos"][0]["label"].as_str().unwrap().to_owned());
    }
    assert_eq!(labels, ["a", "a", "c"]);

    let survivor = auto_add(&mut f, Some(&room.id), &b, 73, None).await;
    let args = delete_params(&room.id, &[&third.id, &survivor.id]);
    let deletion = tokio::spawn({ let host = host.clone(); async move { host.room_delete(args).await.unwrap() } });
    // Delete orders roots by ID, not by insertion order.
    if third.id < survivor.id {
        let kill = cascade_kill(&mut f, 72).await;
        f.reply(kill, json!({})).await;
    }
    let fail = cascade_kill(&mut f, 73).await;
    assert_eq!(auto_room(&host, &room.id).repos[0].label, "c");
    assert!(host.lock().auto_repo_dirty.is_empty());
    f.respond(Response::err(fail.id, internal("synthetic PTY failure"))).await;
    if third.id > survivor.id {
        let kill = cascade_kill(&mut f, 72).await;
        f.reply(kill, json!({})).await;
    }
    assert!(!deletion.await.unwrap().deleted);
    auto_idle(&host).await;
    let current = auto_room(&host, &room.id);
    assert_eq!(current.tabs[0].id, survivor.id);
    assert_eq!(current.repos[0].label, "b");
}

#[tokio::test]
async fn auto_repo_detach_while_restart_spawns_cannot_restore_scope() {
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let b = auto_repo(&f, "b");
    f.host.watch_auto_repos();
    let room = auto_create(&mut f, &a, 70).await;
    auto_idle(&f.host).await;
    let old = auto_room(&f.host, &room.id).repos[0].clone();
    auto_add(&mut f, Some(&room.id), &b, 71, None).await;
    let scoped = auto_add(&mut f, Some(&room.id), &a, 72, Some(auto_scope(&old, &a))).await;
    let host = f.host.clone();
    let p = restart_params(&scoped.id);
    let restart = tokio::spawn(async move { host.tab_restart_with_visibility(p, false).await.unwrap().tab });
    let kill = cascade_kill(&mut f, 72).await;
    f.reply(kill, json!({})).await;
    let spawn = f.expect("pty.spawn").await;
    auto_close(&mut f, &room.tabs[0]).await;
    auto_idle(&f.host).await;
    let current = auto_room(&f.host, &room.id);
    assert_eq!(current.repos[0].label, "b");
    assert_eq!(current.tabs[1].worktree_scope, None);
    f.reply(spawn, json!({"pty_id":73,"pid":173})).await;
    let restarted = restart.await.unwrap();
    assert_eq!(restarted.worktree_scope, None);
    assert_eq!(restarted.run_generation, 2);
    assert_eq!(auto_room(&f.host, &room.id).tabs[1], restarted);
}

#[tokio::test]
async fn auto_repo_reconciles_persisted_rooms_on_cold_start() {
    assert_startup_auto_repos(None).await;
}

#[tokio::test]
async fn auto_repo_reconciles_persisted_rooms_on_token_handoff() {
    assert_startup_auto_repos(Some(TokenStore::default())).await;
}

async fn assert_startup_auto_repos(restored: Option<TokenStore>) {
    // Use Fixture only to construct persisted records. The worker under test
    // belongs to a fresh service started via the real startup path.
    let mut f = Fixture::new(Catalog::empty("test")).await;
    let a = auto_repo(&f, "a");
    let b = auto_repo(&f, "b");
    let matching = legacy_repo(&a, "Keep custom ID and label").await;
    let old = legacy_repo(&b, "Previously selected").await;
    let mut replace = auto_create(&mut f, &b, 70).await;
    replace.tabs[0].last_cwd = Some(a.to_str().unwrap().into());
    let scope = auto_scope(&old, &b);
    seed_legacy_repo(&f.host, &replace.id, old.clone());
    let scoped = auto_add(&mut f, Some(&replace.id), &b, 71, Some(scope.clone())).await;
    replace.tabs.push(scoped.clone());
    replace.layout = Some(RoomLayout::default_for_tabs(&replace.tabs));
    replace.repos = vec![old.clone()];

    let mut same = auto_create(&mut f, &a, 72).await;
    let mut matching = matching;
    matching.id = "repo_0000000000000aaa".into();
    same.tabs[0].worktree_scope = Some(auto_scope(&matching, &a));
    same.repos = vec![matching.clone()];

    let mut unify = auto_create(&mut f, &a, 73).await;
    unify.repos = vec![matching.clone(), old.clone()];
    for index in 0..14 {
        unify.repos.push(AttachedRepoRecord {
            id: format!("repo_{index:016x}"), label: format!("Legacy {index}"),
            common_dir: f.root.join(format!("legacy-{index}/.git")).display().to_string(),
        });
    }
    unify.tabs[0].worktree_scope = Some(auto_scope(&matching, &a));
    let plain_path = f.root.clone();
    let mut plain = auto_create(&mut f, &plain_path, 74).await;
    plain.repos = vec![old.clone()];
    let mut empty = auto_create(&mut f, &a, 75).await;
    empty.tabs.clear();
    empty.layout = None;
    empty.repos = vec![old.clone()];
    let mut missing = auto_create(&mut f, &a, 76).await;
    missing.tabs[0].last_cwd = Some(f.root.join("missing").display().to_string());
    missing.repos = vec![old.clone()];
    let not_a_directory = f.root.join("file");
    fs::write(&not_a_directory, "not a directory").unwrap();
    let mut transient = auto_create(&mut f, &a, 77).await;
    transient.tabs[0].last_cwd = Some(not_a_directory.display().to_string());
    transient.repos = vec![old.clone()];
    let mut no_cwd = auto_create(&mut f, &a, 78).await;
    no_cwd.tabs[0].space_cwd = None;
    no_cwd.tabs[0].last_cwd = None;
    no_cwd.repos = vec![old.clone()];

    let paths = f.host.paths.clone();
    let mut catalog = Catalog::empty("test");
    catalog.rooms = vec![replace.clone(), same.clone(), unify.clone(), plain.clone(), empty.clone(),
        missing.clone(), transient.clone(), no_cwd.clone()];
    save_catalog(&paths.catalog_file, &catalog, None).unwrap();
    fs::remove_file(&paths.terminal_sock).unwrap();
    let listener = UnixListener::bind(&paths.terminal_sock).unwrap();
    let cold = restored.is_none();
    let (host, _listener) = tokio::join!(
        HostService::start(paths.clone(), Relay::default(), restored),
        async {
            if cold {
                let _probe = listener.accept().await.unwrap();
            }
            f.peer = terminal_hello(&listener).await;
            let sub = f.expect("pty.subscribe").await;
            f.reply(sub, json!({"seq":0,"channel":1,"ptys":[]})).await;
            listener
        },
    );
    let host = host.unwrap();
    auto_idle(&host).await;
    let current = auto_room(&host, &replace.id);
    assert_eq!(current.repos.len(), 1);
    assert_eq!(current.repos[0].common_dir, matching.common_dir);
    assert_ne!(current.repos[0].id, old.id);
    assert_eq!(current.tabs[1].id, scoped.id);
    assert_eq!(current.tabs[1].worktree_scope, None);
    assert_eq!(current.tabs[1].space_cwd, scoped.space_cwd);
    assert_eq!(current.layout, replace.layout);
    for room in [&same, &unify] {
        let current = auto_room(&host, &room.id);
        assert_eq!(current.repos, [matching.clone()]);
        assert_eq!(current.tabs[0].worktree_scope, room.tabs[0].worktree_scope);
    }
    for room in [&empty, &plain] {
        assert!(auto_room(&host, &room.id).repos.is_empty());
    }
    for room in [&missing, &transient, &no_cwd] {
        assert_eq!(auto_room(&host, &room.id).repos, [old.clone()]);
    }
    let st = host.lock();
    assert_eq!(st.seq, 4, "only replace, unify, empty, and non-Git commit");
    assert_eq!(load_catalog(&paths.catalog_file, "test").unwrap().0, st.catalog);
    drop(st);
    host.stop.notify_waiters();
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
        "host.tab_close_with_children", "host.tab_close_cascade",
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

#[tokio::test]
async fn room_delete_empty_named_shared_icon_and_plugin_removed() {
    let mut catalog = fixture_catalog();
    let other_id = "rm_00000000000000000000000009";
    catalog.rooms[0].name = Some("Named fixture".into());
    catalog.rooms.push(standard_room(other_id.into(), Some("Other".into()), None));
    let mut f = Fixture::new(catalog).await;
    let closed = tokio::spawn({ let host = f.host.clone(); async move {
        host.tab_close_with_visibility(TabCloseParams { tab_id: PARENT.into(), request_id: None }, false).await
    }});
    let kill = cascade_kill(&mut f, 10).await;
    f.reply(kill, json!({})).await;
    assert!(!closed.await.unwrap().unwrap().removed_room, "ordinary close retains a named room");
    let outbox = Arc::new(PluginOutbox::default());
    {
        let mut st = f.host.lock();
        st.ops.plugin.topology = visible_topology(&st.catalog);
        st.ops.plugin.instances.insert(1, PluginSub { topics: vec![PluginEventTopic::Room], outbox: outbox.clone() });
    }
    let upload = |room_id: &str| RoomUpdateParams {
        room_id: room_id.into(), name: None,
        icon: Some(RoomIconPatch::Set { mime: "image/png".into(), data_b64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==".into() }),
    };
    let mut digest = String::new();
    for id in [VISIBLE, other_id] {
        let staged = f.host.stage_room_update(f.host.plan_room_update(id).unwrap(), &upload(id)).unwrap();
        digest = f.host.finish_room_update(staged, || Ok(())).unwrap().unwrap().room.icon.unwrap().sha256;
    }
    let blob = f.root.join("room-icons").join(format!("{digest}.png"));
    let deleted = f.host.room_delete(delete_params(VISIBLE, &[])).await.unwrap();
    assert!(deleted.deleted && deleted.closed_tab_ids.is_empty());
    assert!(blob.exists(), "shared icon still referenced");
    let line = outbox.next(&mut 0).unwrap();
    assert!(String::from_utf8(line).unwrap().contains("removed"));
    assert!(f.host.room_delete(delete_params(other_id, &[])).await.unwrap().deleted);
    assert!(!blob.exists(), "unreferenced icon swept");
    assert!(fs::read_to_string(f.root.join("host.log")).unwrap().contains(&format!("room_delete {VISIBLE}")));
}

fn delete_params(room: &str, tabs: &[&str]) -> RoomDeleteParams {
    RoomDeleteParams {
        host_id: "test".into(), room_id: room.into(),
        expected_tab_ids: tabs.iter().map(|id| (*id).into()).collect(), request_id: format!("delete-{room}"),
    }
}

#[tokio::test]
async fn room_delete_closes_scoped_roots_and_descendants_without_touching_worktree() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let worktree = f.root.join("worktree");
    fs::create_dir(&worktree).unwrap();
    fs::write(worktree.join(".git"), "gitdir: ../common/worktrees/fixture").unwrap();
    fs::write(worktree.join("work"), "keep me").unwrap();
    {
        let mut st = f.host.lock();
        let room = &mut st.catalog.rooms[0];
        let repo = AttachedRepoRecord {
            id: "repo_0000000000000001".into(), common_dir: f.root.join("common").display().to_string(), label: "Repo".into(),
        };
        let mut scoped = running_tab(SECOND, 12, None);
        scoped.worktree_scope = Some(WorktreeScope { repo_id: repo.id.clone(), worktree_path: worktree.display().to_string() });
        room.repos.push(repo);
        room.tabs.push(scoped);
        st.catalog.rooms[1].tabs.extend([
            running_tab(GRANDCHILD, 13, Some(CHILD.into())),
            running_tab(OTHER, 14, Some(SECOND.into())),
            running_tab(UNRELATED, 15, None),
        ]);
        st.ops.in_flight_restarts.insert(OTHER.into());
    }
    let args = delete_params(VISIBLE, &[SECOND, PARENT]);
    let staged_update = f.host.stage_room_update(f.host.plan_room_update(VISIBLE).unwrap(), &RoomUpdateParams {
        room_id: VISIBLE.into(), name: Some(RoomNamePatch::Set { name: Some("staged".into()) }), icon: None,
    }).unwrap();
    let task = tokio::spawn({ let host = f.host.clone(); let args = args.clone(); async move { host.room_delete(args).await } });
    let first_kill = cascade_kill(&mut f, 10).await;
    assert!(f.host.room_delete(args.clone()).await.unwrap_err().message.contains("already in flight"));
    let other_id = RoomDeleteParams { request_id: "other".into(), ..args.clone() };
    assert_eq!(f.host.room_delete(other_id).await.unwrap_err().message, "room delete in flight");
    let rename = f.host.room_rename(RoomRenameParams { room_id: VISIBLE.into(), name: Some("new".into()) });
    let layout = f.host.room_set_layout(RoomSetLayoutParams { room_id: VISIBLE.into(), layout: None });
    let move_in = f.host.tab_move(TabMoveParams { tab_id: UNRELATED.into(), target: SessionMoveTarget::ExistingRoom { room_id: VISIBLE.into() } });
    let create = f.host.tab_create(parse(json!({"room_id": VISIBLE, "cols": 80, "rows": 24})).unwrap()).await;
    let split = f.host.tab_split(parse(json!({"anchor_tab_id": PARENT, "axis": "horizontal", "cols": 80, "rows": 24})).unwrap()).await;
    for message in [rename.unwrap_err().message, layout.unwrap_err().message, move_in.unwrap_err().message,
        create.unwrap_err().message, split.unwrap_err().message,
        f.host.plan_room_update(VISIBLE).err().unwrap().message,
        f.host.finish_room_update(staged_update, || Ok(())).unwrap_err().message]
    {
        assert_eq!(message, "room delete in flight");
    }
    f.reply(first_kill, json!({})).await;
    for pty in [12, 11, 13] {
        let kill = cascade_kill(&mut f, pty).await;
        f.reply(kill, json!({})).await;
    }
    let result = task.await.unwrap().unwrap();
    assert!(result.deleted && result.failed_tabs.is_empty());
    assert_eq!(result.closed_tab_ids, [PARENT, SECOND]);
    assert_eq!(result.descendants.iter().map(|child| (child.tab_id.as_str(), child.skip_reason)).collect::<Vec<_>>(),
        [(CHILD, None), (OTHER, Some(CascadeSkipReason::Busy)), (GRANDCHILD, None)]);
    assert_eq!(f.host.room_delete(args.clone()).await.unwrap(), result);
    assert!(f.host.room_delete(RoomDeleteParams { expected_tab_ids: vec![], ..args }).await.unwrap_err().message.contains("different parameters"));
    assert!(f.host.lookup_tab_any(UNRELATED).is_ok());
    assert_eq!(fs::read_to_string(worktree.join("work")).unwrap(), "keep me");
    assert_eq!(fs::read_to_string(worktree.join(".git")).unwrap(), "gitdir: ../common/worktrees/fixture");
    assert!(f.host.lock().catalog.rooms.iter().all(|room| room.id != VISIBLE));
}

#[tokio::test]
async fn room_delete_validation_and_partial_root_failure_keep_room() {
    let mut catalog = fixture_catalog();
    catalog.rooms[0].tabs.push(running_tab(SECOND, 12, None));
    let mut f = Fixture::new(catalog).await;
    let args = delete_params(VISIBLE, &[PARENT, SECOND]);
    for (input, kind) in [
        (RoomDeleteParams { request_id: "".into(), ..args.clone() }, ErrorKind::InvalidParams),
        (RoomDeleteParams { request_id: "é".repeat(129), ..args.clone() }, ErrorKind::InvalidParams),
        (RoomDeleteParams { host_id: "wrong".into(), ..args.clone() }, ErrorKind::Conflict),
        (delete_params("missing", &[]), ErrorKind::NotFound),
        (delete_params(BACKGROUND, &[CHILD]), ErrorKind::PermissionDenied),
    ] {
        assert_eq!(f.host.room_delete(input).await.unwrap_err().data.kind, kind);
    }
    let mismatch = f.host.room_delete(delete_params(VISIBLE, &[PARENT])).await.unwrap_err();
    assert_eq!(mismatch.data.code.as_deref(), Some("room_membership_changed"));
    f.host.lock().ops.in_flight_restarts.insert(SECOND.into());
    assert!(f.host.room_delete(args.clone()).await.unwrap_err().message.contains("lifecycle"));
    f.host.lock().ops.in_flight_restarts.clear();
    let task = tokio::spawn({ let host = f.host.clone(); let args = args.clone(); async move { host.room_delete(args).await } });
    let first = cascade_kill(&mut f, 10).await;
    f.respond(Response::err(first.id, internal("é".repeat(1024)))).await;
    let second = cascade_kill(&mut f, 12).await;
    f.reply(second, json!({})).await;
    let result = task.await.unwrap().unwrap();
    assert!(!result.deleted);
    assert_eq!(result.closed_tab_ids, [SECOND]);
    assert_eq!(result.failed_tabs[0].tab_id, PARENT);
    assert_eq!(result.failed_tabs[0].error.len(), CLOSE_CASCADE_ERROR_BYTES);
    assert_eq!(result.descendants[0].skip_reason, Some(CascadeSkipReason::AncestorFailed));
    assert_eq!(f.host.room_delete(args).await.unwrap(), result);
    assert_eq!(f.host.lock().catalog.rooms[0].tabs.len(), 1);
}

#[tokio::test]
async fn room_delete_single_cancel_drains_deferred_exit_and_replays_uncertain() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let args = delete_params(VISIBLE, &[PARENT]);
    let task = tokio::spawn({ let host = f.host.clone(); let args = args.clone(); async move { host.room_delete(args).await } });
    let _kill = cascade_kill(&mut f, 10).await;
    f.event(natural_exit(PARENT, 10)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(f.host.room_delete(args).await.unwrap_err().message.contains("uncertain"));
    tokio::time::timeout(Duration::from_secs(2), async {
        while f.host.lookup_tab_any(PARENT).unwrap().pty_id.is_some() { tokio::task::yield_now().await; }
    }).await.unwrap();
    assert!(f.host.lock().ops.in_flight_room_deletes.is_empty());
    let result = f.host.room_delete(RoomDeleteParams { request_id: "fresh-confirmation".into(), ..delete_params(VISIBLE, &[PARENT]) }).await.unwrap();
    assert!(result.deleted);
    assert!(result.descendants.is_empty(), "exited root does not cascade");
}

fn cascade() -> TabCloseCascadeParams {
    TabCloseCascadeParams {
        host_id: "test".into(),
        request_id: "approved-batch".into(),
        parent: approved(PARENT),
    }
}

fn start_cascade(f: &Fixture) -> tokio::task::JoinHandle<Result<TabCloseCascadeResult, RpcError>> {
    let host = f.host.clone();
    tokio::spawn(async move { host.tab_close_cascade(cascade()).await })
}

async fn cascade_kill(f: &mut Fixture, id: u32) -> Request {
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], id);
    kill
}

#[tokio::test]
async fn cascade_parent_validation_does_not_reserve_or_kill() {
    let f = Fixture::new(fixture_catalog()).await;
    let params = cascade();
    for (params, kind) in [
        (TabCloseCascadeParams { request_id: " ".into(), ..params.clone() }, ErrorKind::InvalidParams),
        (TabCloseCascadeParams { request_id: "é".repeat(129), ..params.clone() }, ErrorKind::InvalidParams),
        (TabCloseCascadeParams { host_id: "other".into(), ..params.clone() }, ErrorKind::Conflict),
        (TabCloseCascadeParams { parent: CloseTargetRef { run_generation: 0, ..params.parent.clone() }, ..params.clone() }, ErrorKind::InvalidParams),
        (TabCloseCascadeParams { parent: CloseTargetRef { run_generation: 2, ..params.parent.clone() }, ..params.clone() }, ErrorKind::Conflict),
    ] {
        let error = f.host.tab_close_cascade(params).await.unwrap_err();
        assert_eq!(error.data.kind, kind);
    }
    for expected in ["in flight", "no longer running", "non-plugin parent"] {
        {
            let mut st = f.host.lock();
            let parent = &mut st.catalog.rooms[0].tabs[0];
            match expected {
                "in flight" => { st.ops.in_flight_restarts.insert(PARENT.into()); }
                "no longer running" => { parent.pty_id = None; st.ops.in_flight_restarts.clear(); }
                _ => { parent.plugin_origin = Some(PluginTabOrigin::ReverseRpc {
                    plugin_name: "test".into(), source_digest: "a".repeat(64),
                }); }
            }
        }
        let error = f.host.tab_close_cascade(params.clone()).await.unwrap_err();
        assert!(error.message.contains(expected), "{error:?}");
    }
    let st = f.host.lock();
    assert!(st.ops.in_flight_closes.is_empty());
    assert!(st.ops.close_cascade_requests.requests.is_empty());
}

#[tokio::test]
async fn cascade_snapshot_has_barriers_and_is_not_rescanned() {
    let mut catalog = fixture_catalog();
    for (id, pty, parent) in [
        (GRANDCHILD, 12, CHILD), (SECOND, 13, PARENT), (PROMOTED, 14, PARENT),
        (REMOTE, 15, PARENT), (OVERLAY, 16, PARENT), (DEPARTED, 17, PARENT),
        (OTHER, 18, PARENT),
    ] {
        let mut tab = running_tab(id, pty, Some(parent.into()));
        match id {
            CHILD | SECOND => tab.parent_host_id = Some("test".into()),
            REMOTE => tab.parent_host_id = Some("remote".into()),
            OVERLAY => tab.plugin_origin = Some(PluginTabOrigin::ReverseRpc {
                plugin_name: "test".into(), source_digest: "a".repeat(64),
            }),
            DEPARTED => tab.pty_id = None,
            _ => {}
        }
        catalog.rooms[1].tabs.push(tab);
    }
    let barrier_leaves: Vec<_> = [PROMOTED, REMOTE, OVERLAY, DEPARTED, OTHER].into_iter()
        .enumerate().map(|(i, parent)| running_tab(&format!("ses_{:026}", 20 + i), 20 + i as u32, Some(parent.into())))
        .collect();
    catalog.rooms[1].tabs.extend(barrier_leaves.clone());
    let mut f = Fixture::new(catalog).await;
    f.host.tab_move(promote(PROMOTED)).unwrap();
    f.host.lock().ops.in_flight_restarts.insert(OTHER.into());
    let host = f.host.clone();
    let create = tokio::spawn(async move {
        host.session_local(
            "host.session_create", json!({}),
            &Caller { session_id: PARENT.into(), host_id: "test".into(), is_remote: false },
        ).await.unwrap()
    });
    let list = f.expect("pty.list").await;
    f.reply(list, json!({"ptys": []})).await;
    let spawn = f.expect("pty.spawn").await;
    let task = start_cascade(&f);
    let parent = cascade_kill(&mut f, 10).await;
    assert!(f.host.tab_move(promote(CHILD)).unwrap_err().message.contains("in flight"));
    assert!(f.host.tab_close_cascade(cascade()).await.unwrap_err().message.contains("in flight"));
    f.reply(spawn, json!({"pty_id": 40, "pid": 140})).await;
    let late = create.await.unwrap()["session"]["session_id"].as_str().unwrap().to_owned();
    assert_eq!(f.host.lookup_tab_any(&late).unwrap().parent_session_id.as_deref(), Some(PARENT));
    f.reply(parent, json!({})).await;
    for pty in [11, 13, 12] {
        let kill = cascade_kill(&mut f, pty).await;
        f.reply(kill, json!({})).await;
    }
    let result = task.await.unwrap().unwrap();
    assert!(result.removed_room);
    assert_eq!(result.descendants.iter().map(|c| (c.tab_id.as_str(), c.skip_reason)).collect::<Vec<_>>(), [
        (CHILD, None), (SECOND, None), (OTHER, Some(CascadeSkipReason::Busy)), (GRANDCHILD, None),
    ]);
    assert_eq!(f.host.tab_close_cascade(cascade()).await.unwrap(), result);
    let mut different = cascade();
    different.parent = approved(OTHER);
    assert!(f.host.tab_close_cascade(different).await.unwrap_err().message.contains("different parameters"));
    for id in [PROMOTED, REMOTE, OVERLAY, DEPARTED, OTHER, &late].into_iter()
        .chain(barrier_leaves.iter().map(|tab| tab.id.as_str()))
    {
        assert!(f.host.lookup_tab_any(id).is_ok(), "{id}");
    }
    for id in [PARENT, CHILD, SECOND, GRANDCHILD] {
        assert!(f.host.lookup_tab_any(id).is_err(), "{id}");
    }
}

#[tokio::test]
async fn cascade_propagates_failed_branch_and_reconciles_deferred_exits() {
    for deferred in [true, false] {
        let mut catalog = fixture_catalog();
        for (id, pty, parent) in [
            (SECOND, 12, PARENT), (GRANDCHILD, 13, CHILD), (OTHER, 14, GRANDCHILD),
            (FAILED, 15, SECOND),
        ] {
            catalog.rooms[1].tabs.push(running_tab(id, pty, Some(parent.into())));
        }
        let mut f = Fixture::new(catalog).await;
        let task = start_cascade(&f);
        let parent = cascade_kill(&mut f, 10).await;
        f.event(natural_exit(SECOND, 12)).await;
        if deferred {
            f.event(natural_exit(GRANDCHILD, 13)).await;
        }
        f.reply(parent, json!({})).await;
        let child = cascade_kill(&mut f, 11).await;
        f.respond(Response::err(child.id, internal("é".repeat(CLOSE_CASCADE_ERROR_BYTES)))).await;
        if deferred {
            let notice = f.expect("session.send").await;
            assert_eq!(notice.params["to_session_id"], CHILD);
            f.reply(notice, json!({})).await;
        }
        let sibling_leaf = cascade_kill(&mut f, 15).await;
        f.reply(sibling_leaf, json!({})).await;
        let result = task.await.unwrap().unwrap();
        use CascadeSkipReason::*;
        use ChildCloseStatus::*;
        assert_eq!(result.descendants.iter().map(|c| (c.tab_id.as_str(), c.status, c.skip_reason)).collect::<Vec<_>>(), [
            (CHILD, Failed, None),
            (SECOND, Skipped, Some(AlreadyEnded)),
            (GRANDCHILD, Skipped, Some(if deferred { AlreadyEnded } else { AncestorFailed })),
            (FAILED, Ended, None),
            (OTHER, Skipped, Some(AncestorFailed)),
        ]);
        assert_eq!(result.descendants[0].error.as_ref().unwrap().len(), CLOSE_CASCADE_ERROR_BYTES);
        assert_eq!(f.host.lookup_tab_any(GRANDCHILD).is_err(), deferred);
        assert!(f.host.lookup_tab_any(OTHER).is_ok());
        let st = f.host.lock();
        assert!(st.ops.in_flight_closes.is_empty());
        assert!(st.ops.deferred_exits.is_empty());
    }
}

#[tokio::test]
async fn cascade_failure_or_cancellation_drains_exits_and_blocks_new_ids() {
    for cancel in [false, true] {
        let mut catalog = fixture_catalog();
        catalog.rooms[1].tabs.push(running_tab(OTHER, 12, Some(PARENT.into())));
        let mut f = Fixture::new(catalog).await;
        // Same request ID in the legacy namespace must be untouched by cascade cancellation.
        let batch = close_batch(&[]);
        f.host.lock().ops.close_batch_requests.insert(batch.request_id.clone(), CloseBatchRequestState::InFlight(batch));
        let task = start_cascade(&f);
        let kill = cascade_kill(&mut f, 10).await;
        f.event(natural_exit(CHILD, 11)).await;
        let task = if cancel {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            None
        } else {
            f.respond(Response::err(kill.id, internal("parent kill refused"))).await;
            Some(task)
        };
        let notice = f.expect("session.send").await;
        assert_eq!(notice.params["to_session_id"], PARENT);
        assert!(f.host.tab_close_cascade(TabCloseCascadeParams { request_id: "new".into(), ..cascade() })
            .await.unwrap_err().message.contains(if cancel { "uncertain" } else { "in flight" }));
        f.reply(notice, json!({})).await;
        if let Some(task) = task {
            let error = task.await.unwrap().unwrap_err();
            assert!(error.message.contains("no descendant close requests sent"));
        } else {
            tokio::time::timeout(Duration::from_secs(2), async {
                while f.host.lock().ops.in_flight_closes.contains(CHILD) {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
        }
        assert!(f.host.tab_close_cascade(cascade()).await.unwrap_err().message.contains("uncertain"));
        for i in 0..4 {
            assert!(f.host.tab_close_cascade(TabCloseCascadeParams { request_id: format!("retry-{i}"), ..cascade() })
                .await.unwrap_err().message.contains("uncertain"));
        }
        assert!(f.host.lookup_tab_any(CHILD).is_err());
        assert!(f.host.lookup_tab_any(OTHER).is_ok());
        let st = f.host.lock();
        assert!(st.ops.in_flight_closes.is_empty());
        assert!(st.ops.deferred_exits.is_empty());
        assert_eq!(st.ops.close_cascade_requests.requests.len(), 1);
        assert!(matches!(st.ops.close_batch_requests.get(&cascade().request_id), Some(CloseBatchRequestState::InFlight(_))));
    }
}

#[tokio::test]
async fn cascade_bounded_snapshot_handles_wide_deep_and_root_cycles() {
    for deep in [true, false] {
        let mut catalog = fixture_catalog();
        let mut parent = catalog.rooms[0].tabs.pop().unwrap();
        parent.parent_session_id = Some(if deep { CHILD } else { PARENT }.into());
        if deep {
            // Make the root a hidden member of a cycle (the root is not a descendant).
            catalog.rooms[1].tabs.push(parent);
        } else {
            catalog.rooms[0].tabs.push(parent);
        }
        let mut previous = CHILD.to_owned();
        for i in 0..MAX_BACKGROUND_TABS - 1 {
            let id = format!("ses_{:026}", i + 50);
            catalog.rooms[1].tabs.push(running_tab(&id, i as u32 + 50, Some(if deep { &previous } else { PARENT }.to_owned())));
            previous = id;
        }
        let f = Fixture::new(catalog).await;
        let mut st = f.host.lock();
        let (outcomes, reserved) = cascade_descendants(&st, [PARENT], "test").unwrap();
        assert_eq!(outcomes.len(), MAX_BACKGROUND_TABS);
        assert_eq!(reserved.len(), MAX_BACKGROUND_TABS);
        assert_eq!(outcomes.first().unwrap().tab_id, CHILD);
        assert_eq!(outcomes.last().unwrap().tab_id, previous);
        st.catalog.rooms[1].tabs.push(running_tab(OTHER, 199, Some(previous)));
        assert!(cascade_descendants(&st, [PARENT], "test").is_err());
    }
}

#[test]
fn cascade_cache_is_fifo_and_preserves_active_requests_with_bounded_admission() {
    use CloseCascadeState::*;
    let mut cache = CloseCascadeCache::default();
    let mut catalog = fixture_catalog();
    for i in 0..CLOSE_CASCADE_CACHE_LIMIT {
        let tab = running_tab(&format!("ses_{:026}", i + 50), 500 + i as u32, None);
        let params = TabCloseCascadeParams { request_id: format!("active-{i}"), parent: approved(&tab.id), ..cascade() };
        catalog.rooms[0].tabs.push(tab);
        cache.admit(&catalog, &params.parent).unwrap();
        cache.requests.insert(params.request_id.clone(), (params, if i == 0 { InFlight } else { Uncertain("unknown".into()) }));
    }
    assert!(cache.admit(&catalog, &approved(PARENT)).unwrap_err().message.contains("too many"));
    for i in 0..=CLOSE_CASCADE_CACHE_LIMIT {
        let params = TabCloseCascadeParams { request_id: format!("completed-{i}"), ..cascade() };
        let id = params.request_id.clone();
        cache.requests.insert(id.clone(), (params, InFlight));
        cache.complete(id, TabCloseCascadeResult { removed_room: true, descendants: vec![] });
    }
    assert!(!cache.requests.contains_key("completed-0"));
    assert_eq!(cache.completed.len(), CLOSE_CASCADE_CACHE_LIMIT);
    assert!(matches!(cache.requests["active-0"].1, InFlight));
    assert!(matches!(cache.requests["active-1"].1, Uncertain(_)));
    assert!(matches!(cache.requests["completed-1"].1, Completed(_)));
    catalog.rooms[0].tabs[2].run_generation += 1;
    cache.admit(&catalog, &approved(PARENT)).unwrap();
    assert!(cache.requests.contains_key("active-0"));
    assert!(!cache.requests.contains_key("active-1"));
    assert!(cache.requests.contains_key("active-2"));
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
