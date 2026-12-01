use super::*;
use crate::resume_policy::RecoveryState;
use crate::resume_store::{Binding, ResumeAdapter, ResumeStore};

const ID: &str = "private-conversation-fixture";
const SCOPE: &str = "private-store-fixture";
const NONCE: &str = "private-invocation-fixture";

fn bind(token: &str, cwd: &str, nonce: &str) -> SessionBindAgentParams {
    SessionBindAgentParams {
        session_token: token.into(),
        provider: "pi".into(),
        conversation_id: ID.into(),
        canonical_cwd: cwd.into(),
        store_scope: Some(SCOPE.into()),
        launch_mode: AgentLaunchMode::InteractiveShell,
        invocation_nonce: nonce.into(),
    }
}

fn cwd(f: &Fixture) -> String {
    f.root.canonicalize().unwrap().to_str().unwrap().into()
}

fn clean(value: Value) {
    let text = value.to_string();
    for marker in [
        ID,
        SCOPE,
        NONCE,
        "conversation_id",
        "invocation_nonce",
        "store_scope",
        "canonical_cwd",
    ] {
        assert!(!text.contains(marker), "binding data exposed");
    }
}

struct MockAdapter;
impl ResumeAdapter for MockAdapter {
    fn supports(&self, mode: AgentLaunchMode) -> bool {
        mode == AgentLaunchMode::InteractiveShell
    }
    fn strict_open_argv(&self, binding: &Binding, _: &TabRecord) -> Option<Vec<String>> {
        (binding.conversation_id == ID && binding.store_scope.as_deref() == Some(SCOPE))
            .then(|| vec!["/fixture/strict-open".into(), ID.into()])
    }
}

fn params(rev: u64) -> TabResumeParams {
    TabResumeParams {
        tab_id: PARENT.into(),
        expected_run_generation: 1,
        expected_binding_rev: rev,
        cols: 90,
        rows: 27,
        default_size: false,
        trigger: ResumeTrigger::Manual,
        recovery_epoch: None,
    }
}

fn token(host: &HostService, id: &str) -> String {
    host.lock().tokens.issue(id, 1).unwrap()
}

#[tokio::test]
async fn binding_is_private_self_only_and_revision_never_reused() {
    let f = Fixture::new(fixture_catalog()).await;
    let cwd = cwd(&f);
    let token = token(&f.host, PARENT);
    let mut p = bind(&token, &cwd, NONCE);
    for invalid in [
        bind("invalid", &cwd, NONCE),
        bind(&token, ".", NONCE),
        bind(&token, &cwd, ""),
        SessionBindAgentParams {
            provider: "not-a-provider".into(),
            ..p.clone()
        },
        SessionBindAgentParams {
            conversation_id: " ".into(),
            ..p.clone()
        },
        bind(&token, &format!("{cwd}/."), NONCE),
    ] {
        assert!(f.host.bind_agent(invalid).is_err());
    }
    assert!(!f.host.paths.resume_file().exists());
    let (tx, mut events) = mpsc::unbounded_channel();
    f.host.catalog_subscribe(1, 2, tx);
    let first = f.host.bind_agent(p.clone()).unwrap().resume;
    // No fixture adapter is registered here; retain the wire fallback.
    assert_eq!(first.availability, ResumeAvailability::ManualPickerOnly);
    assert!(first.reason.is_none());
    assert!(f.host.lookup_tab_any(CHILD).unwrap().resume.is_none());
    clean(serde_json::from_slice(&events.recv().await.unwrap()).unwrap());
    clean(json!(f.host.plugin_snapshot(1, |s| s)));
    clean(serde_json::from_slice(&std::fs::read(&f.host.paths.catalog_file).unwrap()).unwrap());
    let path = f.host.paths.resume_file();
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert!(bytes.contains(ID) && bytes.contains(NONCE) && bytes.contains(SCOPE));
    assert!(!bytes.contains(&token));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(ResumeStore::load(&path, "wrong-host").is_err());

    let unbind = |nonce: &str| SessionUnbindAgentParams {
        session_token: token.clone(),
        invocation_nonce: Some(nonce.into()),
    };
    p.invocation_nonce = "new-nonce".into();
    let second = f.host.bind_agent(p.clone()).unwrap().resume;
    assert!(second.binding_rev > first.binding_rev);
    assert!(!f.host.unbind_agent(unbind(NONCE)).unwrap().unbound);
    let exclude = |rev, excluded| TabSetResumeExcludedParams {
        tab_id: PARENT.into(),
        expected_run_generation: 1,
        expected_binding_rev: rev,
        auto_resume_excluded: excluded,
    };
    assert!(
        f.host
            .set_resume_excluded(exclude(first.binding_rev, true))
            .is_err()
    );
    assert!(
        f.host
            .set_resume_excluded(exclude(second.binding_rev, true))
            .unwrap()
            .resume
            .auto_resume_excluded
    );
    assert!(f.host.unbind_agent(unbind("new-nonce")).unwrap().unbound);
    assert!(f.host.lookup_tab_any(PARENT).unwrap().resume.is_none());
    f.host.lock().resume = ResumeStore::load(&path, "test").unwrap();
    let third = f.host.bind_agent(p.clone()).unwrap().resume;
    assert!(third.binding_rev > second.binding_rev && third.auto_resume_excluded);
    f.host.lock().tokens.revoke(PARENT, 1);
    assert!(f.host.bind_agent(p).is_err());
    assert!(f.host.unbind_agent(unbind("new-nonce")).is_err());
}

