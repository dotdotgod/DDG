use super::*;
use crate::{
    host_service::tests::{Fixture, PARENT, fixture_catalog},
    quic_listener::OperatorGrant,
};
use ddg_agents_proto::{host::*, id::decode_base64_bounded};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use tokio::{net::UnixListener, sync::watch};

fn grant() -> (OperatorGrant, watch::Sender<()>, watch::Sender<bool>) {
    let (renew, renewal) = watch::channel(());
    let (stop, stopped) = watch::channel(false);
    (
        OperatorGrant {
            lease: ddg_agents_mesh::Lease {
                operator_session_id: "fixture-session".into(),
                organization_id: "fixture-org".into(),
                machine_id: "fixture-machine".into(),
            },
            renewal,
            stop: stopped,
        },
        renew,
        stop,
    )
}

#[tokio::test]
async fn quic_rejects_role_transitions_in_plain_and_framed_mode() {
    let mut fixture = Fixture::new(fixture_catalog()).await;
    let (grant, _renew, _stop) = grant();
    let closing = grant.clone().lost();
    let (client, server) = tokio::io::duplex(4096);
    let (r, w) = tokio::io::split(server);
    let host = fixture.host.clone();
    let serve = tokio::spawn(serve_client(
        host,
        BufReader::new(r),
        w,
        None,
        Some(grant),
        closing,
    ));
    let mut client = BufReader::new(client);
    let requests = [
        Request::new(1, "host.session_list", json!({"session_token": null})),
        Request::new(2, "host.relay_attach", json!({})),
        Request::new(3, "host.room_update", json!({"session_token": null})),
        Request::new(
            4,
            "host.attachment_stage_begin",
            json!({"session_token": null}),
        ),
    ];
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        for framed in [false, true] {
            for request in &requests {
                let mut data = serde_json::to_vec(request).unwrap();
                if framed {
                    client
                        .write_all(&encode_frame(CONTROL_CHANNEL, FrameKind::Data, &data).unwrap())
                        .await
                        .unwrap();
                    let mut header = [0; HEADER_LEN];
                    client.read_exact(&mut header).await.unwrap();
                    let (_, _, len) = decode_header(&header).unwrap();
                    data.resize(len, 0);
                    client.read_exact(&mut data).await.unwrap();
                } else {
                    data.push(b'\n');
                    client.write_all(&data).await.unwrap();
                    read_plain_line(&mut client, &mut data).await.unwrap();
                }
                let response: Response = serde_json::from_slice(&data).unwrap();
                assert_eq!(response.id, request.id);
                assert_eq!(
                    response.error.unwrap().data.kind,
                    ErrorKind::PermissionDenied
                );
            }
            if !framed {
                let hello = Request::new(
                    5,
                    "hello",
                    json!({"protocol_version": PROTOCOL_VERSION, "framed": true}),
                );
                let mut data = serde_json::to_vec(&hello).unwrap();
                data.push(b'\n');
                client.write_all(&data).await.unwrap();
                let list = fixture.expect("pty.list").await;
                fixture.reply(list, json!({"ptys": []})).await;
                read_plain_line(&mut client, &mut data).await.unwrap();
                let response: Response = serde_json::from_slice(&data).unwrap();
                let hello: HostHelloResult =
                    serde_json::from_value(response.result.unwrap()).unwrap();
                assert!(
                    !hello
                        .features
                        .iter()
                        .any(|f| f == ddg_agents_proto::host::FEATURE_SESSION_ATTACHMENTS_V1)
                );
            }
        }
        drop(client);
        serve.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

async fn send_frame(client: &mut (impl AsyncWrite + Unpin), method: &str, params: Value) {
    let payload = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
    client
        .write_all(&encode_frame(CONTROL_CHANNEL, FrameKind::Data, &payload).unwrap())
        .await
        .unwrap();
}

async fn framed_reply(client: &mut (impl AsyncRead + Unpin)) -> Response {
    let mut header = [0; HEADER_LEN];
    client.read_exact(&mut header).await.unwrap();
    let (channel, kind, len) = decode_header(&header).unwrap();
    assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
    let mut data = vec![0; len];
    client.read_exact(&mut data).await.unwrap();
    let reply: Response = serde_json::from_slice(&data).unwrap();
    assert_eq!(reply.id, json!(1));
    reply
}

#[tokio::test]
async fn quic_framed_attachment_publishes_only_with_current_pty_and_grant() {
    let mut fixture = Fixture::new(fixture_catalog()).await;
    fixture.host.fixture_enable_attachments();
    let path = &fixture.host.paths.terminal_sock;
    fs::remove_file(path).unwrap();
    let listener = UnixListener::bind(path).unwrap();
    let root = fixture.host.paths.state_dir.join("attachments");
    let (grant, renew, _stop) = grant();
    let closing = grant.clone().lost();
    let (client, server) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(server);
    let serve = tokio::spawn(serve_client(
        fixture.host.clone(),
        BufReader::new(r),
        w,
        None,
        Some(grant),
        closing,
    ));
    let mut client = BufReader::new(client);

    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        client.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"host.attachment_stage_begin\",\"params\":{}}\n").await.unwrap();
        let mut line = Vec::new();
        read_plain_line(&mut client, &mut line).await.unwrap();
        let reply: Response = serde_json::from_slice(&line).unwrap();
        assert_eq!(reply.error.unwrap().data.kind, ErrorKind::InvalidParams);

        let hello = Request::new(1, "hello", json!({"protocol_version": PROTOCOL_VERSION, "framed": true}));
        client.write_all(format!("{}\n", json!(hello)).as_bytes()).await.unwrap();
        let req = fixture.expect("pty.list").await;
        fixture.reply(req, json!({"ptys": []})).await;
        let attachment_peer = Fixture::accept_attachment_client(&listener).await;
        let _control_peer = std::mem::replace(&mut fixture.peer, attachment_peer);
        read_plain_line(&mut client, &mut line).await.unwrap();
        let reply: Response = serde_json::from_slice(&line).unwrap();
        let hello: HostHelloResult = serde_json::from_value(reply.result.unwrap()).unwrap();
        assert!(hello.features.iter().any(|f| f == FEATURE_SESSION_ATTACHMENTS_V1));

        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        let bytes = decode_base64_bounded(PNG, 256).unwrap();
        let begin = json!({"session_id": PARENT, "run_generation": 1, "pty_id": 10,
            "control_epoch": 7, "client_request_id": "quic-fixture", "items": [
                {"kind": "png", "byte_len": bytes.len(), "sha256": format!("{:x}", Sha256::digest(&bytes))}
            ]});
        let listing = |epoch| json!({"ptys":[{"pty_id":10,"session_id":PARENT,"run_generation":1,
            "pid":110,"cols":80,"rows":24,"controller":{"conn_id":1,"epoch":epoch}}]});
        send_frame(&mut client, "host.attachment_stage_begin", begin.clone()).await;
        let list = fixture.expect("pty.list").await;
        fixture.reply(list, listing(8)).await;
        assert_eq!(framed_reply(&mut client).await.error.unwrap().data.kind, ErrorKind::PermissionDenied);
        assert_eq!(fs::read_dir(root.join(".staging")).unwrap().count(), 0);

        for lose_lease in [false, true] {
            send_frame(&mut client, "host.attachment_stage_begin", begin.clone()).await;
            let list = fixture.expect("pty.list").await;
            fixture.reply(list, listing(7)).await;
            let opened: AttachmentStageBeginResult = serde_json::from_value(framed_reply(&mut client).await.result.unwrap()).unwrap();
            let private = root.join(".staging").join(&opened.upload_id);
            send_frame(&mut client, "host.attachment_stage_chunk", json!({
                "upload_id": opened.upload_id, "item_index": 0, "offset": 0, "data_b64": PNG
            })).await;
            let list = fixture.expect("pty.list").await;
            fixture.reply(list, listing(7)).await;
            let chunk: AttachmentStageChunkResult = serde_json::from_value(framed_reply(&mut client).await.result.unwrap()).unwrap();
            assert_eq!(chunk.next_offset, bytes.len() as u64);
            assert_eq!(fs::read(private.join("01.png")).unwrap(), bytes);

            send_frame(&mut client, "host.attachment_stage_commit", json!({
                "upload_id": opened.upload_id, "session_id": PARENT, "run_generation": 1,
                "pty_id": 10, "control_epoch": 7
            })).await;
            let list = fixture.expect("pty.list").await;
            fixture.reply(list, listing(7)).await;
            let acquire = fixture.expect("pty.lease_fence_acquire").await;
            assert_eq!(acquire.params, json!({"pty_id":10,"session_id":PARENT,"run_generation":1,
                "conn_id":1,"expect_epoch":7,"ttl_ms":500}));
            fixture.reply(acquire, json!({"fence_id":9,"boot_generation":1})).await;
            let release = fixture.expect("pty.lease_fence_commit_and_release").await;
            assert_eq!(release.params, json!({"fence_id":9}));
            let live = Path::new(&opened.managed_live_prefix);
            let batches = || fs::read_dir(live).map_or(0, |entries| entries.count());
            assert_eq!(batches(), usize::from(lose_lease));
            if lose_lease {
                drop(renew);
                assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
                serve.await.unwrap().unwrap();
                assert!(!private.exists());
                assert_eq!(batches(), 1);
                return;
            }
            fixture.reply(release, json!({"committed":true})).await;
            let committed: AttachmentStageCommitResult = serde_json::from_value(framed_reply(&mut client).await.result.unwrap()).unwrap();
            assert_eq!(committed.client_request_id, "quic-fixture");
            let published = live.join(&committed.staged_batch_id).join("01.png");
            assert_eq!(Path::new(&committed.items[0].host_path), published);
            assert_eq!(fs::read(published).unwrap(), bytes);
            assert!(!private.exists());
        }
    }).await.unwrap();
}

#[tokio::test]
async fn quic_cancels_inflight_rpc_on_disable_or_lease_loss() {
    for disable in [true, false] {
        let (grant, renew, stop) = grant();
        let mut session = ClientSession::new(1, mpsc::unbounded_channel().0);
        session.quic = Some(grant);
        let (started, start) = tokio::sync::oneshot::channel();
        let (resume, blocked) = tokio::sync::oneshot::channel();
        let mutated = Arc::new(AtomicBool::new(false));
        let effect = mutated.clone();
        let mut work = tokio::task::JoinSet::new();
        session.spawn_rpc(&mut work, async move {
            started.send(()).unwrap();
            let _ = blocked.await;
            effect.store(true, Ordering::Release);
        });
        start.await.unwrap();
        if disable {
            stop.send_replace(true);
        } else {
            drop(renew);
        }
        assert!(!session.live());
        assert!(
            session
                .quic_operator_only(&Request::new(1, "ping", json!({})))
                .is_err()
        );
        let _ = resume.send(());
        tokio::time::timeout(std::time::Duration::from_secs(2), work.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!mutated.load(Ordering::Acquire));
    }
}
