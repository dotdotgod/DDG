use super::*;
use crate::host_service::tests::{Fixture, PARENT, VISIBLE, fixture_catalog};

pub(crate) const URL: &str = "https://8.8.8.8/start";
pub(crate) const ID: &str = "../../tab";

fn tab(location: BrowserTabLocation) -> BrowserTab {
    BrowserTab {
        id: ID.into(),
        location,
        profile: "a".into(),
        history: vec![URL.into()],
        index: 0,
    }
}

async fn save(host: &HostService, revision: u64, tabs: Vec<BrowserTab>) -> BrowserTabsState {
    host.browser_tabs_save_live(
        BrowserTabsSaveParams {
            room_id: VISIBLE.into(),
            revision,
            tabs,
        },
        3,
        || Ok(()),
    )
    .await
    .unwrap()
}

async fn op(
    host: &HostService,
    conn: u64,
    op: BrowserLiveOp,
) -> Result<(BrowserLiveReply, Option<BrowserDelivery>), RpcError> {
    tab_op(host, conn, ID, op).await.map(|(reply, guard, _)| (reply, guard))
}

pub(crate) async fn tab_op(
    host: &HostService,
    conn: u64,
    id: &str,
    op: BrowserLiveOp,
) -> Result<(BrowserLiveReply, Option<BrowserDelivery>, Option<BrowserStream>), RpcError> {
    host.browser_live_op(
        BrowserLiveParams { room_id: VISIBLE.into(), tab_id: id.into(), op },
        conn,
        false,
        || Ok(()),
        Arc::new(|| true),
    ).await
}

pub(crate) fn stream_op(id: u64) -> BrowserLiveOp {
    BrowserLiveOp::View { view: json!({"op":"stream","width":640,"height":480,"captureId":id}) }
}

pub(crate) async fn fake_screencast(host: &HostService) {
    let script = r#"
frame() {
    printf '{"stream":{"captureId":%s,"target":"alias","url":"https://example.org/?private=1","title":"%s","width":640,"height":480,"jpeg":"%s","tabs":[{"target":"alias","title":"secret"}]}}\n' "$1" "$2" "$3"
}
while IFS= read -r line; do
    case "$line" in
        *'"stream"'*)
            id=${line#*'"captureId":'}; id=${id%%[!0-9]*}
            printf '{}\n'
            frame "$id" first /9j/4P/Z ;;
        *'"unstream"'*)
            frame "$id" stopped /9j/4P/Z
            printf '{}\n' ;;
        *'"reload"'*)
            frame "$id" intermediate /9j/4P/Z
            frame "$id" latest /9j/4P/Z
            frame 999 mismatch /9j/4P/Z
            frame "$id" invalid invalid
            printf '{}\n' ;;
        *) printf '{}\n' ;;
    esac
done
"#;
    let mut state = host.browser_live.lock().await;
    state.0.entry(VISIBLE.into()).or_default().entry(ID.into()).or_default().worker = Some(shell_worker(script));
}

pub(crate) async fn setup_screencast(host: &HostService, conn: u64) {
    save(host, 0, vec![tab(BrowserTabLocation::Host)]).await;
    fake_screencast(host).await;
    op(host, conn, BrowserLiveOp::Attach).await.unwrap();
}

fn foreground(host: &HostService, pid: u32, comm: &str) {
    host.lock().set_browser_foreground(PARENT, Some(ForegroundHint {
        pid,
        comm: comm.into(),
        script_hint: (comm == "node").then(|| "pi".into()),
    }));
}

fn arm(url: &str) -> BrowserLiveOp {
    BrowserLiveOp::Arm {
        session_id: PARENT.into(),
        run_generation: 1,
        this_device: true,
        resume_url: Some(url.into()),
    }
}