#[tokio::test]
async fn resume_guards_and_mock_spawn_then_default_shell_restart() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let cwd = cwd(&f);
    let mut adapters = std::mem::take(&mut Arc::get_mut(&mut f.host).unwrap().resume_adapters);
    adapters.0.insert("pi", Box::new(MockAdapter));
    Arc::get_mut(&mut f.host).unwrap().resume_adapters = adapters;
    let host = f.host.clone();
    let old_token = token(&host, PARENT);
    let rev = host
        .bind_agent(bind(&old_token, &cwd, NONCE))
        .unwrap()
        .resume
        .binding_rev;
    let other = token(&host, CHILD);
    host.bind_agent(bind(&other, &cwd, NONCE)).unwrap();
    // A denied launch may query the terminal, but must never call pty.spawn or pty.kill.
    macro_rules! deny {
        ($p:expr, $live:expr, $message:expr) => {{
            let call = host.tab_resume($p, || true);
            let supply = async { let list = f.expect("pty.list").await; f.reply(list, json!({"ptys": $live})).await; };
            let (result, ()) = tokio::join!(call, supply);
            assert!(result.unwrap_err().message.contains($message));
            assert!(tokio::time::timeout(Duration::from_millis(10), f.peer.fill_buf()).await.is_err());
        }};
    }
    deny!(params(rev), Vec::<Value>::new(), "not a stopped");
    {
        let mut st = host.lock();
        let tab = &mut st.catalog.rooms[0].tabs[0];
        tab.runtime = TabRuntimeState::StoppedAfterReboot;
        tab.pty_id = None;
    }
    deny!(params(rev), Vec::<Value>::new(), "already has a live");
    {
        let mut st = host.lock();
        let child = &mut st.catalog.rooms[1].tabs[0];
        child.runtime = TabRuntimeState::StoppedAfterReboot;
        child.pty_id = None;
    }
    let child_rev = host
        .lookup_tab_any(CHILD)
        .unwrap()
        .resume
        .unwrap()
        .binding_rev;
    deny!(
        TabResumeParams {
            tab_id: CHILD.into(),
            ..params(child_rev)
        },
        Vec::<Value>::new(),
        "not a stopped"
    );
    deny!(params(rev + 1), Vec::<Value>::new(), "binding changed");
    deny!(
        TabResumeParams {
            expected_run_generation: 9,
            ..params(rev)
        },
        Vec::<Value>::new(),
        "generation changed"
    );
    let live = json!([{ "pty_id": 99, "pid": 200, "session_id": PARENT, "run_generation": 2,
        "title":"", "cols":90, "rows":27 }]);
    deny!(params(rev), live, "not a stopped");
    host.lock().catalog.rooms[0].tabs[0].plugin_origin = Some(PluginTabOrigin::ReverseRpc {
        plugin_name: "fixture".into(),
        source_digest: "test".into(),
    });
    deny!(params(rev), Vec::<Value>::new(), "not a stopped");
    host.lock().catalog.rooms[0].tabs[0].plugin_origin = None;
    {
        let mut st = host.lock();
        st.resume.bindings.get_mut(PARENT).unwrap().conversation_id = "missing".into();
    }
    deny!(params(rev), Vec::<Value>::new(), "could not be verified");
    {
        let mut st = host.lock();
        st.resume.bindings.get_mut(PARENT).unwrap().conversation_id = ID.into();
        st.resume.bindings.get_mut(PARENT).unwrap().canonical_cwd = format!("{cwd}/missing");
    }
    deny!(
        params(rev),
        Vec::<Value>::new(),
        "working directory is unavailable"
    );
    host.lock()
        .resume
        .bindings
        .get_mut(PARENT)
        .unwrap()
        .canonical_cwd = cwd.clone();
    let mut automatic = params(rev);
    automatic.trigger = ResumeTrigger::LazyOnSelect;
    assert!(host.tab_resume(automatic, || true).await.is_err());

    let resume = host.tab_resume(params(rev), || true);
    let terminal = async {
        let list = f.expect("pty.list").await;
        f.reply(list, json!({"ptys":[]})).await;
        let spawn = f.expect("pty.spawn").await;
        assert_eq!(spawn.params["argv"], json!(["/fixture/strict-open", ID]));
        assert_eq!(spawn.params["cwd"], cwd);
        assert_eq!(spawn.params["run_generation"], 2);
        assert_eq!(spawn.params["session_id"], PARENT);
        let new_token = spawn.params["env"]["DDG_SESSION_TOKEN"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(old_token, new_token);
        assert!(
            host.set_resume_excluded(TabSetResumeExcludedParams {
                tab_id: PARENT.into(),
                expected_run_generation: 1,
                expected_binding_rev: rev,
                auto_resume_excluded: true
            })
            .is_err()
        );
        let competing = host.tab_resume(params(rev), || true);
        let list = async {
            let list = f.expect("pty.list").await;
            f.reply(list, json!({"ptys":[]})).await;
        };
        let (denied, ()) = tokio::join!(competing, list);
        assert!(denied.is_err());
        f.reply(spawn, json!({"pty_id":22,"pid":122})).await;
        new_token
    };
    let (result, new_token) = tokio::join!(resume, terminal);
    let result = result.unwrap();
    assert_eq!(result.tab.executor, ExecutorSpec::DefaultShell);
    assert_eq!(result.tab.run_generation, 2);
    assert!(result.tab.resume.as_ref().unwrap().binding_rev > rev);
    clean(json!(result));
    clean(json!(host.plugin_snapshot(1, |s| s)));
    assert!(host.bind_agent(bind(&old_token, &cwd, NONCE)).is_err());
    assert_eq!(
        host.lock()
            .tokens
            .verify(&new_token)
            .unwrap()
            .run_generation,
        2
    );

    let restart = host.tab_restart_with_visibility(
        TabRestartParams {
            tab_id: PARENT.into(),
            cols: 90,
            rows: 27,
            default_size: false,
        },
        false,
    );
    let terminal = async {
        let kill = f.expect("pty.kill").await;
        f.reply(kill, json!({"exit_code":0})).await;
        let spawn = f.expect("pty.spawn").await;
        assert!(spawn.params["argv"].is_null());
        assert_eq!(spawn.params["run_generation"], 3);
        f.reply(spawn, json!({"pty_id":23,"pid":123})).await;
    };
    let (result, ()) = tokio::join!(restart, terminal);
    assert!(result.unwrap().tab.resume.is_none());
    assert!(host.bind_agent(bind(&new_token, &cwd, NONCE)).is_err());
}

