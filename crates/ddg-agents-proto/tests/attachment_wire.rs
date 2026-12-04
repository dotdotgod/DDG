use ddg_agents_proto::{host::*, id::encode_base64, rpc::RpcError, terminal::*};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const SESSION: &str = "ses_00000000000000000000000000";
const UPLOAD: &str = "upl_0123456789abcdef0123456789abcdef";
const BATCH: &str = "bat_0123456789abcdef0123456789abcdef";
const REQUEST: &str = "opaque/../client:correlation";

fn roundtrip<T: DeserializeOwned + Serialize>(wire: Value) -> T {
    let dto = serde_json::from_value::<T>(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&dto).unwrap(), wire);
    dto
}

fn begin_wire() -> Value {
    json!({"client_request_id": REQUEST, "session_id": SESSION,
        "run_generation": 3, "pty_id": 4, "control_epoch": 5,
        "items": [{"kind": "png", "byte_len": 4, "sha256": "a".repeat(64)}]})
}

#[test]
fn attachment_stage_wire() {
    let begin = roundtrip::<AttachmentStageBeginParams>(begin_wire());
    begin.validate().unwrap();
    roundtrip::<AttachmentStageBeginResult>(json!({"upload_id": UPLOAD,
        "chunk_max_bytes": 262144, "managed_root_os": "unix", "managed_live_prefix": "/live/s/g3/"}));
    let chunk = roundtrip::<AttachmentStageChunkParams>(json!({"upload_id": UPLOAD,
        "item_index": 0, "offset": 0, "data_b64": "AQIDBA=="}));
    assert_eq!(chunk.decode_chunk().unwrap(), [1, 2, 3, 4]);
    roundtrip::<AttachmentStageChunkResult>(json!({"next_offset": 4}));
    roundtrip::<AttachmentStageCommitParams>(json!({"upload_id": UPLOAD, "session_id": SESSION,
        "run_generation": 3, "pty_id": 4, "control_epoch": 5}))
    .validate()
    .unwrap();
    roundtrip::<AttachmentStageCommitResult>(json!({"client_request_id": REQUEST,
        "staged_batch_id": BATCH, "session_id": SESSION, "run_generation": 3,
        "pty_id": 4, "control_epoch": 5, "managed_root_os": "windows",
        "items": [{"index": 0, "kind": "png", "byte_len": 4, "sha256": "a".repeat(64),
            "host_path": "C:\\live\\s\\g3\\bat_0123456789abcdef0123456789abcdef\\01.png"}]}));
    roundtrip::<AttachmentStageAbortParams>(json!({"upload_id": UPLOAD}));
    roundtrip::<AttachmentStageAbortResult>(json!({"aborted": true}));
    for (wire, ext) in [("png", "png"), ("jpeg", "jpg"), ("webp", "webp")] {
        assert_eq!(roundtrip::<AttachmentFormat>(json!(wire)).extension(), ext);
    }
    assert!(serde_json::from_value::<AttachmentFormat>(json!("pdf")).is_err());
}

#[test]
fn lease_fence_wire() {
    let mut acquire = roundtrip::<PtyLeaseFenceAcquireParams>(json!({"pty_id": 4,
        "session_id": SESSION, "run_generation": 3, "conn_id": 6, "expect_epoch": 5, "ttl_ms": 500}));
    acquire.validate().unwrap();
    acquire.ttl_ms = 501;
    assert_invalid(acquire.validate());
    roundtrip::<PtyLeaseFenceAcquireResult>(json!({"fence_id": 8, "boot_generation": 9}));
    roundtrip::<PtyLeaseFenceCommitAndReleaseParams>(json!({"fence_id": 8}));
    roundtrip::<PtyLeaseFenceCommitAndReleaseResult>(json!({"committed": true}));
    assert!(serde_json::from_value::<PtyLeaseFenceCommitAndReleaseResult>(json!({})).is_err());
    let error = RpcError::permission_denied("lease fence expired");
    assert_eq!(error.code, -32008);
    assert_eq!(error.data.code.as_deref(), Some("permission_denied"));
}