fn worker(accept_navigate: bool) -> Worker {
    // Exercise the real supervisor pipe without coupling tests to Chrome or an installed bundle.
    let navigation = if accept_navigate {
        "{}"
    } else {
        r#"{"error":"unavailable"}"#
    };
    let script = format!(
        r#"
while IFS= read -r line; do
    case "$line" in
        *'"probe"'*) printf '%s\n' '{{"view":{{"target":"t1","url":"https://example.org/login?private=1","title":"secret","width":1024,"height":768,"jpeg":"","tabs":[]}}}}' ;;
        *'"initialnavigate"'*) printf '%s\n' '{navigation}' ;;
        *'"observe"'*) printf '%s\n' '{{"view":{{"result":{{"data":[{{"tag":"main","html":"<main></main>"}}]}}}}}}' ;;
        *'"stream"'*) printf '%s\n' '{{"error":"unavailable"}}' ;;
        *) printf '%s\n' '{{}}' ;;
    esac
done
"#
    );
    shell_worker(&script)
}

fn shell_worker(script: &str) -> Worker {
    let mut child = Command::new("/bin/sh")
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    Worker::with_output(child, output)
}

pub(crate) async fn fake_worker(host: &HostService, accept: bool) {
    let mut state = host.browser_live.lock().await;
    state
        .0
        .entry(VISIBLE.into())
        .or_default()
        .entry(ID.into())
        .or_default()
        .worker = Some(worker(accept));
}

#[test]
fn browser_live_rejects_unsafe_resume_and_raw_view_commands() {
    assert!(safe_resume_url(URL).is_some());
    assert!(safe_resume_url("https://example.org/docs").is_some());
    for url in [
        "http://localhost:3000",
        "https://100.64.1.1/",
        "https://[::ffff:8.8.8.8]/",
        "http://192.168.0.5",
        "https://example.org/oauth/callback",
        "https://example.org/docs?",
        "https://example.org/docs#",
        "https://a@domain.com",
        "https://test.local",
        "https://domain.com/o%61uth",
        "https://private.example.org",
    ] {
        assert!(safe_resume_url(url).is_none(), "{url}");
    }
    assert!(
        validate_view(
            &json!({"op":"frame","width":1024,"height":768,"captureId":17}),
            false
        )
        .is_ok()
    );
    for id in [0, 1u64 << 53] {
        assert!(validate_view(&json!({"op":"stream","width":640,"height":480,"captureId":id}), false).is_err());
    }
    assert!(validate_view(&json!({"op":"stream","width":640,"height":480}), false).is_err());
    assert!(validate_view(&json!({"op":"agentgrant"}), false).is_err());
    for (width, height, valid) in [
        (32, 32, true), (8192, 2048, true), (2048, 8192, true), (4096, 4096, true),
        (31, 32, false), (8193, 100, false), (8192, 2049, false), (u32::MAX, u32::MAX, false),
    ] {
        for op in ["frame", "probe", "stream"] {
            assert_eq!(validate_view(&json!({"op":op,"width":width,"height":height,"captureId":1}), false).is_ok(), valid);
        }
    }
    assert!(
        validate_view(
            &json!({"op":"navigate","target":"t1","url":"file:///tmp/secret"}),
            false
        )
        .is_err()
    );
    let dir = directory(Path::new("/private"), VISIBLE, ID);
    assert_eq!(dir.parent().unwrap().file_name().unwrap(), VISIBLE);
    assert_eq!(dir.file_name().unwrap().len(), 64);
}