#[tokio::test]
async fn durable_policy_epoch_and_empty_batch_rejected() {
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    let defaults = host.resume_policy();
    assert_eq!(defaults.policy, ResumePolicy::DefaultNativeBatch);
    assert_eq!(defaults.hook_consent, ResumeHookConsent::default());
    assert!(!defaults.remote_auto_resume_approved);
    assert!(host.recovery_snapshot().recovery_epoch.is_none());
    let cancel = |epoch: &str| RecoveryCancelParams {
        recovery_epoch: epoch.into(),
    };
    assert!(host.recovery_cancel(cancel("unverified")).is_err());
    let start = |epoch: &str| RecoveryStartParams {
        intent: RecoveryStartIntent::Countdown,
        recovery_epoch: epoch.into(),
        targets: vec![],
        cols: 80,
        rows: 24,
        default_size: true,
    };
    assert!(host.recovery_start(start("unverified"), false, || true).is_err());
    {
        let mut st = host.lock();
        st.recovery.observe_boot(Some("first".into()));
        assert!(st.recovery.epoch().is_none());
        st.recovery.observe_boot(Some("second".into()));
    }
    let epoch = host.recovery_snapshot().recovery_epoch.unwrap();
    assert!(host.recovery_start(start(&epoch), false, || true).is_err());
    assert!(host.recovery_cancel(cancel(&epoch)).unwrap().cancelled);
    host.set_resume_policy(ResumePolicySetParams {
        policy: Some(ResumePolicy::Off),
        hook_consent: None,
        remote_auto_resume_approved: None,
    })
    .unwrap();
    let path = host.paths.resume_policy_file();
    let mut loaded = RecoveryState::load(&path, "test").unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    loaded.observe_boot(Some("second".into()));
    assert_eq!(loaded.epoch(), Some(epoch.as_str()));
    assert!(loaded.cancelled);
    host.lock().recovery = loaded.clone();
    assert!(host.recovery_snapshot().cancelled);
    assert_eq!(host.resume_policy().policy, ResumePolicy::Off);
    loaded.observe_boot(None);
    assert!(loaded.epoch().is_none() && loaded.cancelled);
    loaded.observe_boot(Some("second".into()));
    assert!(loaded.cancelled);
    loaded.observe_boot(Some("third".into()));
    assert!(loaded.epoch().is_some() && !loaded.cancelled);
}

