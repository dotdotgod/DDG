//! Multi-host transport dialer:
//! 1. Local Unix socket (auto-starts local `ddg-host serve` when default)
//! 2. Authenticated Cloud terminal stream.

use crate::profile::{HostProfile, HostTransport};
use ddg_agents_os::ipc::{AsyncStream, connect_async, split};
use ddg_agents_proto::frame::{CONTROL_CHANNEL, FrameKind, encode_frame};
use ddg_agents_proto::host::HostHelloResult;
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_proto::rpc::{ErrorKind, Request, Response, RpcError, error_code};
use ddg_agents_proto::terminal::{HelloParams, PROTOCOL_VERSION};
use serde_json::{Value, json};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub(crate) const CATALOG_SUBSCRIBE: &str = "host.catalog_subscribe";
pub(crate) const INITIAL_CATALOG_ID: u64 = 2;

const MAX_BANNER_LINES: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialPolicy {
    Standard,
    RequirePinnedHostId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialErrorKind {
    InvalidProfile,
    SecurityBlocked,
    HostKeyMismatch,
    AuthRequired,
    HostIdMismatch,
    HostNotInstalled,
    ProtocolIncompatible,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialError {
    pub kind: DialErrorKind,
    pub(crate) retry_floor: Duration,
    pub message: String,
    pub remote_protocol: Option<u32>,
    pub remote_version: Option<String>,
}

impl DialError {
    pub fn new(kind: DialErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            retry_floor: Duration::ZERO,
            message: message.into(),
            remote_protocol: None,
            remote_version: None,
        }
    }

    fn protocol_incompatible(
        message: String,
        remote_protocol: Option<u32>,
        remote_version: Option<String>,
    ) -> Self {
        Self {
            remote_protocol,
            remote_version,
            ..Self::new(DialErrorKind::ProtocolIncompatible, message)
        }
    }
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for DialError {}

/// Convert to a wire-safe error. Keep raw transport diagnostics local.
impl From<DialError> for RpcError {
    fn from(error: DialError) -> Self {
        let message = sanitize_dial_error(&error.message);
        match error.kind {
            DialErrorKind::SecurityBlocked
            | DialErrorKind::HostKeyMismatch
            | DialErrorKind::HostIdMismatch => Self::host_security_blocked(message),
            DialErrorKind::AuthRequired => Self::host_auth_required(message),
            DialErrorKind::InvalidProfile => Self::invalid_params(message),
            DialErrorKind::ProtocolIncompatible => Self::with_code(
                ErrorKind::InvalidParams,
                error_code::PROTOCOL_INCOMPATIBLE,
                message,
                error.remote_protocol.map(|remote_protocol| {
                    let mut hint = json!({"remote_protocol": remote_protocol});
                    if let Some(version) = error.remote_version {
                        hint["remote_version"] = json!(version);
                    }
                    hint.to_string()
                }),
            ),
            DialErrorKind::Unavailable | DialErrorKind::HostNotInstalled => {
                Self::host_offline(message)
            }
        }
    }
}

/// Redacts diagnostics with path, SSH identity or user markers rather than guessing
/// where an unquoted path ends. Use the structured error code for classification.
pub fn sanitize_dial_error(err: &str) -> String {
    let clean = sanitize_display_text(err, usize::MAX);
    let lower = clean.to_ascii_lowercase();
    if err.contains(['/', '\\', '@'])
        || err
            .split_whitespace()
            .chain(clean.split_whitespace())
            .any(|word| {
                let word = word.trim_start_matches(['\'', '"', '(', '[']);
                word.starts_with("-i") || word.starts_with("-l")
            })
        || [
            "identity file",
            "identityfile",
            "private key",
            "knownhostsfile",
            "attempt key:",
            "load key",
            "local socket",
            "start local ddg-host",
            "local ddg-host did not listen",
            "authenticating to",
            " user ",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return "transport diagnostic redacted".into();
    }
    clean
        .trim()
        .chars()
        .filter(|ch| !matches!(ch, '\u{2028}' | '\u{2029}'))
        .take(512)
        .collect()
}

pub struct FramedTransport {
    pub hello: HostHelloResult,
    pub reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    pub writer: Box<dyn AsyncWrite + Unpin + Send>,
}

pub fn default_local_host_sock() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let run_dir = ddg_agents_os::paths::run_dir()?;
    #[cfg(unix)]
    let run_dir = if let Some(dir) = std::env::var_os("DDG_RUN_DIR") {
        PathBuf::from(dir)
    } else if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        PathBuf::from(xdg).join("ddg")
    } else if let Some(dir) = std::env::var_os("DDG_STATE_DIR") {
        PathBuf::from(dir)
    } else if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(xdg).join("ddg")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join(".local/state/ddg")
    } else {
        return Err(io::Error::other(
            "cannot resolve local host.sock path (set HOME or DDG_RUN_DIR)",
        ));
    };
    Ok(run_dir.join("host.sock"))
}