#[tokio::test]
async fn browser_live_handoff_only_on_clean_eof_with_current_cas_and_successful_get() {
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    let current = tab(BrowserTabLocation::ThisDevice);
    save(host, 0, vec![current.clone()]).await;
    assert!(op(host, 1, arm(URL)).await.is_err());
    foreground(host, 111, "node");
    assert!(op(host, 1, arm("https://example.org")).await.is_err());
    assert!(matches!(
        op(host, 1, arm(URL)).await.unwrap().0.mode,
        BrowserLiveMode::Armed
    ));
    assert!(op(host, 2, arm(URL)).await.is_err());
    assert!(op(host, 2, BrowserLiveOp::Detach).await.is_err());
    assert!(op(host, 2, BrowserLiveOp::Disarm).await.is_err());
    host.browser_live_disconnect(1, || false).await;
    for revoke in [BrowserLiveOp::Disarm, BrowserLiveOp::Detach] {
        assert!(matches!(
            op(host, 2, revoke).await.unwrap().0.mode,
            BrowserLiveMode::Detached
        ));
    }
    assert_eq!(host.live_saved(VISIBLE).unwrap().tabs, [current.clone()]);

    op(host, 1, arm(URL)).await.unwrap();
    save(host, 1, vec![current.clone()]).await;
    host.browser_live_disconnect(1, || true).await;
    assert_eq!(host.live_saved(VISIBLE).unwrap().revision, 2);

    op(host, 1, arm(URL)).await.unwrap();
    fake_worker(host, false).await;
    host.browser_live_disconnect(1, || true).await;
    assert_eq!(host.live_saved(VISIBLE).unwrap().tabs, [current]);

    op(host, 1, arm(URL)).await.unwrap();
    fake_worker(host, true).await;
    foreground(host, 110, "zsh");
    foreground(host, 111, "node");
    host.browser_live_disconnect(1, || true).await;
    assert_eq!(host.live_saved(VISIBLE).unwrap().revision, 2);

    op(host, 1, arm(URL)).await.unwrap();
    host.browser_live_disconnect(1, || true).await;
    host.browser_live_disconnect(1, || true).await;
    let promoted = host.live_saved(VISIBLE).unwrap();
    assert_eq!(promoted.revision, 3);
    assert_eq!(promoted.tabs, [tab(BrowserTabLocation::Host)]);
    assert!(matches!(
        op(host, 2, BrowserLiveOp::Attach).await.unwrap().0.mode,
        BrowserLiveMode::Agent
    ));
}

#[tokio::test]
async fn browser_live_private_reclaims_same_worker_and_invalidates_agent_results() {
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    save(host, 0, vec![tab(BrowserTabLocation::Host)]).await;
    fake_worker(host, true).await;
    op(host, 1, BrowserLiveOp::Attach).await.unwrap();
    assert!(op(host, 2, BrowserLiveOp::Attach).await.is_err());
    assert!(op(host, 1, BrowserLiveOp::Offer).await.is_err());
    foreground(host, 111, "node");
    op(
        host,
        1,
        BrowserLiveOp::Agent {
            session_id: PARENT.into(),
            run_generation: 1,
        },
    )
    .await
    .unwrap();
    let probe = |token| BrowserLiveAgentParams {
        room_id: VISIBLE.into(),
        tab_id: ID.into(),
        session_token: token,
        action: BrowserLiveAgentAction::Probe,
    };
    let token = host.lock().tokens.issue(PARENT, 1).unwrap();
    let (reply, guard) = host
        .browser_live_agent(probe(token.clone()), host.browser_live_admission(), || true)
        .await
        .unwrap();
    assert_eq!(
        json!(reply),
        json!({"origin":"https://example.org","width":1024,"height":768})
    );
    assert!(guard.current(host));
    op(host, 1, BrowserLiveOp::Detach).await.unwrap();
    assert!(!guard.current(host));
    assert!(
        host.browser_live_agent(probe(token.clone()), host.browser_live_admission(), || true)
            .await
            .is_ok()
    );
    assert!(matches!(
        op(host, 2, BrowserLiveOp::Attach).await.unwrap().0.mode,
        BrowserLiveMode::Agent
    ));
    op(host, 2, BrowserLiveOp::Private).await.unwrap();
    assert!(
        host.browser_live_agent(probe(token.clone()), host.browser_live_admission(), || true)
            .await
            .is_err()
    );
    let view = || BrowserLiveOp::View {
        view: json!({"op":"probe","width":1024,"height":768}),
    };
    let (reply, guard) = op(host, 2, view()).await.unwrap();
    let screen = reply.view.unwrap();
    assert_eq!(screen["url"], "");
    assert_eq!(screen["title"], "");
    assert_eq!(screen["tabs"], json!([]));
    host.browser_live_disconnect(2, || true).await;
    assert!(!guard.unwrap().current(host));
    assert!(matches!(
        op(host, 3, BrowserLiveOp::Attach).await.unwrap().0.mode,
        BrowserLiveMode::Private
    ));
    assert!(op(host, 3, view()).await.is_err());
    assert!(
        op(
            host,
            3,
            BrowserLiveOp::Agent {
                session_id: PARENT.into(),
                run_generation: 1
            }
        )
        .await
        .is_err()
    );
    op(host, 3, BrowserLiveOp::Private).await.unwrap();
    assert!(op(host, 3, view()).await.is_ok());
    op(host, 3, BrowserLiveOp::User).await.unwrap();
    assert!(
        host.browser_live_agent(probe(token), host.browser_live_admission(), || true)
            .await
            .is_err()
    );
    save(host, 1, vec![]).await;
    assert!(!directory(&host.paths.state_dir, VISIBLE, ID).exists());
}

