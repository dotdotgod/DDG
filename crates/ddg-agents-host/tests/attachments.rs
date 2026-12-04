#![cfg(unix)]

mod common;

use common::{HostSandbox, code, eventually, executor};
use ddg_agents_proto::{host::*, id::encode_base64, rpc::ErrorKind};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const BEGIN: &str = "host.attachment_stage_begin";
const CHUNK: &str = "host.attachment_stage_chunk";
const COMMIT: &str = "host.attachment_stage_commit";
const ABORT: &str = "host.attachment_stage_abort";

#[test]
fn operator_upload_is_private_until_commit_and_survives_disconnect() {
    let mut sandbox = HostSandbox::new("attachments");
    sandbox.start_host();
    let mut owner = sandbox.connect();
    assert!(
        owner.hello["features"]
            .as_array()
            .unwrap()
            .contains(&json!(FEATURE_SESSION_ATTACHMENTS_V1))
    );
    let tab: TabCreateResult = owner
        .call(
            "host.tab_create",
            json!({"executor":executor("exec cat"), "cols":80,"rows":24}),
        )
        .unwrap();
    let tab = tab.tab;
    let attach: TabAttachResult = owner
        .call(
            "host.tab_attach",
            json!({"tab_id":tab.id,"cols":80,"rows":24}),
        )
        .unwrap();
    let bytes = ddg_agents_proto::id::decode_base64_bounded(PNG, 256).unwrap();
    let request = "../../outside/../bat_forged";
    let begin = json!({"client_request_id":request,"session_id":tab.id,"run_generation":tab.run_generation,
        "pty_id":tab.pty_id,"control_epoch":attach.control_epoch,
        "items":[{"kind":"png","byte_len":bytes.len(),"sha256":format!("{:x}",Sha256::digest(&bytes))}]});
    let mut foreign = sandbox.connect();
    assert_eq!(
        code(foreign.call::<Value>(BEGIN, begin.clone()).unwrap_err()),
        "permission_denied"
    );
    let opened: AttachmentStageBeginResult = owner.call(BEGIN, begin.clone()).unwrap();
    assert_eq!(
        owner
            .call::<Value>(BEGIN, begin.clone())
            .unwrap_err()
            .data
            .kind,
        ErrorKind::Conflict
    );
    let stage = sandbox.state.join("attachments/.staging");
    assert_eq!(
        fs::metadata(&stage).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(validate_attachment_upload_id(&opened.upload_id).is_ok());
    assert!(!Path::new(&opened.managed_live_prefix).exists());
    let abort = json!({"upload_id":opened.upload_id});
    assert_eq!(
        code(foreign.call::<Value>(ABORT, abort.clone()).unwrap_err()),
        "permission_denied"
    );
    assert_eq!(
        code(
            foreign
                .call::<Value>(
                    ABORT,
                    json!({"upload_id":opened.upload_id,"session_token":"synthetic"})
                )
                .unwrap_err()
        ),
        "permission_denied"
    );
    assert_eq!(
        code(
            foreign
                .call::<Value>(
                    CHUNK,
                    json!({"upload_id":opened.upload_id,
        "item_index":0,"offset":0,"data_b64":PNG})
                )
                .unwrap_err()
        ),
        "permission_denied"
    );
    let cut = bytes.len() / 2;
    for (offset, chunk) in [(0, &bytes[..cut]), (cut, &bytes[cut..])] {
        let reply: AttachmentStageChunkResult = owner
            .call(
                CHUNK,
                json!({"upload_id":opened.upload_id,
          "item_index":0,"offset":offset,"data_b64":encode_base64(chunk)}),
            )
            .unwrap();
        assert_eq!(reply.next_offset, (offset + chunk.len()) as u64);
    }
    assert!(!Path::new(&opened.managed_live_prefix).exists());
    let committed: AttachmentStageCommitResult = owner.call(COMMIT, json!({"upload_id":opened.upload_id,
      "session_id":tab.id,"run_generation":tab.run_generation,"pty_id":tab.pty_id,"control_epoch":attach.control_epoch})).unwrap();
    assert_eq!(committed.client_request_id, request);
    assert!(is_attachment_staged_batch_id(&committed.staged_batch_id));
    let path = Path::new(&committed.items[0].host_path);
    assert_eq!(
        path,
        Path::new(&opened.managed_live_prefix)
            .join(&committed.staged_batch_id)
            .join("01.png")
    );
    assert_eq!(fs::read(path).unwrap(), bytes);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Reusing the opaque correlation allocates a fresh private upload; disconnect
    // must reclaim it without touching the independently committed batch.
    let second: AttachmentStageBeginResult = owner.call(BEGIN, begin).unwrap();
    assert_ne!(opened.upload_id, second.upload_id);
    let private = stage.join(second.upload_id);
    assert!(private.is_dir());
    drop(owner);
    eventually(|| (!private.exists()).then_some(()));
    assert_eq!(fs::read(path).unwrap(), bytes);
    let mut closer = sandbox.connect();
    let _: TabCloseResult = closer
        .call("host.tab_close", json!({"tab_id":tab.id}))
        .unwrap();
    assert!(!path.exists());
}
