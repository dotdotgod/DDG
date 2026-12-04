#![cfg(unix)]

use ddg_agents_os::ipc::{AsyncListener, AsyncStream, LocalListener};
use ddg_agents_proto::frame::{
    CONTROL_CHANNEL, FrameKind, HEADER_LEN, decode_header, encode_frame,
};
use ddg_agents_proto::host::*;
use ddg_agents_proto::rpc::{ErrorKind, Request, Response, RpcError};
use ddg_agents_proto::terminal::PROTOCOL_VERSION;
use ddg_agents_transport::client::AttachmentStageError;
use ddg_agents_transport::{HostClient, HostProfile, HostTransport};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{future::pending, path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use tokio::time::timeout;

const SESSION: &str = "ses_00000000000000000000000000";
const UPLOAD: &str = "upl_0123456789abcdef0123456789abcdef";
const BATCH: &str = "bat_fedcba9876543210fedcba9876543210";
const REQUEST: &str = "opaque/../client:correlation";
const WAIT: Duration = Duration::from_secs(3);

struct Mock {
    listener: AsyncListener,
    dir: PathBuf,
}

impl Mock {
    fn new() -> Self {
        let mut nonce = [0; 4];
        ddg_agents_proto::id::fill_csprng(&mut nonce).unwrap();
        let dir = std::env::temp_dir().join(format!("xf-{:08x}", u32::from_ne_bytes(nonce)));
        let listener = LocalListener::bind(&dir.join("h.sock"))
            .unwrap()
            .into_tokio()
            .unwrap();
        Self { listener, dir }
    }

    fn profile(&self) -> HostProfile {
        HostProfile {
            transport: HostTransport::Local {
                sock_path: Some(self.dir.join("h.sock").to_str().unwrap().into()),
            },
            ..HostProfile::local_default()
        }
    }

    async fn hello(&self, feature: bool, platform: &str) -> Peer {
        let (stream, _) = timeout(WAIT, self.listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut peer = BufReader::new(stream);
        let mut line = String::new();
        timeout(WAIT, peer.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let request: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(request.method, "hello");
        let mut hello = json!({"protocol_version": PROTOCOL_VERSION,
            "host_id": "fixture", "conn_id": 7, "boot_generation": 1, "platform": platform});
        if feature {
            hello["features"] = json!([FEATURE_SESSION_ATTACHMENTS_V1]);
        }
        let line = serde_json::to_string(&Response::ok(request.id, hello)).unwrap();
        peer.write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        peer
    }

    async fn connect(&self, feature: bool, platform: &str) -> (Arc<HostClient>, Peer) {
        let (client, peer) = tokio::join!(
            HostClient::connect_once(self.profile(), "fixture"),
            self.hello(feature, platform)
        );
        (client.unwrap().0, peer)
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

type Peer = BufReader<AsyncStream>;

async fn request(peer: &mut Peer, method: &str) -> Request {
    timeout(WAIT, async {
        let mut header = [0; HEADER_LEN];
        peer.read_exact(&mut header).await.unwrap();
        let (channel, kind, len) = decode_header(&header).unwrap();
        assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
        let mut payload = vec![0; len];
        peer.read_exact(&mut payload).await.unwrap();
        let req: Request = serde_json::from_slice(&payload).unwrap();
        assert_eq!(req.method, method);
        req
    })
    .await
    .expect("mock did not receive the expected RPC")
}

fn frame(response: Response) -> Vec<u8> {
    encode_frame(
        CONTROL_CHANNEL,
        FrameKind::Data,
        &serde_json::to_vec(&response).unwrap(),
    )
    .unwrap()
}

async fn respond(peer: &mut Peer, req: Request, value: Value) {
    peer.write_all(&frame(Response::ok(req.id, value)))
        .await
        .unwrap();
}

async fn silent(peer: &mut Peer) {
    assert!(
        timeout(Duration::from_millis(40), peer.read_u8())
            .await
            .is_err()
    );
}

fn manifest(bytes: &[&[u8]]) -> AttachmentStageBeginParams {
    AttachmentStageBeginParams {
        client_request_id: REQUEST.into(),
        session_id: SESSION.into(),
        run_generation: 3,
        pty_id: 4,
        control_epoch: 5,
        items: bytes
            .iter()
            .enumerate()
            .map(|(i, bytes)| AttachmentStageItem {
                kind: [
                    AttachmentFormat::Png,
                    AttachmentFormat::Jpeg,
                    AttachmentFormat::Webp,
                ][i % 3],
                byte_len: bytes.len() as u64,
                sha256: Sha256::digest(bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
            })
            .collect(),
    }
}

fn begin_result(os: ManagedRootOs) -> AttachmentStageBeginResult {
    AttachmentStageBeginResult {
        upload_id: UPLOAD.into(),
        chunk_max_bytes: ATTACHMENT_CHUNK_MAX_BYTES,
        managed_root_os: os,
        managed_live_prefix: match os {
            ManagedRootOs::Unix => format!("/fixture root/live/{SESSION}/g3/"),
            ManagedRootOs::Windows => format!(r"C:\fixture root\live\{SESSION}\g3\"),
        },
    }
}

fn commit_result(
    begin: &AttachmentStageBeginParams,
    root: &AttachmentStageBeginResult,
) -> AttachmentStageCommitResult {
    let sep = if root.managed_root_os == ManagedRootOs::Windows {
        '\\'
    } else {
        '/'
    };
    AttachmentStageCommitResult {
        client_request_id: begin.client_request_id.clone(),
        staged_batch_id: BATCH.into(),
        session_id: begin.session_id.clone(),
        run_generation: begin.run_generation,
        pty_id: begin.pty_id,
        control_epoch: begin.control_epoch,
        managed_root_os: root.managed_root_os,
        items: begin
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| AttachmentStagedItem {
                index,
                kind: item.kind,
                byte_len: item.byte_len,
                sha256: item.sha256.clone(),
                host_path: format!(
                    "{}{BATCH}{sep}{:02}.{}",
                    root.managed_live_prefix,
                    index + 1,
                    item.kind.extension()
                ),
            })
            .collect(),
    }
}

async fn begin(peer: &mut Peer, manifest: &AttachmentStageBeginParams, reply: Value) {
    let req = request(peer, "host.attachment_stage_begin").await;
    assert_eq!(req.params, json!(manifest));
    respond(peer, req, reply).await;
}

async fn chunk(peer: &mut Peer, index: usize, offset: u64, bytes: &[u8], next: u64) {
    let req = request(peer, "host.attachment_stage_chunk").await;
    let chunk: AttachmentStageChunkParams = serde_json::from_value(req.params.clone()).unwrap();
    assert_eq!(
        (chunk.upload_id.as_str(), chunk.item_index, chunk.offset),
        (UPLOAD, index, offset)
    );
    assert_eq!(chunk.decode_chunk().unwrap(), bytes);
    respond(peer, req, json!({"next_offset": next})).await;
}

async fn commit(peer: &mut Peer) -> Request {
    let req = request(peer, "host.attachment_stage_commit").await;
    assert_eq!(
        req.params,
        json!({"upload_id": UPLOAD, "session_id": SESSION,
        "run_generation": 3, "pty_id": 4, "control_epoch": 5})
    );
    req
}

async fn abort(peer: &mut Peer) {
    let req = request(peer, "host.attachment_stage_abort").await;
    assert_eq!(req.params, json!({"upload_id": UPLOAD}));
    respond(peer, req, json!({"aborted": true})).await;
}

#[tokio::test]
async fn old_hello_sends_zero_attachment_rpcs() {
    let (client, mut peer) = Mock::new().connect(false, "linux-x86_64").await;
    assert!(matches!(
        client.attachment_stager(),
        Err(AttachmentStageError::Unsupported)
    ));
    silent(&mut peer).await;
}

#[tokio::test]
async fn chunks_are_sequential_bounded_and_use_remote_windows_paths() {
    let (client, mut peer) = Mock::new().connect(true, "windows-x86_64").await;
    let n = ATTACHMENT_CHUNK_MAX_BYTES;
    let first = vec![7; n + 1];
    let bytes: &[&[u8]] = &[&first, b"jpeg", b"webp", b"4", b"5", b"6", b"7", b"8"];
    let approved = manifest(bytes);
    let root = begin_result(ManagedRootOs::Windows);
    let expected = commit_result(&approved, &root);
    let (result, ()) = tokio::join!(
        async {
            client
                .attachment_stager()
                .unwrap()
                .stage(&approved, bytes, pending())
                .await
        },
        async {
            begin(&mut peer, &approved, json!(root)).await;
            chunk(&mut peer, 0, 0, &first[..n], n as u64).await;
            chunk(&mut peer, 0, n as u64, &first[n..], n as u64 + 1).await;
            for (i, bytes) in bytes.iter().enumerate().skip(1) {
                chunk(&mut peer, i, 0, bytes, bytes.len() as u64).await;
            }
            let req = commit(&mut peer).await;
            respond(&mut peer, req, json!(expected)).await;
        }
    );
    let staged = result.unwrap();
    assert_eq!(staged.begin, root);
    assert_eq!(staged.commit, expected);
    silent(&mut peer).await;
}

#[tokio::test]
async fn tampered_or_out_of_bounds_snapshot_sends_nothing() {
    let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
    let large = vec![0; MAX_ATTACHMENT_FILE_BYTES as usize + 1];
    let mut cases = vec![
        (manifest(&[]), vec![]),
        (manifest(&[b"" as &[u8]]), vec![b"" as &[u8]]),
        (manifest(&[b"x" as &[u8]; 9]), vec![b"x" as &[u8]; 9]),
        (manifest(&[b"a"]), vec![b"b" as &[u8]]),
        (manifest(&[b"a"]), vec![b"ab" as &[u8]]),
        (manifest(&[b"a"]), vec![]),
    ];
    let mut too_large = manifest(&[b"a"]);
    too_large.items[0].byte_len = large.len() as u64;
    let mut too_much = manifest(&[b"a" as &[u8]; 4]);
    for item in &mut too_much.items {
        item.byte_len = MAX_ATTACHMENT_FILE_BYTES;
    }
    cases.push((too_large, vec![&large]));
    cases.push((too_much, vec![&large[..large.len() - 1]; 4]));
    for (manifest, bytes) in cases {
        assert!(matches!(
            client
                .attachment_stager()
                .unwrap()
                .stage(&manifest, &bytes, pending())
                .await,
            Err(AttachmentStageError::InvalidBatch)
        ));
    }
    silent(&mut peer).await;
}

#[tokio::test]
async fn invalid_begin_cannot_send_a_chunk_or_commit() {
    for (platform, os, key, value) in [
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "upload_id",
            json!("../upl_bad"),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "chunk_max_bytes",
            json!(262145),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "chunk_max_bytes",
            json!(1),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_root_os",
            json!("unknown"),
        ),
        (
            "windows-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!(begin_result(ManagedRootOs::Unix).managed_live_prefix),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!(format!("relative/live/{SESSION}/g3/")),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!(format!("/fixture/../live/{SESSION}/g3/")),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!(format!("/fixture/live/{SESSION}/g4/")),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!("/fixture/live/ses_00000000000000000000000001/g3/"),
        ),
        (
            "windows-x86_64",
            ManagedRootOs::Windows,
            "managed_live_prefix",
            json!(format!(r"\\fixture\root\live\{SESSION}\g3\")),
        ),
        (
            "windows-x86_64",
            ManagedRootOs::Windows,
            "managed_live_prefix",
            json!(format!(r"C:\fixture:stream\live\{SESSION}\g3\")),
        ),
        (
            "windows-x86_64",
            ManagedRootOs::Windows,
            "managed_live_prefix",
            json!(format!(r"C:\fixture.\live\{SESSION}\g3\")),
        ),
        (
            "linux-x86_64",
            ManagedRootOs::Unix,
            "managed_live_prefix",
            json!(format!("/fixture\u{1b}[201~/live/{SESSION}/g3/")),
        ),
    ] {
        let (client, mut peer) = Mock::new().connect(true, platform).await;
        let approved = manifest(&[b"x"]);
        let mut reply = json!(begin_result(os));
        reply[key] = value;
        let (result, ()) = tokio::join!(
            async {
                client
                    .attachment_stager()
                    .unwrap()
                    .stage(&approved, &[b"x"], pending())
                    .await
            },
            begin(&mut peer, &approved, reply)
        );
        assert!(matches!(result, Err(AttachmentStageError::NotPublished)));
        silent(&mut peer).await;
    }
}

#[tokio::test]
async fn offset_mismatch_cannot_commit() {
    let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
    let approved = manifest(&[b"xy"]);
    let (result, ()) = tokio::join!(
        async {
            client
                .attachment_stager()
                .unwrap()
                .stage(&approved, &[b"xy"], pending())
                .await
        },
        async {
            begin(
                &mut peer,
                &approved,
                json!(begin_result(ManagedRootOs::Unix)),
            )
            .await;
            chunk(&mut peer, 0, 0, b"xy", 1).await;
            abort(&mut peer).await;
        }
    );
    assert!(matches!(result, Err(AttachmentStageError::NotPublished)));
    silent(&mut peer).await;
}

#[tokio::test]
async fn commit_validation_rejects_mismatch_in_any_field() {
    let bytes: &[&[u8]] = &[b"x", b"yy"];
    let approved = manifest(bytes);
    let root = begin_result(ManagedRootOs::Unix);
    let good = json!(commit_result(&approved, &root));
    let mut reordered = good["items"].clone();
    reordered.as_array_mut().unwrap().swap(0, 1);
    for (pointer, value) in [
        ("/items", reordered),
        ("/items", json!([good["items"][0]])),
        ("/items/0/index", json!(1)),
        ("/items/0/sha256", json!("a".repeat(64))),
        ("/items/0/byte_len", json!(2)),
        ("/items/0/kind", json!("webp")),
        (
            "/items/0/host_path",
            json!(format!("{}{BATCH}/02.png", root.managed_live_prefix)),
        ),
        (
            "/items/0/host_path",
            json!(format!("{}/{BATCH}/01.png", root.managed_live_prefix)),
        ),
        (
            "/items/0/host_path",
            json!(format!(
                "{}bat_00000000000000000000000000000000/01.png",
                root.managed_live_prefix
            )),
        ),
        ("/client_request_id", json!("other")),
        ("/session_id", json!("ses_00000000000000000000000001")),
        ("/run_generation", json!(4)),
        ("/pty_id", json!(5)),
        ("/control_epoch", json!(6)),
        ("/staged_batch_id", json!("../not-a-batch")),
        ("/managed_root_os", json!("windows")),
        (
            "/items/1/host_path",
            json!(format!("{}{BATCH}/02.jpg\n", root.managed_live_prefix)),
        ),
    ] {
        let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
        let mut reply = good.clone();
        *reply.pointer_mut(pointer).unwrap() = value;
        let (result, ()) = tokio::join!(
            async {
                client
                    .attachment_stager()
                    .unwrap()
                    .stage(&approved, bytes, pending())
                    .await
            },
            async {
                begin(&mut peer, &approved, json!(root)).await;
                chunk(&mut peer, 0, 0, b"x", 1).await;
                chunk(&mut peer, 1, 0, b"yy", 2).await;
                let req = commit(&mut peer).await;
                respond(&mut peer, req, reply).await;
            }
        );
        assert!(
            matches!(result, Err(AttachmentStageError::Unknown)),
            "{pointer}: {result:?}"
        );
        silent(&mut peer).await;
    }
}

#[tokio::test]
async fn cancel_aborts_only_the_owning_connection() {
    let mock = Mock::new();
    let (client, mut owner) = mock.connect(true, "linux-x86_64").await;
    let (_other_client, mut other) = mock.connect(true, "linux-x86_64").await;
    let (cancel, cancelled) = oneshot::channel();
    let approved = manifest(&[b"x"]);
    let (result, ()) = tokio::join!(
        async {
            client
                .attachment_stager()
                .unwrap()
                .stage(&approved, &[b"x"], async { cancelled.await.unwrap() })
                .await
        },
        async {
            begin(
                &mut owner,
                &approved,
                json!(begin_result(ManagedRootOs::Unix)),
            )
            .await;
            let _in_flight = request(&mut owner, "host.attachment_stage_chunk").await;
            cancel.send(()).unwrap();
            abort(&mut owner).await;
        }
    );
    assert!(matches!(result, Err(AttachmentStageError::Cancelled)));
    tokio::join!(silent(&mut owner), silent(&mut other));
}

#[tokio::test]
async fn explicit_commit_refusal_is_not_unknown() {
    let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
    let approved = manifest(&[b"x"]);
    let (result, ()) = tokio::join!(
        async {
            client
                .attachment_stager()
                .unwrap()
                .stage(&approved, &[b"x"], pending())
                .await
        },
        async {
            begin(
                &mut peer,
                &approved,
                json!(begin_result(ManagedRootOs::Unix)),
            )
            .await;
            chunk(&mut peer, 0, 0, b"x", 1).await;
            let req = commit(&mut peer).await;
            peer.write_all(&frame(Response::err(
                req.id,
                RpcError::permission_denied("fixture refusal"),
            )))
            .await
            .unwrap();
        }
    );
    assert!(matches!(
        result,
        Err(AttachmentStageError::Refused(ErrorKind::PermissionDenied))
    ));
    silent(&mut peer).await;
}

#[tokio::test]
async fn cancel_after_commit_is_unknown_and_does_not_abort() {
    let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
    let (cancel, cancelled) = oneshot::channel();
    let approved = manifest(&[b"x"]);
    let stager = client.attachment_stager().unwrap();
    let (result, ()) = tokio::join!(
        stager.stage(&approved, &[b"x"], async { cancelled.await.unwrap() }),
        async {
            begin(
                &mut peer,
                &approved,
                json!(begin_result(ManagedRootOs::Unix)),
            )
            .await;
            chunk(&mut peer, 0, 0, b"x", 1).await;
            commit(&mut peer).await;
            cancel.send(()).unwrap();
        }
    );
    assert!(matches!(result, Err(AttachmentStageError::Unknown)));
    silent(&mut peer).await;
}

#[tokio::test]
async fn malformed_refusal_or_generic_commit_failure_is_unknown() {
    for (kind, contradictory_result) in [
        (ErrorKind::PermissionDenied, true),
        (ErrorKind::Internal, false),
    ] {
        let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
        let approved = manifest(&[b"x"]);
        let root = begin_result(ManagedRootOs::Unix);
        let stager = client.attachment_stager().unwrap();
        let (result, ()) = tokio::join!(stager.stage(&approved, &[b"x"], pending()), async {
            begin(&mut peer, &approved, json!(root)).await;
            chunk(&mut peer, 0, 0, b"x", 1).await;
            let req = commit(&mut peer).await;
            let mut reply = Response::err(req.id, RpcError::new(kind, "fixture", None));
            if contradictory_result {
                reply.result = Some(json!(commit_result(&approved, &root)));
            }
            peer.write_all(&frame(reply)).await.unwrap();
        });
        assert!(matches!(result, Err(AttachmentStageError::Unknown)));
        silent(&mut peer).await;
    }
}

#[tokio::test]
async fn lost_or_partial_commit_reply_is_unknown() {
    for partial in [false, true] {
        let (client, mut peer) = Mock::new().connect(true, "linux-x86_64").await;
        let approved = manifest(&[b"x"]);
        let root = begin_result(ManagedRootOs::Unix);
        let (result, ()) = tokio::join!(
            async {
                client
                    .attachment_stager()
                    .unwrap()
                    .stage(&approved, &[b"x"], pending())
                    .await
            },
            async move {
                begin(&mut peer, &manifest(&[b"x"]), json!(root)).await;
                chunk(&mut peer, 0, 0, b"x", 1).await;
                let req = commit(&mut peer).await;
                if partial {
                    let frame = frame(Response::ok(
                        req.id,
                        json!(commit_result(&manifest(&[b"x"]), &root)),
                    ));
                    peer.write_all(&frame[..frame.len() - 1]).await.unwrap();
                }
                drop(peer);
            }
        );
        assert!(matches!(result, Err(AttachmentStageError::Unknown)));
    }
}

#[tokio::test]
async fn reconnect_never_replays_or_aborts_the_upload_even_with_reused_hello_ids() {
    let mock = Mock::new();
    let (client, _events) = HostClient::start_managed(mock.profile(), "fixture");
    let mut first = mock.hello(true, "linux-x86_64").await;
    let req = request(&mut first, "host.catalog_subscribe").await;
    // No catalog reply is needed: a broken transport still reconnects.
    assert_eq!(req.id, json!(2));
    let stale = client.attachment_stager().unwrap();
    let approved = manifest(&[b"x"]);
    let (result, ()) = tokio::join!(
        async {
            client
                .attachment_stager()
                .unwrap()
                .stage(&approved, &[b"x"], pending())
                .await
        },
        async move {
            begin(
                &mut first,
                &manifest(&[b"x"]),
                json!(begin_result(ManagedRootOs::Unix)),
            )
            .await;
            request(&mut first, "host.attachment_stage_chunk").await;
            drop(first);
        }
    );
    assert!(matches!(result, Err(AttachmentStageError::NotPublished)));
    let mut second = mock.hello(true, "linux-x86_64").await;
    request(&mut second, "host.catalog_subscribe").await;
    assert!(matches!(
        stale.stage(&approved, &[b"x"], pending()).await,
        Err(AttachmentStageError::NotPublished)
    ));
    async fn attach(client: &HostClient, peer: &mut Peer) {
        let (attached, ()) = tokio::join!(client.tab_attach(SESSION.into(), true, 80, 24, 0), async {
            let req = request(peer, "host.tab_attach").await;
            respond(peer, req, json!(TabAttachResult {
                channel: 8, run_generation: 3, mode: ddg_agents_proto::terminal::ControlMode::Control,
                control_epoch: 5, cols: 80, rows: 24, runtime: TabRuntimeState::Running { pty_id: 4, pid: 5 },
            })).await;
        });
        assert_eq!(attached.unwrap().channel, 8);
    }
    attach(&client, &mut second).await;
    let current = client.attachment_stager().unwrap();
    let bytes = b"\x1b[200~/fixture.png\x1b[201~";
    assert!(!stale.enqueue_input(SESSION, 8, bytes));
    assert!(!current.enqueue_input("different-tab", 8, bytes));
    assert!(!current.enqueue_input(SESSION, 9, bytes));
    silent(&mut second).await;
    assert!(current.enqueue_input(SESSION, 8, bytes));
    let mut expected = vec![0; HEADER_LEN + bytes.len()];
    timeout(WAIT, second.read_exact(&mut expected)).await.unwrap().unwrap();
    assert_eq!(expected, encode_frame(8, FrameKind::Data, bytes).unwrap());
    silent(&mut second).await;
    client.close();
}