#[tokio::test]
async fn browser_live_revokes_deliveries_and_requires_fresh_consent_after_foreground_change() {
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    save(host, 0, vec![tab(BrowserTabLocation::Host)]).await;
    fake_worker(host, true).await;
    op(host, 1, BrowserLiveOp::Attach).await.unwrap();
    let grant = || BrowserLiveOp::Agent { session_id: PARENT.into(), run_generation: 1 };
    let token = host.lock().tokens.issue(PARENT, 1).unwrap();
    let probe = || BrowserLiveAgentParams {
        room_id: VISIBLE.into(),
        tab_id: ID.into(),
        session_token: token.clone(),
        action: BrowserLiveAgentAction::Probe,
    };
    assert!(op(host, 1, grant()).await.is_err());
    foreground(host, 111, "node");
    assert!(host.browser_live_agent(probe(), host.browser_live_admission(), || true).await.is_err());
    op(host, 1, grant()).await.unwrap();
    let (_, mut delivery) = host.browser_live_agent(probe(), host.browser_live_admission(), || true).await.unwrap();
    assert!(delivery.current(host));
    f.event(ddg_agents_proto::terminal::PtyEvent::ForegroundChanged {
        session_id: PARENT.into(),
        run_generation: 1,
        pty_id: 10,
        foreground: Some(ForegroundHint { pid: 110, comm: "zsh".into(), script_hint: None }),
    }).await;
    assert!(!delivery.current(host));
    timeout(Duration::from_secs(1), delivery.invalidated()).await.unwrap();
    foreground(host, 111, "node");
    assert!(host.browser_live_agent(probe(), host.browser_live_admission(), || true).await.is_err());
    op(host, 1, BrowserLiveOp::Attach).await.unwrap();
    op(host, 1, grant()).await.unwrap();
    foreground(host, 112, "node");
    assert!(host.browser_live_agent(probe(), host.browser_live_admission(), || true).await.is_err());
}

#[tokio::test]
async fn browser_live_truncated_worker_exchange_is_never_reused() {
    let mut live = LiveTab {
        worker: Some(shell_worker("read request; printf '{'")),
        rtc: true,
        ..Default::default()
    };
    assert!(
        live.send(json!({"rtc":"stop"}), ReplyKind::Ack)
            .await
            .is_err()
    );
    assert!(live.worker.is_none());
    assert!(!live.rtc);
}

