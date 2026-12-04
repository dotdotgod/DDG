use super::*;
use crate::host_service::tests::{Fixture, PARENT, fixture_catalog};
use ddg_agents_proto::id::decode_base64_bounded;
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const BEGIN: &str = "host.attachment_stage_begin";
const CHUNK: &str = "host.attachment_stage_chunk";
const COMMIT: &str = "host.attachment_stage_commit";

struct Harness {
    core: Fixture,
    session: Arc<ClientSession>,
    root: PathBuf,
}

impl Harness {
    async fn new() -> Self {
        let core = Fixture::new(fixture_catalog()).await;
        core.host.fixture_enable_attachments();
        let (tx, _) = mpsc::unbounded_channel();
        let mut session = ClientSession::new(7, tx);
        session.peer = Some(ddg_agents_os::ipc::PeerCred {
            uid: unsafe { libc::geteuid() },
            pid: Some(std::process::id()),
        });
        *session.term.get_mut() = Some(core.host.term().unwrap());
        let root = core.host.paths.state_dir.join("attachments");
        Self {
            core,
            session: Arc::new(session),
            root,
        }
    }

    fn request(&self, method: &str, params: Value) -> tokio::task::JoinHandle<ReplyResult> {
        let (host, session) = (self.core.host.clone(), self.session.clone());
        let req = Request::new(1, method, params);
        tokio::spawn(async move { run(&host, &session, req).await })
    }

    async fn begin(&mut self, epoch: u64) -> String {
        let bytes = decode_base64_bounded(PNG, 256).unwrap();
        let pending = self.request(BEGIN, json!({"session_id":PARENT,"run_generation":1,"pty_id":10,
            "control_epoch":epoch,"client_request_id":"../../not-a-path",
            "items":[{"kind":"png","byte_len":bytes.len(),"sha256":format!("{:x}",Sha256::digest(bytes))}]}));
        let req = self.core.expect("pty.list").await;
        self.core.reply(req, listing(1, epoch)).await;
        let result = pending.await.unwrap().unwrap();
        assert!(result.get("staged_batch_id").is_none());
        result["upload_id"].as_str().unwrap().to_owned()
    }

    fn chunk(&self, id: &str) -> tokio::task::JoinHandle<ReplyResult> {
        self.request(
            CHUNK,
            json!({"upload_id":id,"item_index":0,"offset":0,"data_b64":PNG}),
        )
    }

    fn commit(&self, id: &str, epoch: u64) -> tokio::task::JoinHandle<ReplyResult> {
        self.request(COMMIT, json!({"upload_id":id,"session_id":PARENT,"run_generation":1,"pty_id":10,"control_epoch":epoch}))
    }

    async fn upload(&mut self, epoch: u64) -> String {
        let id = self.begin(epoch).await;
        let pending = self.chunk(&id);
        let req = self.core.expect("pty.list").await;
        self.core.reply(req, listing(1, epoch)).await;
        pending.await.unwrap().unwrap();
        id
    }

    async fn acquired(
        &mut self,
        id: &str,
        epoch: u64,
    ) -> (tokio::task::JoinHandle<ReplyResult>, Request) {
        let pending = self.commit(id, epoch);
        let req = self.core.expect("pty.list").await;
        self.core.reply(req, listing(1, epoch)).await;
        let acquire = self.core.expect("pty.lease_fence_acquire").await;
        assert_eq!(
            acquire.params,
            json!({"pty_id":10,"session_id":PARENT,"run_generation":1,"conn_id":1,"expect_epoch":epoch,"ttl_ms":500})
        );
        self.no_live();
        self.core
            .reply(acquire, json!({"fence_id":9,"boot_generation":1}))
            .await;
        let release = self.core.expect("pty.lease_fence_commit_and_release").await;
        assert_eq!(release.params, json!({"fence_id":9}));
        self.no_live();
        (pending, release)
    }

    fn no_live(&self) {
        assert_eq!(fs::read_dir(self.root.join("live")).unwrap().count(), 0);
    }

    fn staging(&self, id: &str) -> PathBuf {
        self.root.join(".staging").join(id)
    }
}

fn listing(conn: u64, epoch: u64) -> Value {
    json!({"ptys":[{"pty_id":10,"session_id":PARENT,"run_generation":1,"pid":110,"cols":80,"rows":24,
        "controller":{"conn_id":conn,"epoch":epoch}}]})
}