fn find_local_host_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("DDG_AGENTS_HOST_BIN") {
        return PathBuf::from(bin);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(format!("ddg-host{}", std::env::consts::EXE_SUFFIX));
        if sibling.is_file() {
            return sibling;
        }
    }
    #[cfg(windows)]
    if let Ok(dir) = ddg_agents_os::paths::bin_dir() {
        let candidate = dir.join("ddg-host.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("ddg-host")
}

async fn ensure_local_host_running(sock_path: &Path) -> Result<AsyncStream, DialError> {
    if let Ok(stream) = connect_async(sock_path).await {
        return Ok(stream);
    }
    let bin = find_local_host_bin();
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    ddg_agents_os::process::spawn_detached(cmd).map_err(|e| {
        DialError::new(
            DialErrorKind::Unavailable,
            format!(
                "failed to start local ddg-host ({}): {e}",
                bin.display()
            ),
        )
    })?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(stream) = connect_async(sock_path).await {
            return Ok(stream);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Err(DialError::new(
        DialErrorKind::Unavailable,
        format!(
            "local ddg-host did not listen within 5s at {}",
            sock_path.display()
        ),
    ))
}

/// Opens the configured transport, runs the plain NDJSON `hello { framed: true }`
/// handshake (skipping non-JSON login banners), verifies `expected_host_id`, and
/// returns the upgraded 9-byte binary framed stream.
pub async fn dial(profile: &HostProfile, client_id: &str) -> Result<FramedTransport, DialError> {
    dial_with_policy(profile, client_id, DialPolicy::Standard).await
}

// Existing GUI callers use this name.
pub use dial as dial_and_handshake;

pub async fn dial_with_policy(
    profile: &HostProfile,
    client_id: &str,
    policy: DialPolicy,
) -> Result<FramedTransport, DialError> {
    dial_scoped(profile, client_id, policy, None).await
}

pub async fn dial_scoped(
    profile: &HostProfile,
    client_id: &str,
    policy: DialPolicy,
    operator: Option<&crate::mesh::OperatorDial>,
) -> Result<FramedTransport, DialError> {
    dial_scoped_inner(profile, client_id, policy, operator, false)
        .await
        .map(|(transport, _)| transport)
}

pub(crate) async fn dial_scoped_inner(
    profile: &HostProfile,
    client_id: &str,
    policy: DialPolicy,
    operator: Option<&crate::mesh::OperatorDial>,
    managed: bool,
) -> Result<(FramedTransport, bool), DialError> {
    let expected = profile.expected_host_id.as_deref();
    let cloud = matches!(profile.transport, HostTransport::CloudMesh { .. });
    if (cloud || policy == DialPolicy::RequirePinnedHostId) && expected.is_none_or(|id| id.trim().is_empty()) {
        return Err(DialError::new(
            DialErrorKind::SecurityBlocked,
            "a pinned expected_host_id is required",
        ));
    }
    profile
        .validate()
        .map_err(|e| DialError::new(DialErrorKind::InvalidProfile, e))?;

    let (initial, catalog_sent) = if cloud {
        terminal_initial_bytes(client_id, managed)
    } else {
        (Vec::new(), false)
    };
    let (read_half, write_half): (
        Box<dyn AsyncRead + Unpin + Send>,
        Box<dyn AsyncWrite + Unpin + Send>,
    ) = match &profile.transport {
        HostTransport::CloudMesh { cloud_origin, organization_id, machine_id } => {
            let operator = operator.filter(|op| &op.scope.cloud_origin == cloud_origin && &op.scope.organization_id == organization_id)
                .ok_or_else(|| DialError::new(DialErrorKind::SecurityBlocked, "a matching mesh operator session is required"))?;
            if operator.machine.to_string() != *machine_id {
                return Err(DialError::new(DialErrorKind::SecurityBlocked, "mesh target scope mismatch"));
            }
            // Managed mesh dials use Standard; one-shot mesh dials require a pin explicitly.
            let stream = dial_quic_inner(
                operator,
                expected.expect("Cloud pin validated"),
                policy == DialPolicy::Standard,
                &initial,
            )
            .await?;
            let (r, w) = tokio::io::split(stream);
            (Box::new(r), Box::new(w))
        }
        HostTransport::Local { sock_path } => {
            let stream = match sock_path {
                Some(path) => connect_async(Path::new(path)).await.map_err(|e| {
                    DialError::new(
                        DialErrorKind::Unavailable,
                        format!("failed to connect to local socket {path}: {e}"),
                    )
                })?,
                None => {
                    let path = default_local_host_sock()
                        .map_err(|e| DialError::new(DialErrorKind::Unavailable, e.to_string()))?;
                    ensure_local_host_running(&path).await?
                }
            };
            let (r, w) = split(stream);
            (Box::new(r), Box::new(w))
        }
    };
    let hello_to_send = initial.is_empty().then_some(client_id);
    let result = handshake(read_half, write_half, hello_to_send, expected)
        .await
        .map(|transport| (transport, catalog_sent));
    if cloud {
        result.map_err(|error| DialError::new(error.kind, match error.kind {
            DialErrorKind::HostIdMismatch => "mesh host identity does not match its pin",
            DialErrorKind::ProtocolIncompatible => "mesh host protocol is incompatible",
            _ => "mesh host handshake failed",
        }))
    } else {
        result
    }
}

pub(crate) async fn dial_quic(dial: &crate::mesh::OperatorDial, expected: &str) -> Result<ddg_agents_mesh::Stream, DialError> {
    dial_quic_inner(dial, expected, false, &[]).await
}

async fn dial_quic_inner(
    dial: &crate::mesh::OperatorDial,
    expected: &str,
    use_hint: bool,
    initial: &[u8],
) -> Result<ddg_agents_mesh::Stream, DialError> {
    let hint = use_hint.then_some(&dial.reconnect_hint);
    let slot = dial.relay_slot.as_ref().filter(|_| use_hint);
    if let Some(slot) = slot
        && let Some(endpoint) = slot.available(&dial.scope)
    {
        let id = endpoint.endpoint_id();
        let grant = pinned_grant(dial, expected, &id).await?;
        // Recheck after the await: logout, expiry or a scope change can retire the slot.
        if endpoint.relay_matches(&grant.relay_url).map_err(mesh_dial_error)?
            && slot.available(&dial.scope).is_some_and(|ep| ep.endpoint_id() == id)
        {
            return endpoint.connect(&grant.host_endpoint_id, &grant.relay_url, grant.grant_id, hint, initial)
                .await.map_err(mesh_dial_error);
        }
        // A discarded grant for the warm key cannot be used by the cold endpoint.
    }
    let operator = ddg_agents_mesh::Operator::default();
    let grant = pinned_grant(dial, expected, &operator.endpoint_id()).await?;
    operator.connect_with_hint(
        &grant.host_endpoint_id, &grant.relay_url, grant.grant_id, hint, initial,
    ).await.map_err(mesh_dial_error)
}

fn grant_error(error: ddg_agents_cloud::Error) -> DialError {
    use ddg_agents_cloud::Error as Cloud;
    use DialErrorKind::*;
    let (kind, delay) = match error {
        Cloud::SignedOut | Cloud::ReauthRequired | Cloud::Api { status: 401, .. } => (AuthRequired, 0),
        Cloud::Denied | Cloud::Api { status: 403, .. } => (SecurityBlocked, 0),
        Cloud::Input | Cloud::Api { status: 400 | 404, .. } => (InvalidProfile, 0),
        Cloud::Api { status: 429, .. } => (Unavailable, 30),
        Cloud::Api { status: 409, .. } => (Unavailable, 5),
        _ => (Unavailable, 0),
    };
    let mut err = DialError::new(kind, format!("Connection grant: {error}"));
    err.retry_floor = Duration::from_secs(delay);
    err
}

async fn pinned_grant(
    dial: &crate::mesh::OperatorDial, expected: &str, endpoint: &str,
) -> Result<ddg_agents_cloud::quic::Grant, DialError> {
    let grant = dial.operator.quic_connect(dial.machine, dial.session, endpoint).await
        .map_err(grant_error)?;
    if grant.host_id != expected {
        return Err(DialError::new(DialErrorKind::HostIdMismatch, "Cloud grant host identity does not match its pin"));
    }
    Ok(grant)
}

fn mesh_dial_error(err: ddg_agents_mesh::Error) -> DialError {
    use ddg_agents_mesh::Error as Mesh;
    DialError::new(match err {
        Mesh::Denied | Mesh::Revoked | Mesh::InvalidEndpointId | Mesh::InvalidRelayUrl | Mesh::InvalidGrantId => DialErrorKind::SecurityBlocked,
        _ => DialErrorKind::Unavailable,
    }, err.to_string())
}

fn terminal_initial_bytes(client_id: &str, managed: bool) -> (Vec<u8>, bool) {
    // Caller IDs stay post-ack; only these fixed, non-secret requests go early.
    if !matches!(client_id, "ddg-native" | "ddg-cli") {
        return (Vec::new(), false);
    }
    let mut initial = hello_line(client_id).into_bytes();
    let catalog_sent = managed && client_id == "ddg-native";
    if catalog_sent {
        let req = Request::new(INITIAL_CATALOG_ID, CATALOG_SUBSCRIBE, json!({}));
        let payload = serde_json::to_vec(&req).expect("serializable");
        initial.extend(encode_frame(CONTROL_CHANNEL, FrameKind::Data, &payload).expect("fixed frame"));
    }
    (initial, catalog_sent)
}

fn hello_line(client_id: &str) -> String {
    let req = Request::new(
        1,
        "hello",
        json!(HelloParams {
            protocol_version: PROTOCOL_VERSION,
            framed: true,
            client_id: Some(client_id.into()),
        }),
    );
    format!("{}\n", serde_json::to_string(&req).expect("serializable"))
}

async fn handshake(
    read_half: Box<dyn AsyncRead + Unpin + Send>,
    mut write_half: Box<dyn AsyncWrite + Unpin + Send>,
    hello_to_send: Option<&str>,
    expected: Option<&str>,
) -> Result<FramedTransport, DialError> {
    if let Some(client_id) = hello_to_send {
        let line = hello_line(client_id);
        if let Err(e) = write_half.write_all(line.as_bytes()).await {
            return Err(DialError::new(DialErrorKind::Unavailable, format!("write hello failed: {e}")));
        }
        let _ = write_half.flush().await;
    }

    let mut reader = BufReader::new(read_half);
    let hello = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_hello_reply(&mut reader)).await
        .map_err(|_| DialError::new(DialErrorKind::Unavailable, "handshake timed out waiting for hello reply"))??;

    if let Some(expected) = expected
        && expected != hello.host_id
    {
        return Err(DialError::new(
            DialErrorKind::HostIdMismatch,
            format!(
                "connected host_id {:?} does not match expected {:?}",
                hello.host_id, expected
            ),
        ));
    }

    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(DialError::protocol_incompatible(
            format!(
                "protocol mismatch: local {PROTOCOL_VERSION}, remote {}",
                hello.protocol_version
            ),
            Some(hello.protocol_version),
            hello.app_version,
        ));
    }

    Ok(FramedTransport {
        hello,
        reader,
        writer: write_half,
    })
}