#[tokio::test]
async fn browser_live_stream_interleaves_acks_and_only_keeps_latest_valid_frame() {
    use BrowserLiveOp::*;
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    setup_screencast(host, 1).await;
    let (reply, _, stream) = tab_op(host, 1, ID, stream_op(54)).await.unwrap();
    assert!(reply.view.is_none());
    let mut stream = stream.unwrap();
    timeout(TIMEOUT, stream.frames.changed()).await.unwrap().unwrap();
    assert_eq!(stream.frames.borrow_and_update().as_ref().unwrap()["title"], "first");
    assert!(tab_op(host, 2, ID, stream_op(55)).await.is_err());
    let (reply, _) = op(host, 1, View { view: json!({"op":"reload","target":"alias"}) }).await.unwrap();
    assert!(reply.view.is_none());
    assert_eq!(stream.frames.borrow_and_update().as_ref().unwrap()["title"], "latest");
    assert!(!stream.frames.has_changed().unwrap());
    op(host, 1, Private).await.unwrap();
    assert!(!stream.delivery.current(host));
    timeout(TIMEOUT, stream.delivery.invalidated()).await.unwrap();
    let (_, _, new) = tab_op(host, 1, ID, stream_op(56)).await.unwrap();
    let mut new = new.unwrap();
    timeout(TIMEOUT, new.frames.changed()).await.unwrap().unwrap();
    let frame = new.frames.borrow_and_update().as_ref().unwrap().clone();
    assert_eq!(frame["captureId"], 56);
    assert_eq!(frame["url"], "");
    assert_eq!(frame["title"], "");
    assert_eq!(frame["tabs"], json!([]));
    host.browser_live_disconnect(1, || false).await;
    assert!(!new.delivery.current(host));
    op(host, 2, Attach).await.unwrap();
    assert!(tab_op(host, 2, ID, stream_op(57)).await.is_err());
}

#[tokio::test]
async fn browser_live_stream_survives_second_tab_attach_and_armed_user_transitions() {
    use BrowserLiveOp::*;
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    let a = tab(BrowserTabLocation::Host);
    let b = BrowserTab { id: "second".into(), ..a.clone() };
    save(host, 0, vec![a.clone(), b.clone()]).await;
    fake_screencast(host).await;
    {
        let mut state = host.browser_live.lock().await;
        state.0.get_mut(VISIBLE).unwrap().entry(b.id.clone()).or_default().worker = Some(worker(true));
    }
    op(host, 3, Attach).await.unwrap();
    let (_, _, stream) = tab_op(host, 3, ID, stream_op(54)).await.unwrap();
    let stream = stream.unwrap();
    let arm = || Arm { session_id: PARENT.into(), run_generation: 1, this_device: false, resume_url: None };
    foreground(host, 111, "node");
    op(host, 3, arm()).await.unwrap();
    tab_op(host, 3, &b.id, Attach).await.unwrap();
    assert!(stream.delivery.current(host));
    save(host, 1, vec![a, b.clone()]).await;
    for reset in [Disarm, User] {
        assert!(stream.delivery.current(host));
        op(host, 3, arm()).await.unwrap();
        op(host, 3, reset).await.unwrap();
    }
    assert!(stream.delivery.current(host));
    let error = tab_op(host, 3, &b.id, stream_op(55)).await.err().unwrap();
    assert!(error.message.contains("worker rejected screencast"));
    assert!(!stream.delivery.current(host));
    tab_op(host, 3, &b.id, View { view: json!({"op":"reload","target":"alias"}) }).await.unwrap();
}