#[tokio::test]
async fn handoff_after_chunk_snapshot_writes_only_private_bytes_then_aba_denies() {
    let mut h = Harness::new().await;
    let id = h.begin(1).await;
    let in_flight = h.chunk(&id);
    let snapshot = h.core.expect("pty.list").await;
    // This reply represents a snapshot taken before a direct handoff. Deliver
    // it late, after the simulated authority has advanced, with no notification.
    let already_handed_off = listing(2, 2);
    h.core.reply(snapshot, listing(1, 1)).await;
    in_flight.await.unwrap().unwrap();
    assert!(h.staging(&id).join("01.png").metadata().unwrap().len() > 0);
    h.no_live();
    let later = h.chunk(&id);
    let req = h.core.expect("pty.list").await;
    h.core.reply(req, already_handed_off).await;
    assert_eq!(
        later.await.unwrap().unwrap_err().data.kind,
        ErrorKind::PermissionDenied
    );
    assert!(!h.staging(&id).exists());

    let id = h.upload(3).await;
    let commit = h.commit(&id, 3);
    let query = h.core.expect("pty.list").await;
    // Same owner reacquires, but epoch 3 was superseded by 4 then 5.
    h.core.reply(query, listing(1, 5)).await;
    let acquire = h.core.expect("pty.lease_fence_acquire").await;
    assert_eq!(acquire.params["expect_epoch"], 3);
    h.core.respond(Response::err(acquire.id, denied())).await;
    assert_eq!(
        commit.await.unwrap().unwrap_err().data.kind,
        ErrorKind::PermissionDenied
    );
    assert!(!h.staging(&id).exists());
    h.no_live();

    let id = h.begin(5).await;
    let chunk = h.chunk(&id);
    let req = h.core.expect("pty.list").await;
    h.core.reply(req, listing(1, 7)).await;
    assert_eq!(
        chunk.await.unwrap().unwrap_err().data.kind,
        ErrorKind::PermissionDenied
    );
    assert!(!h.staging(&id).exists());
}

#[tokio::test]
async fn approval_false_or_lost_never_publishes_and_startup_reaps_crash_remnants() {
    let mut h = Harness::new().await;
    let id = h.upload(1).await;
    let (commit, release) = h.acquired(&id, 1).await;
    // A force claimant at this point can only win after the fence expires;
    // simulate its winning before commit authorization, with no notification.
    h.core.reply(release, json!({"committed":false})).await;
    assert_eq!(
        commit.await.unwrap().unwrap_err().data.kind,
        ErrorKind::PermissionDenied
    );
    assert!(!h.staging(&id).exists());
    let id = h.upload(2).await;
    let (commit, _unanswered) = h.acquired(&id, 2).await;
    let crash_data = fs::read(h.staging(&id).join("01.png")).unwrap();
    assert_eq!(
        commit.await.unwrap().unwrap_err().data.kind,
        ErrorKind::PermissionDenied
    );
    assert!(!h.staging(&id).exists());
    h.no_live();
    // Reconstruct the on-disk pre-approval crash image (no host Drop cleanup).
    fs::create_dir(h.staging(&id)).unwrap();
    fs::write(h.staging(&id).join("01.png"), crash_data).unwrap();
    h.core
        .host
        .attachments
        .initialize(&h.core.host.paths.state_dir);
    assert!(!h.staging(&id).exists());
    h.no_live();
}

#[tokio::test]
async fn generation_byte_quota_counts_live_files_on_disk_after_reinitialization() {
    let mut h = Harness::new().await;
    let id = h.upload(1).await;
    let (commit, release) = h.acquired(&id, 1).await;
    h.core.reply(release, json!({"committed":true})).await;
    let result = commit.await.unwrap().unwrap();
    let path = result["items"][0]["host_path"].as_str().unwrap();
    // Sparse logical bytes exercise the persisted quota without large fixtures.
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(MAX_ATTACHMENT_GENERATION_BYTES)
        .unwrap();
    h.core
        .host
        .attachments
        .initialize(&h.core.host.paths.state_dir);
    let pending = h.request(BEGIN, json!({"session_id":PARENT,"run_generation":1,"pty_id":10,
        "control_epoch":1,"client_request_id":"quota","items":[{"kind":"png","byte_len":1,"sha256":"0".repeat(64)}]}));
    let query = h.core.expect("pty.list").await;
    h.core.reply(query, listing(1, 1)).await;
    assert_eq!(
        pending.await.unwrap().unwrap_err().data.kind,
        ErrorKind::Conflict
    );
    assert!(std::path::Path::new(path).exists());
}

#[tokio::test]
async fn queued_commit_result_does_not_expose_paths_after_revocation() {
    let mut h = Harness::new().await;
    let id = h.upload(1).await;
    let (commit, release) = h.acquired(&id, 1).await;
    h.core.reply(release, json!({"committed":true})).await;
    let result = commit.await.unwrap().unwrap();
    let path = PathBuf::from(result["items"][0]["host_path"].as_str().unwrap());
    let request = Request::new(2, "ping", json!({"session_token":"synthetic"}));
    h.session
        .parse_request(&h.core.host, &serde_json::to_vec(&request).unwrap())
        .unwrap();
    let mut output = Vec::new();
    write_reply(
        &h.core.host,
        &h.session,
        &mut output,
        Reply {
            id: json!(1),
            result: Ok(result),
            _permit: None,
        },
    )
    .await
    .unwrap();
    let reply: Response =
        serde_json::from_slice(&output[ddg_agents_proto::frame::HEADER_LEN..]).unwrap();
    assert_eq!(reply.error.unwrap().data.kind, ErrorKind::PermissionDenied);
    assert!(path.exists()); // The preceding approval remains valid; delivery is unknown.
}

#[tokio::test]
async fn old_core_does_not_advertise_attachments() {
    let f = Fixture::new(fixture_catalog()).await;
    let (tx, _) = mpsc::unbounded_channel();
    let session = ClientSession::new(7, tx);
    assert!(!available(&f.host, &session).await);
}