struct QueueAdapter;
impl ResumeAdapter for QueueAdapter {
    fn supports(&self, _: AgentLaunchMode) -> bool { true }
    fn strict_open_argv(&self, binding: &Binding, _: &TabRecord) -> Option<Vec<String>> {
        Some(vec!["/fixture/open".into(), binding.conversation_id.clone()])
    }
}

async fn queue_fixture() -> (Fixture, RecoveryStartParams) {
    let mut catalog = fixture_catalog();
    catalog.rooms.truncate(1);
    catalog.rooms[0].tabs = (1..=5).map(|i| {
        let mut tab = running_tab(&format!("ses_{i:026}"), i, None);
        tab.runtime = TabRuntimeState::StoppedAfterReboot;
        tab.pty_id = None;
        tab
    }).collect();
    let mut f = Fixture::new(catalog).await;
    Arc::get_mut(&mut f.host).unwrap().resume_adapters.0.insert("pi", Box::new(QueueAdapter));
    let targets = {
        let mut st = f.host.lock();
        st.recovery.observe_boot(Some("old".into()));
        assert!(st.recovery.observe_boot(Some("current".into())));
        let mut targets = Vec::new();
        for tab in st.catalog.rooms[0].tabs.clone() {
            st.recovery.record_stopped(&tab);
            st.resume.put(tab.id.clone(), Binding {
                provider: "pi".into(), conversation_id: format!("private-{}", tab.id),
                canonical_cwd: cwd(&f), store_scope: None, invocation_nonce: NONCE.into(),
                generation: 1, rev: 0, launch_mode: AgentLaunchMode::Direct,
            }).unwrap();
            targets.push(RecoveryTarget { tab_id: tab.id.clone(), expected_run_generation: 1,
                expected_binding_rev: st.resume.bindings[&tab.id].rev });
        }
        targets
    };
    let recovery_epoch = f.host.recovery_snapshot().recovery_epoch.unwrap();
    (f, RecoveryStartParams { recovery_epoch, intent: RecoveryStartIntent::Countdown,
        targets, cols: 80, rows: 24, default_size: false })
}