#[tokio::test]
async fn browser_live_observation_requires_current_agent_authority_and_rechecks_delivery() {
    use BrowserLiveOp::*;
    let f = Fixture::new(fixture_catalog()).await;
    let host = &f.host;
    save(host, 0, vec![tab(BrowserTabLocation::Host)]).await;
    fake_worker(host, true).await;
    op(host, 1, Attach).await.unwrap();
    foreground(host, 111, "node");
    let token = host.lock().tokens.issue(PARENT, 1).unwrap();
    let params = || BrowserLiveAgentParams {
        room_id: VISIBLE.into(), tab_id: ID.into(), session_token: token.clone(),
        action: BrowserLiveAgentAction::Dom { selector: Some("main".into()) },
    };
    let invoke = |params| host.browser_live_agent(params, host.browser_live_admission(), || true);
    assert!(invoke(params()).await.is_err());
    op(host, 1, Agent { session_id: PARENT.into(), run_generation: 1 }).await.unwrap();
    let mut invalid_token = params();
    invalid_token.session_token = "wrong-token".into();
    assert!(invoke(invalid_token).await.is_err());
    let mut oversized = params();
    oversized.action = BrowserLiveAgentAction::Css { selector: "x".repeat(257) };
    assert!(invoke(oversized).await.is_err());
    let (response, guard) = invoke(params()).await.unwrap();
    assert_eq!(json!(response), json!({"result":{"data":[{"tag":"main","html":"<main></main>"}]}}));
    assert!(guard.current(host));
    let checks = std::cell::Cell::new(0);
    assert!(host.browser_live_agent(params(), host.browser_live_admission(), || {
        checks.set(checks.get() + 1);
        checks.get() < 4 // after the observation worker reply, before returning any data
    }).await.is_err());
    assert_eq!(checks.get(), 4);
    foreground(host, 222, "node");
    foreground(host, 111, "node");
    assert!(!guard.current(host));
    assert!(invoke(params()).await.is_err());
    op(host, 1, Private).await.unwrap();
    assert!(invoke(params()).await.is_err());
}

#[tokio::test]
async fn browser_live_annotation_copy_capture_remains_scoped_and_confirm_is_removed() {
    use BrowserLiveOp::*;
    let f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    save(&host, 0, vec![tab(BrowserTabLocation::Host)]).await;
    let script = r#"
while IFS= read -r line; do
    case "$line" in
        *'"stream"'*)
            printf '{}\n'
            case "$line" in
                *'"captureId":55'*) printf '%s\n' '{"stream":{"captureId":55,"target":"alias","url":"https://example.org/","title":"Test","width":400,"height":300,"jpeg":"/9j/4P/Z","annotation_revision":7,"tabs":[]}}' ;;
                *) printf '%s\n' '{"stream":{"captureId":54,"target":"alias","url":"https://example.org/","title":"Test","width":640,"height":480,"jpeg":"/9j/4P/Z","annotation_revision":7,"tabs":[]}}' ;;
            esac ;;
        *'"annotationreflow"'*) printf '%s\n' '{"view":{"annotation":{"id":9,"revision":7,"reflow":[[15,15,20,20],null]}}}' ;;
        *'"annotationhit"'*) printf '%s\n' '{"view":{"annotation":{"id":11,"revision":7,"hit":{"tag":"p","id":"","classes":[],"selector":"p:nth-child(2)","bounds":[10,10,20,20],"html":"<p></p>","styles":{}}}}}' ;;
        *'"id":8'*'"annotationcapture"'*) printf '%s\n' '{"view":{"annotation":{"id":8,"revision":7,"failed_pin":7}}}' ;;
        *'"annotationcapture"'*) printf '%s\n' '{"view":{"annotation":{"id":2,"revision":7,"capture":{"url":"https://example.org/","viewport":[640,480],"scroll":[0,500],"marks":[{"tag":"p","id":"","classes":[],"selector":"p:nth-child(1)","bounds":[0,-40,20,20],"html":"<p></p>","styles":{}}],"png":"iVBORw0KGgoAAAANSUhEUgAAAoAAAAHg"}}}}' ;;
        *) printf '{}\n' ;;
    esac
