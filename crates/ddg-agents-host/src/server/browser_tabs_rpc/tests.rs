use super::*;
use crate::{
    host_service::tests::{Fixture, fixture_catalog},
    quic_listener::OperatorGrant,
    server::dispatch_rpc,
};
use ddg_agents_proto::rpc::{ErrorKind, Response};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

async fn call(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    method: &str,
    params: Value,
    framed: bool,
) -> Response {
    let raw = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
    dispatch_rpc(host, session, session.parse_request(host, &raw), framed)
        .await
        .0
}

#[tokio::test]
async fn browser_tabs_mesh_operator_round_trip_and_denials() {
    let catalog = fixture_catalog();
    let room = catalog.rooms[0].id.clone();
    let fixture = Fixture::new(catalog).await;
    let host = &fixture.host;
    let (_renew, renewal) = watch::channel(());
    let (stop, stopped) = watch::channel(false);
    let grant = OperatorGrant {
        lease: ddg_agents_mesh::Lease {
            operator_session_id: "operator".into(),
            organization_id: "org".into(),
            machine_id: "machine".into(),
        },
        renewal,
        stop: stopped,
    };
    let operator = |id| {
        let mut client = ClientSession::new(id, mpsc::unbounded_channel().0);
        client.quic = Some(grant.clone());
        Arc::new(client)
    };
    let client = operator(1);
    let list = json!({"room_id": room});
    let tab = json!({"id":"opaque", "profile":"default", "location":"host", "history":["https://example.org/#@"], "index":0});
    let save = json!({"room_id": room, "revision":0, "tabs":[tab]});
    let expected = json!({"revision":1, "tabs":[tab]});
    assert_eq!(
        call(host, &client, BROWSER_TABS_SAVE, save.clone(), true)
            .await
            .result
            .unwrap(),
        expected
    );
    assert_eq!(
        call(host, &operator(2), BROWSER_TABS_LIST, list.clone(), true)
            .await
            .result
            .unwrap(),
        expected
    );
    assert_eq!(
        call(host, &client, BROWSER_TABS_SAVE, save.clone(), true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        ErrorKind::Conflict
    );

    let mut extra = save.clone();
    extra["tabs"][0]["cookies"] = json!([]);
    assert_eq!(
        call(host, &client, BROWSER_TABS_SAVE, extra, true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        ErrorKind::InvalidParams
    );

    let mut token = list.clone();
    token["session_token"] = Value::Null;
    let denied = ErrorKind::PermissionDenied;
    assert_eq!(
        call(host, &client, BROWSER_TABS_LIST, token, true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        denied
    );
    assert_eq!(
        call(host, &client, BROWSER_TABS_LIST, list.clone(), false)
            .await
            .error
            .unwrap()
            .data
            .kind,
        denied
    );
    client.relay_seen.store(true, Ordering::Release);
    assert_eq!(
        call(host, &client, BROWSER_TABS_LIST, list.clone(), true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        denied
    );
    client.relay_seen.store(false, Ordering::Release);
    let mut close = save;
    close["revision"] = json!(1);
    close["tabs"] = json!([]);
    stop.send_replace(true);
    assert_eq!(
        call(host, &client, BROWSER_TABS_SAVE, close, true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        denied
    );
}

#[tokio::test]
async fn browser_live_framed_eof_never_overtakes_buffered_disarm_or_partial_header() {
    use crate::host_service::browser_live::tests::{ID, URL, fake_worker};
    use ddg_agents_proto::{
        frame::{CONTROL_CHANNEL, FrameKind, HEADER_LEN, decode_header, encode_frame},
        host::browser_tabs::BrowserTabsSaveParams,
        terminal::{ForegroundHint, PROTOCOL_VERSION, PtyEvent},
    };
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    for tail in ["eof", "disarm", "partial", "failed_disarm"] {
        let catalog = fixture_catalog();
        let room = catalog.rooms[0].id.clone();
        let parent = catalog.rooms[0].tabs[0].id.clone();
        let pty_id = catalog.rooms[0].tabs[0].pty_id.unwrap();
        let mut fixture = Fixture::new(catalog).await;
        fixture.event(PtyEvent::ForegroundChanged {
            session_id: parent.clone(),
            run_generation: 1,
            pty_id,
            foreground: Some(ForegroundHint {
                pid: 111,
                comm: "node".into(),
                script_hint: Some("pi".into()),
            }),
        }).await;
        let host = fixture.host.clone();
        let initial = json!({"room_id":room,"revision":0,"tabs":[{
            "id":ID,"profile":"default","location":"this_device","history":[URL],"index":0,
        }]});
        host.browser_tabs_save_live(
            serde_json::from_value::<BrowserTabsSaveParams>(initial).unwrap(),
            0,
            || Ok(()),
        )
        .await
        .unwrap();
        fake_worker(&host, true).await;
        let (_renew, renewal) = watch::channel(());
        let (_stop, stop) = watch::channel(false);
        let grant = OperatorGrant {
            lease: ddg_agents_mesh::Lease {
                operator_session_id: "operator".into(),
                organization_id: "org".into(),
                machine_id: "machine".into(),
            },
            renewal,
            stop,
        };
        let (server, client) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(server);
        let listening = tokio::spawn(crate::server::serve_client(
            host.clone(),
            BufReader::new(read),
            write,
            None,
            Some(grant),
            std::future::pending(),
        ));
        let mut client = BufReader::new(client);
        let hello = Request::new(
            1,
            "hello",
            json!({"protocol_version":PROTOCOL_VERSION,"framed":true}),
        );
        client
            .write_all(format!("{}\n", json!(hello)).as_bytes())
            .await
            .unwrap();
        let req = fixture.expect("pty.list").await;
        fixture.reply(req, json!({"ptys":[]})).await;
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        assert!(line.contains("browser_live_v1"));
        let frame = |id, op| {
            let data = Request::new(id, BROWSER_LIVE, op);
            encode_frame(
                CONTROL_CHANNEL,
                FrameKind::Data,
                &serde_json::to_vec(&data).unwrap(),
            )
            .unwrap()
        };
        client.write_all(&frame(2, json!({"room_id":room,"tab_id":ID,"op":"arm","session_id":parent,"run_generation":1,"this_device":true,"resume_url":URL}))).await.unwrap();
        let mut header = [0u8; HEADER_LEN];
        client.read_exact(&mut header).await.unwrap();
        let (_, _, n) = decode_header(&header).unwrap();
        let mut data = vec![0; n];
        client.read_exact(&mut data).await.unwrap();
        let armed: Response = serde_json::from_slice(&data).unwrap();
        assert_eq!(armed.result.unwrap()["mode"], "armed");
        let disarm = frame(3, json!({"room_id":room,"tab_id":ID,"op":"disarm"}));
        if tail == "disarm" {
            client.write_all(&disarm).await.unwrap();
        }
        if tail == "partial" {
            client.write_all(&disarm[..1]).await.unwrap();
        }
        if tail == "failed_disarm" {
            client
                .write_all(&frame(
                    3,
                    json!({"room_id":room,"tab_id":"not-saved","op":"disarm"}),
                ))
                .await
                .unwrap();
            client.read_exact(&mut header).await.unwrap();
            let (_, _, n) = decode_header(&header).unwrap();
            data.resize(n, 0);
            client.read_exact(&mut data).await.unwrap();
            assert!(
                serde_json::from_slice::<Response>(&data)
                    .unwrap()
                    .error
                    .is_some()
            );
        }
        client.shutdown().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(4), listening)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.is_err(), tail == "partial");
        let saved = host
            .browser_tabs_list(
                serde_json::from_value(json!({"room_id":room})).unwrap(),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(saved.revision, if tail == "eof" { 2 } else { 1 }, "{tail}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn browser_tabs_local_operator_rejects_pty_descendants_and_session_tokens() {
    // Tokio's timeout cannot wake a synchronous reentrant lock on its own worker.
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_local_operator());
        done.send(()).unwrap();
    });
    assert_ne!(
        finished.recv_timeout(Duration::from_secs(10)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "framed local browser tab dispatch stalled"
    );
    worker.join().unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn check_local_operator() {
    let catalog = fixture_catalog();
    let list = json!({"room_id": catalog.rooms[0].id});
    let mut fixture = Fixture::new(catalog).await;
    let host = fixture.host.clone();
    let mut local = ClientSession::new(1, mpsc::unbounded_channel().0);
    local.peer = Some(ipc::PeerCred {
        uid: unsafe { libc::geteuid() },
        pid: Some(std::process::id()),
    });
    let client = Arc::new(local);
    let (response, ()) = tokio::join!(
        call(&host, &client, BROWSER_TABS_LIST, list.clone(), true),
        async {
            let req = fixture.expect("pty.list").await;
            fixture.reply(req, json!({"ptys": []})).await;
        }
    );
    assert_eq!(response.result.unwrap(), json!({"revision": 0, "tabs": []}));

    let (response, ()) = tokio::join!(
        call(&host, &client, BROWSER_TABS_LIST, list.clone(), true),
        async {
            let req = fixture.expect("pty.list").await;
            let ancestor = unsafe { libc::getppid() };
            assert_ne!(ancestor as u32, std::process::id());
            fixture
                .reply(
                    req,
                    json!({"ptys": [{"pty_id": 1, "pid": ancestor, "cols": 80, "rows": 24}]}),
                )
                .await;
        }
    );
    assert_eq!(
        response.error.unwrap().data.kind,
        ErrorKind::PermissionDenied
    );

    let mut token = list.clone();
    token["session_token"] = json!("not-an-operator");
    for params in [token, list.clone()] {
        assert_eq!(
            call(&host, &client, BROWSER_TABS_LIST, params, true)
                .await
                .error
                .unwrap()
                .data
                .kind,
            ErrorKind::PermissionDenied
        );
    }
    let missing_peer = Arc::new(ClientSession::new(2, mpsc::unbounded_channel().0));
    assert_eq!(
        call(&host, &missing_peer, BROWSER_TABS_LIST, list, true)
            .await
            .error
            .unwrap()
            .data
            .kind,
        ErrorKind::PermissionDenied
    );
}