fn direct(batch: &RecoveryStartParams, index: usize, trigger: ResumeTrigger) -> TabResumeParams {
    let t = &batch.targets[index];
    TabResumeParams { tab_id: t.tab_id.clone(), expected_run_generation: t.expected_run_generation,
        expected_binding_rev: t.expected_binding_rev, cols: batch.cols, rows: batch.rows,
        default_size: false, trigger, recovery_epoch: Some(batch.recovery_epoch.clone()) }
}

async fn wave(f: &mut Fixture) -> [Request; 2] {
    let first = f.expect("pty.list").await;
    let second = f.expect("pty.list").await;
    f.reply(first, json!({"ptys":[]})).await;
    f.reply(second, json!({"ptys":[]})).await;
    [f.expect("pty.spawn").await, f.expect("pty.spawn").await]
}

async fn no_terminal_request(f: &mut Fixture) {
    assert!(tokio::time::timeout(Duration::from_millis(25), f.peer.fill_buf()).await.is_err());
}

fn policy(host: &HostService, value: ResumePolicy) {
    host.set_resume_policy(ResumePolicySetParams { policy: Some(value), hook_consent: None,
        remote_auto_resume_approved: None }).unwrap();
}

#[tokio::test]
async fn recovery_four_starts_two_slots_and_duplicate_clients() {
    let (mut f, batch) = queue_fixture().await;
    let host = f.host.clone();
    host.lock().resume.excluded.insert(batch.targets[4].tab_id.clone());
    assert_eq!(host.recovery_start(batch.clone(), false, || true).unwrap().queued_tab_ids.len(), 4);
    assert!(host.recovery_start(batch.clone(), false, || true).is_err());
    let wave1 = wave(&mut f).await;
    assert_eq!(host.recovery_slots.available_permits(), 0);
    let manual_client = host.clone();
    let p = direct(&batch, 4, ResumeTrigger::NativeBatch);
    let call = tokio::spawn(async move { manual_client.resume_one(p, false, &|| true, None).await });
    no_terminal_request(&mut f).await;
    for (i, spawn) in wave1.into_iter().enumerate() {
        f.reply(spawn, json!({"pty_id":30+i,"pid":130+i})).await;
    }
    let wave2 = wave(&mut f).await;
    no_terminal_request(&mut f).await;
    for (i, spawn) in wave2.into_iter().enumerate() {
        f.reply(spawn, json!({"pty_id":32+i,"pid":132+i})).await;
    }
    let _done = host.recovery_batch.acquire().await.unwrap();
    assert!(call.await.unwrap().is_err());
    assert_eq!(host.recovery_slots.available_permits(), 2);
    assert_eq!(host.recovery_snapshot().candidates.len(), 1);
    no_terminal_request(&mut f).await;
}