done
"#;
    {
        let mut state = host.browser_live.lock().await;
        state.0.entry(VISIBLE.into()).or_default().entry(ID.into()).or_default().worker = Some(shell_worker(script));
    }
    op(&host, 1, Attach).await.unwrap();
    foreground(&host, 111, "node");
    let capture = |pid| Annotation {
        session_id: PARENT.into(), run_generation: 1, foreground_pid: pid, capture_id: 54,
        action: json!({"op":"annotationcapture","id":2,"target":"alias","revision":7,"pins":[1]}),
    };
    let confirm = |receipt: String| Annotation {
        session_id: PARENT.into(), run_generation: 1, foreground_pid: 111, capture_id: 54,
        action: json!({"op":"annotationconfirm","id":3,"target":"alias","revision":7,"receipt":receipt,
            "notes":[{"pin":1,"comment":"Update this element"}]}),
    };
    assert!(op(&host, 1, capture(111)).await.is_err());
    let (_, _, stream) = tab_op(&host, 1, ID, stream_op(54)).await.unwrap();
    let mut stream = stream.unwrap();
    timeout(TIMEOUT, stream.frames.changed()).await.unwrap().unwrap();
    assert!(op(&host, 2, capture(111)).await.is_err());
    assert!(op(&host, 1, capture(112)).await.is_err());
    assert!(op(&host, 1, View { view: json!({"op":"annotationcapture"}) }).await.is_err());
    let (reply, guard) = op(&host, 1, capture(111)).await.unwrap();
    assert!(guard.unwrap().current(&host));
    let view = reply.view.unwrap();
    assert!(!view["receipt"].as_str().unwrap().is_empty());
    assert_eq!(view["annotation"]["capture"]["marks"][0]["bounds"], json!([0,-40,20,20]));
    assert!(op(&host, 1, confirm(view["receipt"].as_str().unwrap().into())).await.is_err());
    let failed_capture = |pins: &[u8]| Annotation {
        session_id: PARENT.into(), run_generation: 1, foreground_pid: 111, capture_id: 54,
        action: json!({"op":"annotationcapture","id":8,"target":"alias","revision":7,"pins":pins}),
    };
    let (failed, _) = op(&host, 1, failed_capture(&[2, 7])).await.unwrap();
    assert_eq!(failed.view.unwrap(), json!({"annotation":{"id":8,"revision":7,"failed_pin":7}}));
    assert!(op(&host, 1, failed_capture(&[2, 6])).await.is_err(), "failure pin must have been requested");
    let reselect = Annotation {
        session_id: PARENT.into(), run_generation: 1, foreground_pid: 111, capture_id: 54,
        action: json!({"op":"annotationhit","id":11,"target":"alias","revision":7,"x":12,"y":12,"pin":1}),
    };
    assert!(op(&host, 1, reselect).await.unwrap().0.view.unwrap()["annotation"]["hit"].is_object());
    let (_, guard) = op(&host, 1, capture(111)).await.unwrap();
    foreground(&host, 222, "node");
    foreground(&host, 111, "node");
    assert!(!guard.unwrap().current(&host));
    let reflow = |capture_id, pins: Value, hits: Value| Annotation {
        session_id: PARENT.into(), run_generation: 1, foreground_pid: 111, capture_id,
        action: json!({"op":"annotationreflow","id":9,"target":"alias","revision":7,"pins":pins,"hits":hits}),
    };
    assert!(op(&host, 1, reflow(54, json!([1,2]), json!([6,7]))).await.is_err()); // old foreground
    let (_, old_delivery) = op(&host, 1, capture(111)).await.unwrap();
    // Unrelated terminal lifecycle advances admission, without revoking this foreground.
    host.supersede_live_agent();
    assert!(!old_delivery.unwrap().current(&host));
    let (_, _, resized) = tab_op(&host, 1, ID, View {
        view: json!({"op":"stream","captureId":55,"width":400,"height":300}),
    }).await.unwrap();
    let mut resized = resized.unwrap();
    timeout(TIMEOUT, resized.frames.changed()).await.unwrap().unwrap();
    assert!(op(&host, 1, reflow(54, json!([1,2]), json!([6,7]))).await.is_err());
    assert!(op(&host, 1, reflow(55, json!([2,1]), json!([6,7]))).await.is_err());
    assert!(op(&host, 2, reflow(55, json!([1,2]), json!([6,7]))).await.is_err());
    let (reply, guard) = op(&host, 1, reflow(55, json!([1,2]), json!([6,7]))).await.unwrap();
    let delivery = guard.unwrap();
    assert!(delivery.current(&host));
    assert_eq!(reply.view.unwrap()["annotation"]["reflow"], json!([[15,15,20,20], null]));
    op(&host, 1, View { view: json!({"op":"unstream"}) }).await.unwrap();
    assert!(!delivery.current(&host));
    let (_, _, restarted) = tab_op(&host, 1, ID, View {
        view: json!({"op":"stream","captureId":55,"width":400,"height":300}),
    }).await.unwrap();
    let mut restarted = restarted.unwrap();
    timeout(TIMEOUT, restarted.frames.changed()).await.unwrap().unwrap();
    // Even reusing the capture, request and hit IDs cannot cross an explicit stream stop.
    assert!(op(&host, 1, reflow(55, json!([1,2]), json!([6,7]))).await.is_err());
    op(&host, 1, Private).await.unwrap();
    let (_, _, private) = tab_op(&host, 1, ID, stream_op(54)).await.unwrap();
    let mut private = private.unwrap();
    timeout(TIMEOUT, private.frames.changed()).await.unwrap().unwrap();
    assert!(private.frames.borrow().as_ref().unwrap().get("annotation_revision").is_none());
    assert!(op(&host, 1, capture(111)).await.is_err());
}