async fn read_hello_reply<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<HostHelloResult, DialError> {
    let unavailable = |message| DialError::new(DialErrorKind::Unavailable, message);
    let mut buf = String::new();
    for _ in 0..MAX_BANNER_LINES {
        buf.clear();
        let n = reader
            .read_line(&mut buf)
            .await
            .map_err(|e| unavailable(format!("read hello reply failed: {e}")))?;
        if n == 0 {
            return Err(unavailable("connection closed before hello reply".into()));
        }
        let trimmed = buf.trim();
        if !trimmed.starts_with('{') {
            // Skip remote shell login banner / MOTD lines.
            continue;
        }
        let Ok(resp) = serde_json::from_str::<Response>(trimmed) else {
            continue;
        };
        if resp.id != json!(1) {
            continue;
        }
        if let Some(err) = resp.error {
            if err.data.code.as_deref() == Some(error_code::PROTOCOL_INCOMPATIBLE) {
                #[derive(Default, serde::Deserialize)]
                struct ProtocolHint {
                    remote_protocol: Option<u32>,
                    remote_version: Option<String>,
                }
                let hint = err
                    .data
                    .hint
                    .as_deref()
                    .and_then(|hint| serde_json::from_str::<ProtocolHint>(hint).ok())
                    .unwrap_or_default();
                return Err(DialError::protocol_incompatible(
                    sanitize_dial_error(&err.message),
                    hint.remote_protocol,
                    hint.remote_version,
                ));
            }
            return Err(unavailable(format!("hello rejected: {}", err.message)));
        }
        let val = resp.result.unwrap_or(Value::Null);
        return serde_json::from_value::<HostHelloResult>(val)
            .map_err(|e| unavailable(format!("invalid hello result: {e}")));
    }
    Err(unavailable(format!(
        "exceeded {MAX_BANNER_LINES} banner lines without JSON-RPC hello reply"
    )))
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;

    use super::*;

    #[test]
    fn grant_errors_preserve_status_and_control_retries() {
        use ddg_agents_cloud::{ApiCode, Error};
        use DialErrorKind::*;
        for (status, code, kind, delay) in [
            (400, ApiCode::InvalidRequest, InvalidProfile, 0),
            (401, ApiCode::Unknown, AuthRequired, 0),
            (403, ApiCode::Unknown, SecurityBlocked, 0),
            (404, ApiCode::MachineNotFound, InvalidProfile, 0),
            (409, ApiCode::HostEndpointUnavailable, Unavailable, 5),
            (429, ApiCode::MeshGrantLimit, Unavailable, 30),
            (503, ApiCode::Unknown, Unavailable, 0),
        ] {
            let err = grant_error(Error::Api { status, code });
            assert_eq!((err.kind, err.retry_floor), (kind, Duration::from_secs(delay)));
            assert!(err.message.contains(&format!("HTTP {status}: {code}")));
        }
    }

    #[tokio::test]
    async fn pinned_policy_rejects_missing_ids_before_opening_transport() {
        for expected_host_id in [None, Some("".into()), Some("   ".into())] {
            let profile = HostProfile {
                expected_host_id,
                transport: HostTransport::Local {
                    sock_path: Some("/nonexistent/ddg.sock".into()),
                },
                ..HostProfile::local_default()
            };
            let err = dial_with_policy(&profile, "test", DialPolicy::RequirePinnedHostId)
                .await
                .err()
                .expect("unpinned profile must not dial");
            assert_eq!(err.kind, DialErrorKind::SecurityBlocked);
            assert_eq!(
                RpcError::from(err).data.code.as_deref(),
                Some("host_security_blocked")
            );
        }
    }

    #[tokio::test]
    async fn pinned_handshake_checks_the_peer_host_id() {
        let peer = HostHelloResult {
            protocol_version: PROTOCOL_VERSION,
            host_id: "peer".into(),
            boot_generation: 1,
            conn_id: 2,
            features: vec![],
            app_version: None,
            platform: None,
            terminal_server_version: None,
            holder_protocol_version: None,
            active_pty_count: None,
            rollback_version: None,
        };
        for expected in ["peer", "different"] {
            let (client, server) = tokio::io::duplex(4096);
            let (read, write) = tokio::io::split(client);
            let hello = peer.clone();
            let serve = tokio::spawn(async move {
                let mut server = BufReader::new(server);
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                assert_eq!(
                    serde_json::from_str::<Request>(&line).unwrap().method,
                    "hello"
                );
                let response = Response::ok(json!(1), json!(hello));
                server
                    .write_all(format!("{}\n", json!(response)).as_bytes())
                    .await
                    .unwrap();
            });
            let result = handshake(
                Box::new(read),
                Box::new(write),
                Some("test"),
                Some(expected),
            )
            .await;
            serve.await.unwrap();
            if expected == "peer" {
                assert_eq!(result.ok().unwrap().hello, peer);
            } else {
                let err = result.err().unwrap();
                assert_eq!(err.kind, DialErrorKind::HostIdMismatch);
                assert_eq!(
                    RpcError::from(err).data.code.as_deref(),
                    Some("host_security_blocked")
                );
            }
        }
    }

    #[tokio::test]
    async fn pipelined_catalog_is_fixed_and_hello_is_validated_before_returning_buffer() {
        use ddg_agents_proto::frame::read_frame;

        for managed in [false, true] {
            for client_id in [&"\n".repeat(4096), "custom", "ddg-native", "ddg-cli"] {
                let (initial, sent) = terminal_initial_bytes(client_id, managed);
                assert_eq!(sent, managed && client_id == "ddg-native");
                if !matches!(client_id, "ddg-native" | "ddg-cli") {
                    assert!(initial.is_empty());
                    continue;
                }
                let line = hello_line(client_id);
                let mut tail = initial.strip_prefix(line.as_bytes()).unwrap();
                if sent {
                    let frame = read_frame(&mut tail).unwrap().unwrap();
                    assert_eq!((frame.channel, frame.kind), (CONTROL_CHANNEL, FrameKind::Data));
                    let req: Request = serde_json::from_slice(&frame.payload).unwrap();
                    assert_eq!((req.id, req.method.as_str(), req.params), (json!(2), "host.catalog_subscribe", json!({})));
                }
                assert!(tail.is_empty());
            }
        }
        for (host_id, protocol_version, error) in [
            ("pinned", PROTOCOL_VERSION, None),
            ("other", PROTOCOL_VERSION, Some(DialErrorKind::HostIdMismatch)),
            ("pinned", PROTOCOL_VERSION + 1, Some(DialErrorKind::ProtocolIncompatible)),
        ] {
            let (mut client, mut peer) = tokio::io::duplex(4096);
            let (initial, sent) = terminal_initial_bytes("ddg-native", true);
            assert!(sent);
            client.write_all(&initial).await.unwrap();
            let mut first_write = vec![0; initial.len()];
            peer.read_exact(&mut first_write).await.unwrap();
            assert_eq!(first_write, initial);
            let reply = Response::ok(json!(1), json!(HostHelloResult {
                protocol_version,
                host_id: host_id.into(),
                boot_generation: 1,
                conn_id: 2,
                features: vec![],
                app_version: None,
                platform: None,
                terminal_server_version: None,
                holder_protocol_version: None,
                active_pty_count: None,
                rollback_version: None,
            }));
            let catalog = Response::ok(json!(2), json!({"seq": 1}));
            let frame = encode_frame(CONTROL_CHANNEL, FrameKind::Data, &serde_json::to_vec(&catalog).unwrap()).unwrap();
            let mut replies = format!("{}\n", json!(reply)).into_bytes();
            replies.extend_from_slice(&frame);
            peer.write_all(&replies).await.unwrap();
            let (read, write) = tokio::io::split(client);
            let result = handshake(
                Box::new(read),
                Box::new(write),
                None,
                Some("pinned"),
            )
            .await;
            match result {
                Ok(mut transport) => {
                    assert!(error.is_none());
                    assert_eq!(transport.reader.buffer(), frame);
                    let mut reply = vec![0; frame.len()];
                    transport.reader.read_exact(&mut reply).await.unwrap();
                    assert_eq!(reply, frame);
                }
                Err(err) => assert_eq!(Some(err.kind), error),
            }
            let mut extra = Vec::new();
            peer.read_to_end(&mut extra).await.unwrap();
            assert!(extra.is_empty(), "duplicate hello");
        }
    }

    #[test]
    fn sensitive_diagnostics_are_redacted() {
        for (message, sensitive) in [
            (
                "offending key in /Users/alice/keys and work/known_hosts:1",
                "alice",
            ),
            ("socket /home/bob/private.sock", "private.sock"),
            ("key ~/.ssh/my-key", "my-key"),
            ("ssh -i \"private key\" peer", "private key"),
            ("ssh -ikey.pem peer", "key.pem"),
            ("local-user@peer: denied", "local-user"),
            ("Authenticating to peer as 'local-user'", "local-user"),
            (
                "failed to connect to local socket private.sock",
                "private.sock",
            ),
        ] {
            assert!(!sanitize_dial_error(message).contains(sensitive));
            let error = RpcError::from(DialError::new(DialErrorKind::AuthRequired, message));
            assert!(!error.message.contains(sensitive));
        }
        let clean = sanitize_dial_error("connection \u{2028}refused\r\n\x1b\u{202e}");
        assert_eq!(clean, "connection refused");
        assert!(sanitize_dial_error(&"🦀".repeat(2048)).chars().count() <= 512);
    }

    #[tokio::test]
    async fn coded_protocol_rejection_retains_optional_peer_metadata() {
        let hint = r#"{"remote_protocol":42,"remote_version":"2.0.0"}"#;
        for (input, expected) in [
            (Some(hint), Some(42)),
            (Some("invalid"), None),
            (None, None),
        ] {
            let response = Response::err(
                json!(1),
                RpcError::with_code(
                    ErrorKind::InvalidParams,
                    error_code::PROTOCOL_INCOMPATIBLE,
                    "incompatible",
                    input.map(str::to_owned),
                ),
            );
            let wire = format!("{}\n", json!(response));
            let err = read_hello_reply(&mut BufReader::new(wire.as_bytes()))
                .await
                .unwrap_err();
            assert_eq!(err.kind, DialErrorKind::ProtocolIncompatible);
            assert_eq!(err.remote_protocol, expected);
            assert_eq!(err.remote_version.as_deref(), expected.map(|_| "2.0.0"));
            let wire = RpcError::from(err);
            assert_eq!(
                wire.data.code.as_deref(),
                Some(error_code::PROTOCOL_INCOMPATIBLE)
            );
            assert_eq!(wire.data.hint.as_deref(), expected.map(|_| hint));
        }
    }

    #[tokio::test]
    async fn skips_motd_banner_lines_until_hello_reply() {
        let wire = concat!(
            "Welcome to Ubuntu 24.04 LTS!\n",
            "Last login: Mon Nov 25 00:00:00 2026\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol_version\":1,\"host_id\":\"h-1\",\"boot_generation\":2,\"conn_id\":9,\"features\":[]}}\n"
        );
        let mut reader = BufReader::new(wire.as_bytes());
        let hello = read_hello_reply(&mut reader).await.unwrap();
        assert_eq!(hello.host_id, "h-1");
        assert_eq!(hello.conn_id, 9);
    }
}