#[tokio::test]
async fn recovery_cancel_disconnect_and_failure_stop_the_tail() {
    for mode in ["cancel", "disconnect", "failure"] {
        let (mut f, batch) = queue_fixture().await;
        let host = f.host.clone();
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let peer = connected.clone();
        host.recovery_start(batch.clone(), false, move || peer.load(Ordering::Acquire)).unwrap();
        // Pause both workers before dispatch: cancellation must reach even work
        // that has already acquired a slot and asked Core for its live list.
        let a = f.expect("pty.list").await;
        let b = f.expect("pty.list").await;
        if mode == "cancel" {
            host.recovery_cancel(RecoveryCancelParams { recovery_epoch: batch.recovery_epoch.clone() }).unwrap();
        }
        f.reply(a, json!({"ptys":[]})).await;
        f.reply(b, json!({"ptys":[]})).await;
        if mode != "cancel" {
            let a = f.expect("pty.spawn").await;
            let b = f.expect("pty.spawn").await;
            if mode == "disconnect" {
                connected.store(false, Ordering::Release);
                f.reply(a, json!({"pty_id":30,"pid":130})).await;
            } else {
                f.respond(Response::err(a.id, RpcError::new(ErrorKind::Unavailable, "synthetic failure", None))).await;
                let list = f.expect("pty.list").await; // compensation, not a queued launch
                f.reply(list, json!({"ptys":[]})).await;
            }
            f.reply(b, json!({"pty_id":31,"pid":131})).await;
        }
        let _done = host.recovery_batch.acquire().await.unwrap();
        let mut saved = RecoveryState::load(&host.paths.resume_policy_file(), "test").unwrap();
        saved.observe_boot(Some("current".into()));
        assert_eq!(saved.epoch(), Some(batch.recovery_epoch.as_str()));
        assert!(saved.cancelled || saved.broken);
        assert_eq!(host.recovery_snapshot().candidates.len(), match mode { "cancel" => 5, "failure" => 4, _ => 3 });
        no_terminal_request(&mut f).await;
    }
}

#[tokio::test]
async fn lazy_and_manual_are_distinct_and_duplicate_conversations_stay_stopped() {
    let (mut f, batch) = queue_fixture().await;
    let host = f.host.clone();
    let lazy = direct(&batch, 0, ResumeTrigger::LazyOnSelect);
    let id = batch.targets[1].tab_id.clone();
    {
        let mut st = host.lock();
        let conversation = st.resume.bindings[&lazy.tab_id].conversation_id.clone();
        st.resume.bindings.get_mut(&id).unwrap().conversation_id = conversation;
    }
    assert!(host.resume_one(lazy.clone(), false, &|| true, None).await.is_err());
    policy(&host, ResumePolicy::LazyOnSelect);
    assert!(host.recovery_start(batch.clone(), false, || true).is_err());
    assert!(host.resume_one(lazy.clone(), true, &|| true, None).await.is_err());
    let launch = async {
        let list = f.expect("pty.list").await;
        f.reply(list, json!({"ptys":[]})).await;
        let spawn = f.expect("pty.spawn").await;
        assert_eq!(spawn.params["session_id"], lazy.tab_id);
        f.reply(spawn, json!({"pty_id":40,"pid":140})).await;
    };
    assert!(tokio::join!(host.resume_one(lazy.clone(), false, &|| true, None), launch).0.is_ok());
    let mut saved = RecoveryState::load(&host.paths.resume_policy_file(), "test").unwrap();
    saved.observe_boot(Some("current".into()));
    host.lock().recovery = saved;
    let duplicate = direct(&batch, 1, ResumeTrigger::LazyOnSelect);
    assert!(host.resume_one(duplicate, false, &|| true, None).await.is_err());
    host.recovery_cancel(RecoveryCancelParams { recovery_epoch: batch.recovery_epoch.clone() }).unwrap();
    policy(&host, ResumePolicy::Off);
    assert!(host.resume_one(direct(&batch, 2, ResumeTrigger::LazyOnSelect), false, &|| true, None).await.is_err());
    let mut manual = direct(&batch, 2, ResumeTrigger::Manual);
    manual.recovery_epoch = None;
    let launch = async {
        let list = f.expect("pty.list").await;
        f.reply(list, json!({"ptys":[]})).await;
        let spawn = f.expect("pty.spawn").await;
        f.reply(spawn, json!({"pty_id":41,"pid":141})).await;
    };
    let result = tokio::join!(host.resume_one(manual, false, &|| true, None), launch).0.unwrap();
    assert_eq!(result.tab.run_generation, 2);
}