#[test]
fn omitted_hello_features_do_not_enable_attachments_or_fences() {
    let mut host =
        json!({"protocol_version": 1, "host_id": "host", "boot_generation": 1, "conn_id": 2});
    let mut terminal =
        json!({"protocol_version": 1, "server_id": "host", "boot_generation": 1, "conn_id": 2});
    assert!(
        !serde_json::from_value::<HostHelloResult>(host.clone())
            .unwrap()
            .supports_session_attachments()
    );
    assert!(
        serde_json::from_value::<HelloResult>(terminal.clone())
            .unwrap()
            .features
            .is_empty()
    );
    host["features"] = json!(["session_attachments_v1"]);
    terminal["features"] = json!(["lease_fence_v1"]);
    assert!(roundtrip::<HostHelloResult>(host).supports_session_attachments());
    assert_eq!(
        roundtrip::<HelloResult>(terminal).features,
        [FEATURE_LEASE_FENCE_V1]
    );
}

fn assert_invalid<T>(result: Result<T, RpcError>) {
    assert_eq!(
        result.err().unwrap().data.code.as_deref(),
        Some("invalid_params")
    );
}

#[test]
fn manifest_bounds_and_component_ids() {
    let mut begin = roundtrip::<AttachmentStageBeginParams>(begin_wire());
    let mut item = begin.items.pop().unwrap();
    assert_invalid(begin.validate());
    begin.items = vec![item.clone(); MAX_ATTACHMENT_ITEMS];
    begin.validate().unwrap();
    begin.items.push(item.clone());
    assert_invalid(begin.validate());
    item.byte_len = MAX_ATTACHMENT_FILE_BYTES;
    begin.items = vec![item.clone(); 4];
    begin.items[3].byte_len = MAX_ATTACHMENT_BATCH_BYTES - 3 * MAX_ATTACHMENT_FILE_BYTES;
    begin.validate().unwrap();
    begin.items[3].byte_len += 1;
    assert_invalid(begin.validate());
    begin.items = vec![item];
    for len in [0, MAX_ATTACHMENT_FILE_BYTES + 1, u64::MAX] {
        begin.items[0].byte_len = len;
        assert_invalid(begin.validate());
    }
    begin.items[0].byte_len = 1;
    begin.items[0].sha256 = "g".repeat(64);
    assert_invalid(begin.validate());
    begin.items[0].sha256 = "f".repeat(64);
    begin.session_id = "../escape".into();
    assert_invalid(begin.validate());
    validate_attachment_upload_id(&generate_attachment_upload_id().unwrap()).unwrap();
    assert!(is_attachment_staged_batch_id(
        &generate_attachment_staged_batch_id().unwrap()
    ));
    for id in [".", "..", "../upl_x", "upl_\\x", "upl_c:x", BATCH] {
        assert_invalid(validate_attachment_upload_id(id));
    }
    for id in [".", "..", "../bat_x", "bat_\\x", "bat_c:x", UPLOAD] {
        assert!(!is_attachment_staged_batch_id(id));
    }
}

#[test]
fn chunk_decoding_bounds_even_at_same_encoded_length() {
    let mut chunk = AttachmentStageChunkParams {
        upload_id: UPLOAD.into(),
        item_index: MAX_ATTACHMENT_ITEMS - 1,
        offset: MAX_ATTACHMENT_FILE_BYTES - 1,
        data_b64: String::new(),
    };
    assert_invalid(chunk.decode_chunk());
    chunk.data_b64 = "????".into();
    assert_invalid(chunk.decode_chunk());
    chunk.data_b64 = encode_base64(&vec![0; ATTACHMENT_CHUNK_MAX_BYTES]);
    assert_eq!(
        chunk.decode_chunk().unwrap().len(),
        ATTACHMENT_CHUNK_MAX_BYTES
    );
    chunk.data_b64 = encode_base64(&vec![0; ATTACHMENT_CHUNK_MAX_BYTES + 1]);
    assert_eq!(chunk.data_b64.len(), ATTACHMENT_CHUNK_MAX_B64_BYTES);
    assert_invalid(chunk.decode_chunk());
    chunk.data_b64 = "AQ==".into();
    chunk.offset += 1;
    assert_invalid(chunk.decode_chunk());
    chunk.offset = 0;
    chunk.item_index += 1;
    assert_invalid(chunk.decode_chunk());
}