// With the real archive on a non-root, sandbox-capable Linux workstation:
// DDG_HOST_BROWSER_ARCHIVE="$PWD/target/hostkit-pack/host-browser.tar.gz" cargo test --locked --offline -p ddg-agents-host --bin ddg-host browser_live_embedded_smoke -- --ignored
#[cfg(ddg_host_browser_embedded)]
#[tokio::test]
#[ignore = "requires a packaged Chromium archive and a working OS sandbox"]
async fn browser_live_embedded_smoke() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let page = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        while socket.read_line(&mut line).await.unwrap() != 0 && line != "\r\n" {
            line.clear();
        }
        let body = "<!doctype html><title>DDG Host smoke</title><p>Host browser frame</p>";
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        socket.get_mut().write_all(response.as_bytes()).await.unwrap();
    });
    let fixture = Fixture::new(fixture_catalog()).await;
    let host = &fixture.host;
    let mut saved = tab(BrowserTabLocation::Host);
    saved.history.clear();
    save(host, 0, vec![saved]).await;
    let (attached, _) = op(host, 3, BrowserLiveOp::Attach).await.unwrap();
    assert!(matches!(attached.mode, BrowserLiveMode::User));
    op(host, 3, BrowserLiveOp::View { view: json!({"op":"initialnavigate", "url":url}) })
        .await.unwrap();
    timeout(TIMEOUT, page).await.expect("loopback page did not complete").unwrap();
    // Navigation acknowledgement can precede renderer commit; wait for the requested page's frame.
    let frame = timeout(TIMEOUT, async {
        loop {
            let result = op(host, 3, BrowserLiveOp::View {
                view: json!({"op":"frame", "width":640, "height":480, "captureId":1}),
            }).await;
            if let Ok((reply, _)) = result
                && let Some(view) = reply.view
                && let Ok(frame) = serde_json::from_value::<BrowserFrame>(view)
                && frame.url == url
            {
                break frame;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("no frame for the loopback page");
    assert_eq!(frame.capture_id, Some(1));
    assert!(frame.jpeg.starts_with("/9j/"));
    op(host, 3, BrowserLiveOp::Close).await.unwrap();
}