#[tokio::test]
async fn direct_lazy_shares_slots_and_off_stops_waiting_work() {
    let (mut f, batch) = queue_fixture().await;
    let host = f.host.clone();
    policy(&host, ResumePolicy::LazyOnSelect);
    let calls: Vec<_> = (0..3).map(|i| {
        let host = host.clone();
        let p = direct(&batch, i, ResumeTrigger::LazyOnSelect);
        tokio::spawn(async move { host.resume_one(p, false, &|| true, None).await })
    }).collect();
    let first = wave(&mut f).await;
    no_terminal_request(&mut f).await;
    policy(&host, ResumePolicy::Off);
    for (i, spawn) in first.into_iter().enumerate() {
        f.reply(spawn, json!({"pty_id":60+i,"pid":160+i})).await;
    }
    let mut started = 0;
    for call in calls {
        started += usize::from(call.await.unwrap().is_ok());
    }
    assert_eq!(started, 2);
    assert_eq!(host.recovery_slots.available_permits(), 2);
    assert_eq!(host.recovery_snapshot().candidates.len(), 3);
    no_terminal_request(&mut f).await;
}

#[tokio::test]
async fn remote_batch_intent_only_exempts_consent_at_dispatch() {
    use RecoveryStartIntent::{Countdown, OperatorClick};

    for (intent, approved, revoke, turn_off, starts) in [
        (Countdown, true, false, false, true),
        (Countdown, true, true, false, false),
        (OperatorClick, false, false, false, true),
        (OperatorClick, true, true, false, true),
        (OperatorClick, false, false, true, false),
    ] {
        let (mut f, mut batch) = queue_fixture().await;
        let host = f.host.clone();
        batch.targets.truncate(1);
        batch.intent = intent;
        let approval = |approved| {
            host.set_resume_policy(ResumePolicySetParams {
                policy: None, hook_consent: None, remote_auto_resume_approved: Some(approved),
            }).unwrap();
        };
        let countdown = RecoveryStartParams { intent: Countdown, ..batch.clone() };
        assert!(host.recovery_start(countdown, true, || true).is_err());
        let single = direct(&batch, 0, ResumeTrigger::NativeBatch);
        assert!(host.resume_one(single, true, &|| true, None).await.is_err());
        approval(approved);
        let queued = host.recovery_start(batch, true, || true).unwrap();
        assert_eq!(queued.queued_tab_ids.len(), 1);
        let list = f.expect("pty.list").await;
        // Change policy while the worker waits for Core, before the final check.
        if revoke { approval(false); }
        if turn_off { policy(&host, ResumePolicy::Off); }
        f.reply(list, json!({"ptys":[]})).await;
        if starts {
            let spawn = f.expect("pty.spawn").await;
            assert_eq!(spawn.params["session_id"], queued.queued_tab_ids[0]);
            f.reply(spawn, json!({"pty_id":70,"pid":170})).await;
        }
        let _done = tokio::time::timeout(Duration::from_secs(2), host.recovery_batch.acquire())
            .await.unwrap().unwrap();
        assert_eq!(host.recovery_snapshot().candidates.len(), 5 - usize::from(starts));
        let persisted = RecoveryState::load(&host.paths.resume_policy_file(), "test").unwrap();
        assert_eq!(persisted.settings.remote_auto_resume_approved, approved && !revoke);
        no_terminal_request(&mut f).await;
    }
}
