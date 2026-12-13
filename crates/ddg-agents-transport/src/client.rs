//! Framed async client for `ddg-host` with auto-reconnect, automatic
//! `CREDIT` replenishment, single-controller notifications, and strict input
//! dropping while disconnected (never queues keystrokes across reconnects).

use crate::AGENT_ACTIVITY_V1;
use crate::dial::{
    DialError, DialErrorKind, DialPolicy, FramedTransport,
    sanitize_dial_error,
};
use crate::presets::BUILTIN_AGENT_PRESETS;
use crate::profile::HostProfile;
use ddg_agents_proto::frame::{
    CONTROL_CHANNEL, DATA_CHUNK, FrameKind, HEADER_LEN, INITIAL_CREDIT, MAX_PENDING, decode_header,
    decode_resize, encode_frame,
};
use ddg_agents_proto::host::{
    AgentPresetDetection, FEATURE_AGENT_PRESETS_V1, FEATURE_DEFAULT_SIZE_FIT_V1,
    FEATURE_PLUGINS_V1, FEATURE_ROOM_ICONS_V1, FEATURE_TAB_CREATE_NAME_V1,
    HostAgentPresetsDetectParams, HostAgentPresetsDetectResult, PresetDetectStatus,
};
use ddg_agents_proto::host::{
    Catalog, CatalogSubscribeResult, ExecutorSpec,
    FEATURE_ROOM_DELETE_V1, RoomDeleteParams, RoomDeleteResult,
    HostEvent as WireHostEvent, HostHelloResult,
    ListHostsParams, ListHostsResult, MsgRecvParams, MsgRecvResult, MsgSendParams, MsgSendResult,
    MsgSubscribeParams, MsgSubscribeResult, PluginActionRunParams, PluginActionRunResult,
    PluginBadgesGetParams, PluginBadgesGetResult, PluginOverlayCloseParams, PluginOverlayCloseResult,
    PluginOverlayPromoteParams, PluginOverlayPromoteResult, PluginStreamEvent, PluginSubscribeResult,
    RelayAttachResult, ResetNotice, RoomCreateParams,
    RoomCreateResult, RoomIconGetParams, RoomIconGetResult, RoomId, RoomLayout, RoomRenameParams,
    RoomRenameResult, RoomSetLayoutParams, RoomSetLayoutResult, RoomUpdateParams, RoomUpdateResult,
    SessionCloseParams, SessionCloseResult, SessionCreateParams,
    SessionCreateResult, SessionListParams, SessionListResult, SessionMoveParams,
    SessionMoveResult, SessionMoveTarget, SessionRestartParams, SessionRestartResult,
    SessionScreenParams, SessionScreenResult, SessionWriteParams, SessionWriteResult, TabActivity,
    TabAttachParams, TabAttachResult, TabCloseCascadeParams, TabCloseCascadeResult, TabCloseParams,
    TabCloseResult, TabCreateParams,
    TabCreateResult, TabId, TabMarkSeenParams, TabMarkSeenResult, TabMoveParams, TabMsgSendParams,
    TabRenameParams, TabRenameResult, TabRestartParams, TabRestartResult, TabScreenParams,
    TabSplitParams, TabSplitResult, TabWriteParams,
};
use ddg_agents_proto::host::{
    SessionWorktreeCreateParams, SessionWorktreeListParams, SessionWorktreeRemoveParams,
    WorktreeCreateParams, WorktreeCreateResult, WorktreeListParams, WorktreeListResult,
    WorktreeRemoveParams, WorktreeRemoveResult,
};
use ddg_agents_proto::host::{
    FEATURE_AGENT_RESUME_V1, RecoveryCancelParams, RecoveryCancelResult, RecoverySnapshotParams,
    RecoverySnapshotResult, RecoveryStartParams, RecoveryStartResult, ResumePolicyGetParams,
    ResumeHooksInstallParams, ResumeHooksInstallResult, ResumeHooksStatusParams,
    ResumeHooksStatusResult, ResumeHooksUninstallParams, ResumeHooksUninstallResult,
    ResumePolicyGetResult, ResumePolicySetParams, ResumePolicySetResult, TabResumeParams,
    TabResumeResult, TabSetResumeExcludedParams, TabSetResumeExcludedResult,
};
use ddg_agents_proto::host::{
    ATTACHMENT_CHUNK_MAX_BYTES, AttachmentStageAbortParams, AttachmentStageAbortResult,
    AttachmentStageBeginParams,
    AttachmentStageBeginResult, AttachmentStageChunkParams, AttachmentStageChunkResult,
    AttachmentStageCommitParams, AttachmentStageCommitResult, ManagedRootOs,
    is_attachment_staged_batch_id, validate_attachment_upload_id,
};
use ddg_agents_proto::id::encode_base64;
use ddg_agents_proto::rpc::{ErrorKind, JSONRPC_VERSION, Notification, Request, Response, RpcError};
use ddg_agents_proto::terminal::{
    AgentStatus, ControlMode, ForegroundHint, PingResult, PtyClaimControlResult,
    PtyReleaseControlResult,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};

#[path = "stream.rs"]
mod stream;
pub use stream::{MessageStreamHandle, RelayStreamHandle, StreamError};
use stream::{NdjsonStream, StreamIngress, send_close};

const RPC_TIMEOUT: Duration = Duration::from_secs(15);
// Up to 65 sequential PTY kills/reaps can exceed the default RPC timeout.
const CASCADE_CLOSE_RPC_TIMEOUT: Duration = Duration::from_secs(120);
/// Transport-local error code: a destructive RPC never made it into the writer queue.
pub const CLOSE_REQUEST_NOT_SENT: &str = "close_request_not_sent";
// Allow time for a Git mutation and the follow-up inventory.
const WORKTREE_RPC_TIMEOUT: Duration = Duration::from_secs(90);
const PRESET_DETECT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PRESET_DETECTION_ITEMS: usize = 32;

/// Only a method-not-found reply makes it safe to attempt a single close instead.
pub fn is_unsupported_tab_close_cascade(error: &RpcError) -> bool {
    error.data.code.is_none()
        && ((error.data.kind == ErrorKind::NotFound
            && error.message == r#"unknown method "host.tab_close_cascade""#)
            || error.code == -32601)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresetDetectOutcome {
    Unsupported,
    Detected(Vec<AgentPresetDetection>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresetDetectError {
    Rpc(RpcError),
    Protocol(String),
}

impl std::fmt::Display for PresetDetectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rpc(error) => f.write_str(&error.message),
            Self::Protocol(message) => write!(f, "invalid preset detection response: {message}"),
        }
    }
}

impl std::error::Error for PresetDetectError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected {
        host_id: String,
        conn_id: u64,
        features: Vec<String>,
    },
    Reconnecting {
        attempt: u32,
        reason: String,
    },
    HostKeyMismatch(String),
    AuthRequired(String),
    HostNotInstalled(String),
    ProtocolIncompatible {
        local_protocol: u32,
        /// Zero if a protocol rejection supplied no remote version number.
        remote_protocol: u32,
        remote_version: Option<String>,
        message: String,
    },
    Disconnected(String),
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    StateChanged(ConnectionState),
    VersionInfo {
        app_version: Option<String>,
        platform: Option<String>,
        terminal_server_version: Option<String>,
        holder_protocol_version: Option<u32>,
        active_pty_count: Option<u32>,
        rollback_version: Option<String>,
    },
    CatalogSubscribed {
        seq: u64,
        catalog: Catalog,
        reset_notice: Option<ResetNotice>,
        activities: Vec<TabActivity>,
    },
    CatalogChanged {
        seq: u64,
        catalog: Catalog,
    },
    TabActivityChanged {
        tab_id: TabId,
        room_id: RoomId,
        run_generation: u64,
        agent_status: Option<AgentStatus>,
        foreground: Option<ForegroundHint>,
        activity_seq: u64,
        seen_seq: u64,
    },
    TabSeenChanged {
        tab_id: TabId,
        run_generation: u64,
        activity_seq: u64,
        seen_seq: u64,
    },
    TabControlChanged {
        tab_id: TabId,
        pty_id: u32,
        mode: ControlMode,
        control_epoch: u64,
    },
    ExternalInput {
        session_id: TabId,
        pty_id: u32,
        run_generation: u64,
        byte_len: u32,
        from_session_id: TabId,
        from_host_id: String,
        is_remote: bool,
    },
    SessionExited {
        session_id: TabId,
        room_id: RoomId,
        run_generation: u64,
        exit_code: Option<i32>,
    },
    StreamData {
        tab_id: TabId,
        channel: u32,
        bytes: Vec<u8>,
    },
    /// Keep `credit` while buffering these bytes; drop it after consuming or discarding them.
    DeferredStreamData {
        tab_id: TabId,
        channel: u32,
        bytes: Vec<u8>,
        credit: TabCredit,
    },
    StreamResize {
        tab_id: TabId,
        channel: u32,
        cols: u16,
        rows: u16,
    },
    StreamClose {
        tab_id: TabId,
        channel: u32,
        reason: String,
    },
}

#[derive(Clone, Debug, Deserialize)]
pub struct CatalogChange {
    pub seq: u64,
    pub catalog: Catalog,
}

pub struct CatalogSubscription {
    pub seq: u64,
    pub catalog: Catalog,
    pub reset_notice: Option<ResetNotice>,
    pub activities: Vec<TabActivity>,
    pub channel: Option<u32>,
    /// Full catalog snapshots. On lag, the next event is still a complete snapshot.
    pub events: broadcast::Receiver<CatalogChange>,
}

/// A connection-scoped plugin snapshot stream. Open a new subscription after
/// reconnect; neither snapshots nor revision ordering survive the old connection.
pub struct PluginSubscription {
    conn: Weak<ActiveConn>,
    channel: u32,
    updates: watch::Receiver<Option<Arc<PluginStreamEvent>>>,
    last_rev: u64,
}

impl PluginSubscription {
    pub fn channel(&self) -> u32 {
        self.channel
    }

    /// Latest complete snapshot, or `None` if the stream is no longer live.
    pub fn snapshot(&self) -> Option<Arc<PluginStreamEvent>> {
        let latest = self.updates.borrow().clone();
        self.updates.has_changed().ok()?;
        latest
    }

    /// Wait for a newer snapshot; intermediate revisions may coalesce.
    pub async fn recv(&mut self) -> Result<Arc<PluginStreamEvent>, StreamError> {
        loop {
            self.updates.changed().await.map_err(|_| StreamError::Disconnected)?;
            let snapshot = self.updates.borrow_and_update().clone();
            if self.updates.has_changed().is_err() {
                return Err(StreamError::Disconnected);
            }
            if let Some(snapshot) = snapshot {
                let PluginStreamEvent::Snapshot { plugins_rev, .. } = *snapshot;
                if plugins_rev > self.last_rev {
                    self.last_rev = plugins_rev;
                    return Ok(snapshot);
                }
            }
        }
    }
}

impl Drop for PluginSubscription {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.upgrade() {
            let mut channels = conn.channels.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(channels.get(&self.channel), Some(ChannelKind::Plugin(_))) {
                channels.remove(&self.channel);
                send_close(&conn.tx, self.channel);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct TabStreamHandle {
    pub tab_id: TabId,
    pub channel: u32,
    pub mode: ControlMode,
    pub control_epoch: u64,
    pub cols: u16,
    pub rows: u16,
    pub run_generation: u64,
}

enum ChannelKind {
    CatalogSub {
        line: Vec<u8>,
        events: broadcast::Sender<CatalogChange>,
    },
    TabStream {
        tab_id: TabId,
        credit: Option<TabCreditWindow>,
    },
    Ndjson(StreamIngress),
    Plugin(PluginIngress),
}

struct PluginIngress {
    latest_rev: u64,
    updates: watch::Sender<Option<Arc<PluginStreamEvent>>>,
}

impl Drop for PluginIngress {
    fn drop(&mut self) {
        self.updates.send_replace(None);
    }
}

struct TabCreditWindow {
    registration: Arc<()>,
    available: usize,
}

/// A DATA receipt bound to one connection and one tab registration. Clones share
/// the receipt; the last drop releases any bytes not explicitly granted.
#[derive(Clone, Debug)]
pub struct TabCredit(Arc<TabCreditReceipt>);

#[derive(Debug)]
struct TabCreditReceipt {
    conn: Weak<ActiveConn>,
    registration: Arc<()>,
    channel: u32,
    remaining: AtomicU32,
}

impl TabCreditReceipt {
    fn grant(&self, bytes: u32) -> bool {
        if bytes == 0 {
            return true;
        }
        let Some(conn) = self.conn.upgrade() else {
            return false;
        };
        let mut channels = conn.channels.lock().unwrap_or_else(|p| p.into_inner());
        let Some(ChannelKind::TabStream {
            credit: Some(window),
            ..
        }) = channels.get_mut(&self.channel)
        else {
            return false;
        };
        let remaining = self.remaining.load(Ordering::Relaxed);
        if !Arc::ptr_eq(&window.registration, &self.registration) || bytes > remaining {
            return false;
        }
        if !send_credit(&conn.tx, self.channel, bytes) {
            return false;
        }
        self.remaining.store(remaining - bytes, Ordering::Relaxed);
        window.available += bytes as usize;
        true
    }
}

impl Drop for TabCreditReceipt {
    fn drop(&mut self) {
        let bytes = *self.remaining.get_mut();
        self.grant(bytes);
    }
}

fn send_credit(tx: &mpsc::UnboundedSender<Vec<u8>>, channel: u32, bytes: u32) -> bool {
    encode_frame(channel, FrameKind::Credit, &bytes.to_le_bytes())
        .is_ok_and(|frame| tx.send(frame).is_ok())
}

enum PendingAttach {
    None,
    CatalogSub(broadcast::Sender<CatalogChange>, bool), // publish initial subscription event
    TabStream(TabId),
    Ndjson(StreamIngress),
    Plugin(watch::Sender<Option<Arc<PluginStreamEvent>>>),
}

type PendingCalls = Mutex<HashMap<u64, (oneshot::Sender<Response>, PendingAttach)>>;

struct PendingCallGuard {
    pending: Arc<PendingCalls>,
    id: u64,
}

impl Drop for PendingCallGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

struct ActiveConn {
    hello: HostHelloResult,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<PendingCalls>,
    channels: Arc<Mutex<HashMap<u32, ChannelKind>>>,
    next_id: AtomicU64,
    shutdown: Arc<Notify>,
}

impl ActiveConn {
    fn check_agent_profile(&self, requested: bool) -> Result<(), RpcError> {
        if requested && !self.supports_feature(AGENT_ACTIVITY_V1) {
            return Err(RpcError::with_code(
                ErrorKind::Unavailable,
                "host_update_required",
                "host does not support agent profiles; update the Host to the matching build",
                None,
            ));
        }
        Ok(())
    }

    fn supports_feature(&self, name: &str) -> bool {
        self.hello.features.iter().any(|feature| feature == name)
    }

    fn check_create_name(&self, name: Option<&str>) -> Result<(), RpcError> {
        if name.is_some() && !self.supports_feature(FEATURE_TAB_CREATE_NAME_V1) {
            return Err(RpcError::with_code(
                ErrorKind::Unavailable,
                "TAB_CREATE_NAME_UNSUPPORTED",
                "host does not support setting a tab name at creation",
                None,
            ));
        }
        Ok(())
    }
}

pub struct HostClient {
    profile: HostProfile,
    active: Mutex<Option<Arc<ActiveConn>>>,
    state: Mutex<ConnectionState>,
    closed: AtomicBool,
    closed_signal: Notify,
    deferred_tab_credit: bool,
    event_tx: mpsc::UnboundedSender<HostEvent>,
}

impl HostClient {
    /// Connects once without background reconnection (ideal for CLI tools & tests).
    pub async fn connect_once(
        profile: HostProfile,
        client_id: impl Into<String>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
        Self::connect_once_with_policy(profile, client_id, DialPolicy::Standard).await
    }

    /// Connects without automatic reconnection, with an explicit host identity policy.
    pub async fn connect_once_with_policy(
        profile: HostProfile,
        client_id: impl Into<String>,
        policy: DialPolicy,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
        Self::connect_once_inner(profile, client_id, policy, false, None).await
    }

    /// Connects once with tab DATA credit tied to the lifetime of each DATA receipt.
    pub async fn connect_once_with_deferred_tab_credit(
        profile: HostProfile,
        client_id: impl Into<String>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
        Self::connect_once_inner(profile, client_id, DialPolicy::Standard, true, None).await
    }

    pub async fn connect_mesh(
        profile: HostProfile,
        client_id: impl Into<String>,
        operator: &crate::mesh::OperatorDial,
        deferred_tab_credit: bool,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
        Self::connect_once_inner(profile, client_id, DialPolicy::RequirePinnedHostId, deferred_tab_credit, Some(operator)).await
    }

    async fn connect_once_inner(
        profile: HostProfile,
        client_id: impl Into<String>,
        policy: DialPolicy,
        deferred_tab_credit: bool,
        operator: Option<&crate::mesh::OperatorDial>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<HostEvent>), DialError> {
        let client_id = client_id.into();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let transport = crate::dial::dial_scoped(&profile, &client_id, policy, operator).await?;
        let client = Arc::new(Self {
            profile,
            active: Mutex::new(None),
            state: Mutex::new(ConnectionState::Connecting),
            closed: AtomicBool::new(false),
            closed_signal: Notify::new(),
            deferred_tab_credit,
            event_tx,
        });
        let done_rx = client.install_transport(transport);
        let c = client.clone();
        tokio::spawn(async move {
            let reason = done_rx.await.unwrap_or_else(|_| "connection closed".into());
            c.clear_active();
            c.set_state(ConnectionState::Disconnected(reason));
        });
        Ok((client, event_rx))
    }

    /// Starts a managed client that automatically reconnects with exponential
    /// backoff (250ms..30s) and halts immediately on `HostKeyMismatch`,
    /// `AuthRequired`, `HostIdMismatch`, or `HostNotInstalled`.
    pub fn start_managed(
        profile: HostProfile,
        client_id: impl Into<String>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<HostEvent>) {
        Self::start_managed_inner(profile, client_id, false, None)
    }

    /// Starts a managed client with tab DATA credit tied to each DATA receipt.
    pub fn start_managed_with_deferred_tab_credit(
        profile: HostProfile,
        client_id: impl Into<String>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<HostEvent>) {
        Self::start_managed_inner(profile, client_id, true, None)
    }

    pub fn start_managed_mesh(profile: HostProfile, operator: crate::mesh::OperatorDial) -> (Arc<Self>, mpsc::UnboundedReceiver<HostEvent>) {
        Self::start_managed_inner(profile, "ddg-native", true, Some(operator))
    }

    fn start_managed_inner(
        profile: HostProfile,
        client_id: impl Into<String>,
        deferred_tab_credit: bool,
        operator: Option<crate::mesh::OperatorDial>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<HostEvent>) {
        let client_id = client_id.into();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let client = Arc::new(Self {
            profile: profile.clone(),
            active: Mutex::new(None),
            state: Mutex::new(ConnectionState::Connecting),
            closed: AtomicBool::new(false),
            closed_signal: Notify::new(),
            deferred_tab_credit,
            event_tx,
        });
        let c = client.clone();
        tokio::spawn(async move {
            let mut attempt: u32 = 0;
            let mut backoff = Duration::from_millis(250);
            let mut pinned_profile = profile;

            while !c.closed.load(Ordering::Relaxed) {
                let result = tokio::select! {
                    biased;
                    _ = c.closed_signal.notified() => break,
                    result = crate::dial::dial_scoped(&pinned_profile, &client_id, DialPolicy::Standard, operator.as_ref()) => result,
                };
                match result {
                    Ok(transport) => {
                        if c.closed.load(Ordering::Relaxed) {
                            break;
                        }
                        // Pin host_id after first successful handshake so reconnects
                        // detect unexpected host swaps!
                        if pinned_profile.expected_host_id.is_none() {
                            pinned_profile.expected_host_id = Some(transport.hello.host_id.clone());
                        }
                        let mut done_rx = c.install_transport(transport);
                        let subscribe = async {
                            let mut delays = [250, 500].into_iter();
                            while !c.closed.load(Ordering::Relaxed) {
                                // The reader publishes the initial catalog in wire order.
                                match c.catalog_subscribe().await {
                                    Ok(_) => return Ok(()),
                                    Err(err) => match delays.next() {
                                        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                                        None => return Err(err),
                                    },
                                }
                            }
                            Ok(())
                        };
                        let reason = tokio::select! {
                            biased;
                            reason = &mut done_rx => reason.unwrap_or_else(|_| "disconnected".into()),
                            result = subscribe => {
                                match result {
                                    Ok(()) => {
                                        if c.closed.load(Ordering::Relaxed) {
                                            c.clear_active();
                                        }
                                        attempt = 0;
                                        backoff = Duration::from_millis(250);
                                        done_rx.await.unwrap_or_else(|_| "disconnected".into())
                                    }
                                    Err(err) => {
                                        c.clear_active();
                                        let _ = done_rx.await;
                                        format!("catalog subscribe failed: {}", sanitize_dial_error(&err.message))
                                    }
                                }
                            }
                        };
                        c.clear_active();
                        if c.closed.load(Ordering::Relaxed) {
                            c.set_state(ConnectionState::Disconnected("closed".into()));
                            break;
                        }
                        attempt += 1;
                        c.set_state(ConnectionState::Reconnecting { attempt, reason });
                    }
                    Err(err) => {
                        c.clear_active();
                        match err.kind {
                            DialErrorKind::HostKeyMismatch
                            | DialErrorKind::HostIdMismatch
                            | DialErrorKind::SecurityBlocked => {
                                c.set_state(ConnectionState::HostKeyMismatch(err.message));
                                break;
                            }
                            DialErrorKind::AuthRequired => {
                                c.set_state(ConnectionState::AuthRequired(err.message));
                                break;
                            }
                            DialErrorKind::HostNotInstalled => {
                                c.set_state(ConnectionState::HostNotInstalled(err.message));
                                break;
                            }
                            DialErrorKind::InvalidProfile => {
                                c.set_state(ConnectionState::Disconnected(err.message));
                                break;
                            }
                            DialErrorKind::ProtocolIncompatible => {
                                c.set_state(ConnectionState::ProtocolIncompatible {
                                    local_protocol: ddg_agents_proto::terminal::PROTOCOL_VERSION,
                                    remote_protocol: err.remote_protocol.unwrap_or(0),
                                    remote_version: err.remote_version,
                                    message: err.message,
                                });
                                break;
                            }
                            DialErrorKind::Unavailable => {
                                attempt += 1;
                                c.set_state(ConnectionState::Reconnecting {
                                    attempt,
                                    reason: err.message,
                                });
                            }
                        }
                    }
                }
                tokio::select! {
                    _ = c.closed_signal.notified() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        });
        (client, event_rx)
    }

    pub fn profile(&self) -> &HostProfile {
        &self.profile
    }

    pub fn state(&self) -> ConnectionState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn hello(&self) -> Option<HostHelloResult> {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|a| a.hello.clone())
    }

    pub fn supports_feature(&self, name: &str) -> bool {
        self.connection()
            .is_some_and(|conn| conn.supports_feature(name))
    }

    pub fn supports_agent_presets(&self) -> bool {
        self.supports_feature(FEATURE_AGENT_PRESETS_V1)
    }

    /// Probe the current host once; never retry on a replacement connection.
    pub async fn detect_agent_presets(&self) -> Result<PresetDetectOutcome, PresetDetectError> {
        let conn = self.require_connection().map_err(PresetDetectError::Rpc)?;
        if !conn.supports_feature(FEATURE_AGENT_PRESETS_V1) {
            return Ok(PresetDetectOutcome::Unsupported);
        }
        let (conn, value) = Self::call_on(
            conn,
            "host.agent_presets_detect",
            json!(HostAgentPresetsDetectParams {}),
            PendingAttach::None,
            PRESET_DETECT_TIMEOUT,
        )
        .await
        .map_err(PresetDetectError::Rpc)?;
        if !self
            .connection()
            .is_some_and(|active| Arc::ptr_eq(&active, &conn))
        {
            return Err(PresetDetectError::Rpc(RpcError::new(
                ErrorKind::Unavailable,
                "host connection changed during preset detection",
                None,
            )));
        }

        let response: HostAgentPresetsDetectResult = serde_json::from_value(value)
            .map_err(|error| PresetDetectError::Protocol(error.to_string()))?;
        if response.items.len() > MAX_PRESET_DETECTION_ITEMS {
            return Err(PresetDetectError::Protocol("too many items".into()));
        }
        let mut statuses = HashMap::with_capacity(response.items.len());
        for item in response.items {
            if statuses.insert(item.id, item.status).is_some() {
                return Err(PresetDetectError::Protocol("duplicate preset ID".into()));
            }
        }
        Ok(PresetDetectOutcome::Detected(
            BUILTIN_AGENT_PRESETS
                .iter()
                .map(|preset| AgentPresetDetection {
                    id: preset.id.into(),
                    status: statuses
                        .remove(preset.id)
                        .unwrap_or(PresetDetectStatus::Unknown),
                })
                .collect(),
        ))
    }

    fn connection(&self) -> Option<Arc<ActiveConn>> {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn require_connection(&self) -> Result<Arc<ActiveConn>, RpcError> {
        self.connection()
            .ok_or_else(|| RpcError::new(ErrorKind::Unavailable, "not connected to host", None))
    }

    /// Capture the connection before asking for approval. Never obtain a new
    /// stager for an already approved batch after a reconnect.
    pub fn attachment_stager(self: &Arc<Self>) -> Result<AttachmentStager, AttachmentStageError> {
        let conn = self.connection().ok_or(AttachmentStageError::NotPublished)?;
        if !conn.hello.supports_session_attachments() {
            return Err(AttachmentStageError::Unsupported);
        }
        Ok(AttachmentStager {
            client: Arc::clone(self),
            conn,
        })
    }

    pub fn is_connected(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.closed_signal.notify_one();
        self.clear_active();
        self.set_state(ConnectionState::Disconnected("closed by client".into()));
    }

    fn set_state(&self, new_state: ConnectionState) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = new_state.clone();
        let _ = self.event_tx.send(HostEvent::StateChanged(new_state));
    }

    fn clear_active(&self) {
        let prev = self.active.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(conn) = prev {
            conn.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            conn.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
            conn.shutdown.notify_one();
        }
    }

    fn install_transport(
        self: &Arc<Self>,
        transport: FramedTransport,
    ) -> oneshot::Receiver<String> {
        let FramedTransport {
            hello,
            mut reader,
            mut writer,
            guard,
        } = transport;
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending = Arc::new(PendingCalls::default());
        let channels: Arc<Mutex<HashMap<u32, ChannelKind>>> = Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(Notify::new());

        let active = Arc::new(ActiveConn {
            hello: hello.clone(),
            tx: tx.clone(),
            pending: pending.clone(),
            channels: channels.clone(),
            next_id: AtomicU64::new(2),
            shutdown: shutdown.clone(),
        });
        let conn = Arc::downgrade(&active);
        let deferred_tab_credit = self.deferred_tab_credit;
        *self.active.lock().unwrap_or_else(|p| p.into_inner()) = Some(active);
        self.set_state(ConnectionState::Connected {
            host_id: hello.host_id,
            conn_id: hello.conn_id,
            features: hello.features,
        });
        let _ = self.event_tx.send(HostEvent::VersionInfo {
            app_version: hello.app_version,
            platform: hello.platform,
            terminal_server_version: hello.terminal_server_version,
            holder_protocol_version: hello.holder_protocol_version,
            active_pty_count: hello.active_pty_count,
            rollback_version: hello.rollback_version,
        });

        let (done_tx, done_rx) = oneshot::channel();
        let event_tx = self.event_tx.clone();

        let mut writer_task = tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            let read_frames = async {
                let mut header = [0u8; HEADER_LEN];
                loop {
                    if let Err(e) = reader.read_exact(&mut header).await {
                        break format!("stream closed: {e}");
                    }
                    let (channel, kind, len) = match decode_header(&header) {
                        Ok(h) => h,
                        Err(e) => break format!("invalid frame header: {e}"),
                    };
                    let mut payload = vec![0u8; len];
                    if let Err(e) = reader.read_exact(&mut payload).await {
                        break format!("stream payload closed: {e}");
                    }

                    if channel == CONTROL_CHANNEL && kind == FrameKind::Data {
                        if let Ok(val) = serde_json::from_slice::<Value>(&payload) {
                            if let Some(id) = val.get("id").and_then(Value::as_u64) {
                                if let Ok(mut resp) = serde_json::from_value::<Response>(val)
                                    && let Some((waiter, attach)) = pending
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .remove(&id)
                                {
                                    let mut ch_map =
                                        channels.lock().unwrap_or_else(|p| p.into_inner());
                                    let attached = if resp.error.is_none() {
                                        match attach.register(
                                            resp.result.as_ref(),
                                            &mut ch_map,
                                            &event_tx,
                                            deferred_tab_credit,
                                        ) {
                                            Ok(ch) => ch,
                                            Err(err) => {
                                                resp.result = None;
                                                resp.error = Some(err);
                                                None
                                            }
                                        }
                                    } else {
                                        None
                                    };
                                    if waiter.send(resp).is_err()
                                        && let Some(ch) = attached
                                    {
                                        ch_map.remove(&ch);
                                        send_close(&tx, ch);
                                    }
                                }
                            } else if let Ok(note) = serde_json::from_value::<Notification>(val)
                                && let Some(event) = host_notification(note, false)
                            {
                                let _ = event_tx.send(event);
                            }
                        }
                        continue;
                    }

                    let mut ch_guard = channels.lock().unwrap_or_else(|p| p.into_inner());
                    match ch_guard.get_mut(&channel) {
                        Some(ChannelKind::Ndjson(stream)) => {
                            if !stream.on_frame(&tx, channel, kind, payload) {
                                ch_guard.remove(&channel);
                            }
                            continue;
                        }
                        Some(ChannelKind::TabStream {
                            tab_id,
                            credit: Some(window),
                        }) if kind == FrameKind::Data => {
                            let Some(available) = window.available.checked_sub(payload.len())
                            else {
                                break "tab DATA exceeded receive credit".into();
                            };
                            window.available = available;
                            let registration = window.registration.clone();
                            let tab_id = tab_id.clone();
                            // Failed sends drop receipts, which also lock the channel map.
                            drop(ch_guard);
                            let send = |bytes: Vec<u8>| {
                                let credit = TabCredit(Arc::new(TabCreditReceipt {
                                    conn: conn.clone(),
                                    channel,
                                    registration: registration.clone(),
                                    remaining: AtomicU32::new(bytes.len() as u32),
                                }));
                                event_tx
                                    .send(HostEvent::DeferredStreamData {
                                        tab_id: tab_id.clone(),
                                        channel,
                                        bytes,
                                        credit,
                                    })
                                    .is_ok()
                            };
                            let sent = if payload.len() <= DATA_CHUNK {
                                payload.is_empty() || send(payload)
                            } else {
                                payload.chunks(DATA_CHUNK).all(|bytes| send(bytes.to_vec()))
                            };
                            if !sent {
                                break "tab DATA consumer closed".into();
                            }
                            continue;
                        }
                        Some(_) if kind == FrameKind::Data && !payload.is_empty() => {
                            send_credit(&tx, channel, payload.len() as u32);
                        }
                        _ => {}
                    }
                    match ch_guard.get_mut(&channel) {
                        Some(ChannelKind::CatalogSub { line, events }) => match kind {
                            FrameKind::Close => {
                                ch_guard.remove(&channel);
                            }
                            FrameKind::Data => {
                                line.extend_from_slice(&payload);
                                let mut consumed = 0;
                                for record in line.split_inclusive(|&b| b == b'\n') {
                                    if record.last() != Some(&b'\n') {
                                        break;
                                    }
                                    consumed += record.len();
                                    if record.len() <= MAX_PENDING
                                        && let Ok(note) =
                                            serde_json::from_slice::<Notification>(record)
                                        && let Some(event) = host_notification(note, true)
                                    {
                                        if let HostEvent::CatalogChanged { seq, catalog } = &event
                                            && events.receiver_count() != 0
                                        {
                                            let _ = events.send(CatalogChange {
                                                seq: *seq,
                                                catalog: catalog.clone(),
                                            });
                                        }
                                        let _ = event_tx.send(event);
                                    }
                                }
                                line.drain(..consumed);
                                if line.len() > MAX_PENDING {
                                    ch_guard.remove(&channel);
                                    send_close(&tx, channel);
                                }
                            }
                            _ => {}
                        },
                        Some(ChannelKind::TabStream { tab_id, .. }) => {
                            let tab_id = tab_id.clone();
                            match kind {
                                FrameKind::Data => {
                                    let _ = event_tx.send(HostEvent::StreamData {
                                        tab_id,
                                        channel,
                                        bytes: payload,
                                    });
                                }
                                FrameKind::Resize => {
                                    if let Ok((cols, rows)) = decode_resize(&payload) {
                                        let _ = event_tx.send(HostEvent::StreamResize {
                                            tab_id,
                                            channel,
                                            cols,
                                            rows,
                                        });
                                    }
                                }
                                FrameKind::Close => {
                                    ch_guard.remove(&channel);
                                    let reason = String::from_utf8_lossy(&payload).into_owned();
                                    let _ = event_tx.send(HostEvent::StreamClose {
                                        tab_id,
                                        channel,
                                        reason,
                                    });
                                }
                                FrameKind::Credit => {}
                            }
                        }
                        Some(ChannelKind::Plugin(stream)) => match kind {
                            FrameKind::Data => {
                                match serde_json::from_slice::<PluginStreamEvent>(&payload) {
                                    Ok(snapshot) => {
                                        let PluginStreamEvent::Snapshot { plugins_rev, .. } = snapshot;
                                        if plugins_rev > stream.latest_rev {
                                            stream.latest_rev = plugins_rev;
                                            stream.updates.send_replace(Some(Arc::new(snapshot)));
                                        }
                                    }
                                    Err(_) => {
                                        ch_guard.remove(&channel);
                                        send_close(&tx, channel);
                                    }
                                }
                            }
                            FrameKind::Close => { ch_guard.remove(&channel); }
                            _ => {}
                        },
                        Some(ChannelKind::Ndjson(_)) | None => {}
                    }
                }
            };
            let reason = tokio::select! {
                reason = read_frames => Some(reason),
                _ = shutdown.notified() => Some("closed by client".into()),
                _ = &mut writer_task => None,
            };
            pending.lock().unwrap_or_else(|p| p.into_inner()).clear();
            channels.lock().unwrap_or_else(|p| p.into_inner()).clear();
            let reason = if let Some(reason) = reason {
                writer_task.abort();
                let _ = writer_task.await;
                reason
            } else {
                "stream writer closed".into()
            };
            drop(reader);
            drop(guard);
            let _ = done_tx.send(reason);
        });

        done_rx
    }

    /// Explicitly grants consumed or discarded bytes, up to the receipt's remaining bytes.
    /// A numeric channel alone cannot identify a stream across detach or reconnect.
    pub fn grant_tab_credit(channel: &TabCredit, bytes: u32) -> bool {
        channel.0.grant(bytes)
    }

    /// Sends raw terminal input bytes on an attached channel.
    /// Strictly drops input when disconnected (returns `false`) and NEVER queues.
    pub fn send_input(&self, channel: u32, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let conn = self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(conn) = conn else {
            return false;
        };
        let Ok(frame) = encode_frame(channel, FrameKind::Data, bytes) else {
            return false;
        };
        conn.tx.send(frame).is_ok()
    }

    /// Sends terminal resize on an attached channel. Dropped when disconnected.
    pub fn send_resize(&self, channel: u32, cols: u16, rows: u16) -> bool {
        let conn = self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some(conn) = conn else {
            return false;
        };
        let mut payload = [0u8; 4];
        payload[0..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..4].copy_from_slice(&rows.to_le_bytes());
        let Ok(frame) = encode_frame(channel, FrameKind::Resize, &payload) else {
            return false;
        };
        conn.tx.send(frame).is_ok()
    }

    /// Detaches an attached tab stream without killing the remote PTY.
    pub fn detach_channel(&self, channel: u32) {
        let conn = self
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(conn) = conn {
            conn.channels
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&channel);
            send_close(&conn.tx, channel);
        }
    }

    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_internal(method, params, PendingAttach::None, RPC_TIMEOUT)
            .await
            .map(|(_, value)| value)
    }

    async fn call_internal(
        &self,
        method: &str,
        params: Value,
        attach: PendingAttach,
        timeout: Duration,
    ) -> Result<(Arc<ActiveConn>, Value), RpcError> {
        Self::call_on(self.require_connection()?, method, params, attach, timeout).await
    }

    async fn call_on(
        conn: Arc<ActiveConn>,
        method: &str,
        params: Value,
        attach: PendingAttach,
        timeout: Duration,
    ) -> Result<(Arc<ActiveConn>, Value), RpcError> {
        Self::call_on_tracked(conn, method, params, attach, timeout, || {}).await
    }

    async fn call_on_tracked(
        conn: Arc<ActiveConn>,
        method: &str,
        params: Value,
        attach: PendingAttach,
        timeout: Duration,
        on_enqueued: impl FnOnce(),
    ) -> Result<(Arc<ActiveConn>, Value), RpcError> {
        let resp =
            Self::call_response_on_tracked(&conn, method, params, attach, timeout, on_enqueued)
                .await?;
        match resp.error {
            Some(err) => Err(err),
            None => Ok((conn, resp.result.unwrap_or(Value::Null))),
        }
    }

    async fn call_response_on(
        conn: &ActiveConn,
        method: &str,
        params: Value,
        attach: PendingAttach,
        timeout: Duration,
    ) -> Result<Response, RpcError> {
        Self::call_response_on_tracked(conn, method, params, attach, timeout, || {}).await
    }

    async fn call_response_on_tracked(
        conn: &ActiveConn,
        method: &str,
        params: Value,
        attach: PendingAttach,
        timeout: Duration,
        on_enqueued: impl FnOnce(),
    ) -> Result<Response, RpcError> {
        let id = conn.next_id.fetch_add(1, Ordering::Relaxed);
        let req = Request::new(id, method, params);
        let bytes = serde_json::to_vec(&req)
            .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string(), None))?;
        let frame = encode_frame(CONTROL_CHANNEL, FrameKind::Data, &bytes)
            .map_err(|e| RpcError::new(ErrorKind::Internal, e, None))?;
        let (tx, rx) = oneshot::channel();
        // Stream replies need their attachment long enough to close canceled channels.
        let _guard = matches!(attach, PendingAttach::None).then(|| PendingCallGuard {
            pending: conn.pending.clone(),
            id,
        });
        conn.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, (tx, attach));
        if conn.tx.send(frame).is_err() {
            conn.pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "host connection closed",
                None,
            ));
        }
        on_enqueued();
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| {
                conn.pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id);
                RpcError::new(
                    ErrorKind::Unavailable,
                    format!("RPC {method} timed out"),
                    None,
                )
            })?
            .map_err(|_| {
                RpcError::new(
                    ErrorKind::Unavailable,
                    "host connection closed before reply",
                    None,
                )
            })
    }

    async fn worktree_call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        self.worktree_call_on(
            self.require_connection()?,
            method,
            params,
            WORKTREE_RPC_TIMEOUT,
        )
        .await
    }

    async fn worktree_call_on<T: DeserializeOwned>(
        &self,
        conn: Arc<ActiveConn>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, RpcError> {
        let reply = Self::call_on(conn.clone(), method, params, PendingAttach::None, timeout).await;
        if !self
            .connection()
            .is_some_and(|active| Arc::ptr_eq(&active, &conn))
        {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "host connection changed during worktree request",
                None,
            ));
        }
        decode_result(reply?.1)
    }

    async fn resume_call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        let conn = self.require_connection()?;
        if !conn.supports_feature(FEATURE_AGENT_RESUME_V1) {
            return Err(RpcError::with_code(
                ErrorKind::Unavailable,
                "host_update_required",
                "host does not advertise agent_resume_v1",
                None,
            ));
        }
        Self::call_typed_on(conn, method, params).await
    }

    async fn call_typed_on<T: DeserializeOwned>(
        conn: Arc<ActiveConn>,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        let (_, value) =
            Self::call_on(conn, method, params, PendingAttach::None, RPC_TIMEOUT).await?;
        decode_result(value)
    }

    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, RpcError> {
        let val = self.call_raw(method, params).await?;
        decode_result(val)
    }

    pub async fn ping(&self) -> Result<PingResult, RpcError> {
        self.call("ping", json!({})).await
    }

    pub async fn discover(&self) -> Result<Value, RpcError> {
        self.call_raw("rpc.discover", json!({})).await
    }

    pub async fn catalog_subscribe(&self) -> Result<CatalogSubscription, RpcError> {
        Self::catalog_subscribe_on(self.require_connection()?, true).await
    }

    /// Read a fresh snapshot without leaving a second catalog stream attached.
    pub async fn close_reconciliation_catalog(
        &self,
        host_id: &str,
        conn_id: u64,
    ) -> Result<CatalogSubscription, RpcError> {
        let conn = self.close_connection(host_id, conn_id)?;
        let snapshot = Self::catalog_subscribe_on(conn.clone(), false).await?;
        if let Some(channel) = snapshot.channel {
            conn.channels.lock().unwrap_or_else(|p| p.into_inner()).remove(&channel);
            send_close(&conn.tx, channel);
        }
        if !self.connection().is_some_and(|active| Arc::ptr_eq(&active, &conn)) {
            return Err(RpcError::new(ErrorKind::Unavailable, "host connection changed during catalog refresh", None));
        }
        Ok(snapshot)
    }

    async fn catalog_subscribe_on(conn: Arc<ActiveConn>, publish: bool) -> Result<CatalogSubscription, RpcError> {
        let (events, updates) = broadcast::channel(16);
        let (_, value) = Self::call_on(
            conn, "host.catalog_subscribe", json!({}), PendingAttach::CatalogSub(events, publish), RPC_TIMEOUT,
        ).await?;
        let CatalogSubscribeResult {
            seq,
            catalog,
            reset_notice,
            activities,
            channel,
        } = decode_result(value)?;
        Ok(CatalogSubscription {
            seq,
            catalog,
            reset_notice,
            activities,
            channel,
            events: updates,
        })
    }

    pub async fn plugin_subscribe(&self) -> Result<PluginSubscription, RpcError> {
        let conn = self.require_connection()?;
        if !conn.supports_feature(FEATURE_PLUGINS_V1) {
            return Err(RpcError::new(ErrorKind::Unavailable, "host does not support plugins_v1", None));
        }
        let (tx, updates) = watch::channel(None);
        let (conn, value) = Self::call_on(
            conn, "host.plugin_subscribe", json!({}), PendingAttach::Plugin(tx), RPC_TIMEOUT,
        ).await?;
        let result: PluginSubscribeResult = decode_result(value)?;
        let sub = PluginSubscription {
            conn: Arc::downgrade(&conn),
            channel: result.channel,
            updates,
            last_rev: result.plugins_rev,
        };
        if sub.snapshot().is_none() {
            return Err(RpcError::new(ErrorKind::Unavailable, "plugin stream disconnected", None));
        }
        Ok(sub)
    }

    pub async fn relay_attach(&self) -> Result<RelayStreamHandle, RpcError> {
        self.open_ndjson("host.relay_attach", json!({}), |value| {
            decode_result::<RelayAttachResult>(value).map(|result| result.channel)
        })
        .await
    }

    pub async fn msg_subscribe(
        &self,
        params: MsgSubscribeParams,
    ) -> Result<MessageStreamHandle, RpcError> {
        self.open_ndjson("host.msg_subscribe", json!(params), |value| {
            decode_result::<MsgSubscribeResult>(value).map(|result| result.channel)
        })
        .await
    }

    async fn open_ndjson<T>(
        &self,
        method: &str,
        params: Value,
        channel: impl FnOnce(Value) -> Result<u32, RpcError>,
    ) -> Result<NdjsonStream<T>, RpcError> {
        let (ingress, rx) = StreamIngress::new();
        let (connection, value) = self
            .call_internal(method, params, PendingAttach::Ndjson(ingress), RPC_TIMEOUT)
            .await?;
        Ok(NdjsonStream::new(connection, channel(value)?, rx))
    }

    pub async fn msg_recv(&self, params: MsgRecvParams) -> Result<MsgRecvResult, RpcError> {
        let timeout = RPC_TIMEOUT + Duration::from_millis(params.wait_ms);
        let (_, value) = self
            .call_internal("host.msg_recv", json!(params), PendingAttach::None, timeout)
            .await?;
        decode_result(value)
    }

    pub async fn room_create(
        &self,
        name: Option<String>,
        space_cwd: Option<String>,
        executor: ExecutorSpec,
        cols: u16,
        rows: u16,
        request_id: Option<String>,
    ) -> Result<RoomCreateResult, RpcError> {
        self.room_create_with_agent(RoomCreateParams {
            default_home_cwd: false,
            default_size: false,
            agent_profile: None,
            request_id,
            name,
            space_cwd,
            executor,
            cols,
            rows,
        })
        .await
    }

    pub async fn room_create_with_agent(
        &self,
        mut params: RoomCreateParams,
    ) -> Result<RoomCreateResult, RpcError> {
        let conn = self.require_connection()?;
        conn.check_agent_profile(params.agent_profile.is_some())?;
        params.default_size &= conn.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1);
        Self::call_typed_on(conn, "host.room_create", json!(params)).await
    }

    pub async fn room_rename(
        &self,
        room_id: RoomId,
        name: Option<String>,
    ) -> Result<RoomRenameResult, RpcError> {
        self.call(
            "host.room_rename",
            json!(RoomRenameParams { room_id, name }),
        )
        .await
    }

    /// Whether the current connection negotiated room icon support.
    pub fn supports_room_icons(&self) -> bool {
        self.supports_feature(FEATURE_ROOM_ICONS_V1)
    }

    pub async fn room_update(&self, params: RoomUpdateParams) -> Result<RoomUpdateResult, RpcError> {
        self.call_room_icons("host.room_update", json!(params), RPC_TIMEOUT)
            .await
    }

    pub async fn room_icon_get(
        &self,
        params: RoomIconGetParams,
    ) -> Result<RoomIconGetResult, RpcError> {
        self.call_room_icons(
            "host.room_icon_get",
            json!(params),
            Duration::from_secs(10),
        )
        .await
    }

    // Negotiate and send on one connection, without retrying across reconnects.
    async fn call_room_icons<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, RpcError> {
        let conn = self.require_connection()?;
        if !conn.supports_feature(FEATURE_ROOM_ICONS_V1) {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "host does not support room icons",
                None,
            ));
        }
        let result = Self::call_on(conn.clone(), method, params, PendingAttach::None, timeout)
            .await
            .and_then(|(_, value)| {
                serde_json::from_value(value).map_err(|_| {
                    RpcError::new(ErrorKind::Internal, "invalid room icon RPC reply", None)
                })
            });
        if !self
            .connection()
            .is_some_and(|active| Arc::ptr_eq(&active, &conn))
        {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "host connection changed during room icon RPC",
                None,
            ));
        }
        result
    }

    pub async fn tab_rename(
        &self,
        tab_id: TabId,
        name: Option<String>,
    ) -> Result<TabRenameResult, RpcError> {
        self.call("host.tab_rename", json!(TabRenameParams { tab_id, name }))
            .await
    }

    pub async fn room_set_layout(
        &self,
        room_id: RoomId,
        layout: Option<RoomLayout>,
    ) -> Result<RoomSetLayoutResult, RpcError> {
        self.call(
            "host.room_set_layout",
            json!(RoomSetLayoutParams { room_id, layout }),
        )
        .await
    }

    pub async fn tab_split(&self, params: TabSplitParams) -> Result<TabSplitResult, RpcError> {
        self.tab_split_with_agent(params).await
    }

    pub async fn tab_split_with_agent(
        &self,
        mut params: TabSplitParams,
    ) -> Result<TabSplitResult, RpcError> {
        let conn = self.require_connection()?;
        conn.check_agent_profile(params.agent_profile.is_some())?;
        params.default_size &= conn.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1);
        Self::call_typed_on(conn, "host.tab_split", json!(params)).await
    }

    pub async fn tab_create(
        &self,
        room_id: RoomId,
        space_cwd: Option<String>,
        executor: ExecutorSpec,
        cols: u16,
        rows: u16,
        request_id: Option<String>,
    ) -> Result<TabCreateResult, RpcError> {
        self.tab_create_ext(
            Some(room_id),
            space_cwd,
            None,
            executor,
            cols,
            rows,
            request_id,
        )
        .await
    }

    /// Omit `room_id` to create a tab in the host's hidden background room.
    #[allow(clippy::too_many_arguments)]
    pub async fn tab_create_ext(
        &self,
        room_id: Option<RoomId>,
        space_cwd: Option<String>,
        title: Option<String>,
        executor: ExecutorSpec,
        cols: u16,
        rows: u16,
        request_id: Option<String>,
    ) -> Result<TabCreateResult, RpcError> {
        self.tab_create_with_agent(TabCreateParams {
            worktree_scope: None,
            source_tab_id: None,
            default_home_cwd: false,
            name: None,
            default_size: false,
            agent_profile: None,
            request_id,
            room_id,
            background: false,
            space_cwd,
            title,
            executor,
            cols,
            rows,
        })
        .await
    }

    pub async fn tab_create_with_agent(
        &self,
        mut params: TabCreateParams,
    ) -> Result<TabCreateResult, RpcError> {
        let conn = self.require_connection()?;
        conn.check_create_name(params.name.as_deref())?;
        conn.check_agent_profile(params.agent_profile.is_some())?;
        params.default_size &= conn.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1);
        if params.worktree_scope.is_some() {
            return self
                .worktree_call_on(conn, "host.tab_create", json!(params), RPC_TIMEOUT)
                .await;
        }
        Self::call_typed_on(conn, "host.tab_create", json!(params)).await
    }

    pub async fn session_create(
        &self,
        params: SessionCreateParams,
    ) -> Result<SessionCreateResult, RpcError> {
        let conn = self.require_connection()?;
        conn.check_create_name(params.name.as_deref())?;
        if params.worktree_scope.is_some() {
            if params
                .host_id
                .as_ref()
                .is_some_and(|host_id| host_id != "local" && *host_id != conn.hello.host_id)
            {
                return Err(RpcError::invalid_params(
                    "scoped session creation is same-host only",
                ));
            }
            return self
                .worktree_call_on(conn, "host.session_create", json!(params), RPC_TIMEOUT)
                .await;
        }
        Self::call_typed_on(conn, "host.session_create", json!(params)).await
    }

    /// Returns `None` without an RPC when activity was not negotiated.
    pub async fn tab_mark_seen(
        &self,
        tab_id: TabId,
        run_generation: u64,
        seen_seq: u64,
    ) -> Result<Option<TabMarkSeenResult>, RpcError> {
        let Some(conn) = self
            .connection()
            .filter(|conn| conn.supports_feature(AGENT_ACTIVITY_V1))
        else {
            return Ok(None);
        };
        Self::call_typed_on(
            conn,
            "host.tab_mark_seen",
            json!(TabMarkSeenParams {
                tab_id,
                run_generation,
                seen_seq
            }),
        )
        .await
        .map(Some)
    }

    pub async fn tab_screen(
        &self,
        tab_id: TabId,
        lines: u32,
        max_bytes: u32,
    ) -> Result<SessionScreenResult, RpcError> {
        self.call(
            "host.tab_screen",
            json!(TabScreenParams {
                tab_id,
                lines,
                max_bytes,
            }),
        )
        .await
    }

    pub async fn tab_write(
        &self,
        tab_id: TabId,
        data_b64: String,
        expect_run_generation: Option<u64>,
    ) -> Result<SessionWriteResult, RpcError> {
        self.call(
            "host.tab_write",
            json!(TabWriteParams {
                tab_id,
                data_b64,
                expect_run_generation,
            }),
        )
        .await
    }

    pub async fn tab_msg_send(
        &self,
        to_session_id: TabId,
        data_b64: String,
    ) -> Result<MsgSendResult, RpcError> {
        self.call(
            "host.tab_msg_send",
            json!(TabMsgSendParams {
                to_session_id,
                data_b64,
            }),
        )
        .await
    }

    pub async fn tab_move(
        &self,
        tab_id: TabId,
        target: SessionMoveTarget,
    ) -> Result<SessionMoveResult, RpcError> {
        self.call("host.tab_move", json!(TabMoveParams { tab_id, target }))
            .await
    }

    pub async fn tab_attach(
        &self,
        tab_id: TabId,
        want_control: bool,
        cols: u16,
        rows: u16,
        history_lines: u32,
    ) -> Result<TabStreamHandle, RpcError> {
        self.tab_attach_with_fit(tab_id, want_control, cols, rows, history_lines, false)
            .await
    }

    pub async fn tab_attach_with_fit(
        &self,
        tab_id: TabId,
        want_control: bool,
        cols: u16,
        rows: u16,
        history_lines: u32,
        fit_initial_readonly: bool,
    ) -> Result<TabStreamHandle, RpcError> {
        let conn = self.require_connection()?;
        let fit_initial_readonly =
            fit_initial_readonly && conn.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1);
        let (_, val) = Self::call_on(
            conn,
            "host.tab_attach",
            json!(TabAttachParams {
                tab_id: tab_id.clone(),
                want_control,
                cols,
                rows,
                history_lines,
                fit_initial_readonly,
            }),
            PendingAttach::TabStream(tab_id.clone()),
            RPC_TIMEOUT,
        )
        .await?;
        let res: TabAttachResult = decode_result(val)?;
        Ok(TabStreamHandle {
            tab_id,
            channel: res.channel,
            mode: res.mode,
            control_epoch: res.control_epoch,
            cols: res.cols,
            rows: res.rows,
            run_generation: res.run_generation,
        })
    }

    pub async fn tab_claim_control(
        &self,
        tab_id: TabId,
        force: bool,
    ) -> Result<PtyClaimControlResult, RpcError> {
        self.call(
            "host.tab_claim_control",
            json!({ "tab_id": tab_id, "force": force }),
        )
        .await
    }

    pub async fn tab_release_control(
        &self,
        tab_id: TabId,
    ) -> Result<PtyReleaseControlResult, RpcError> {
        self.call("host.tab_release_control", json!({ "tab_id": tab_id }))
            .await
    }

    pub async fn tab_close(
        &self,
        tab_id: TabId,
        request_id: Option<String>,
    ) -> Result<TabCloseResult, RpcError> {
        self.call(
            "host.tab_close",
            json!(TabCloseParams { tab_id, request_id }),
        )
        .await
    }

    pub fn supports_room_delete(&self) -> bool {
        self.connection().is_some_and(|conn| conn.supports_feature(FEATURE_ROOM_DELETE_V1))
    }

    pub async fn room_delete_on_conn(
        &self,
        expected_conn_id: u64,
        params: RoomDeleteParams,
    ) -> Result<RoomDeleteResult, RpcError> {
        self.room_delete_on_conn_with_timeout(expected_conn_id, params, CASCADE_CLOSE_RPC_TIMEOUT).await
    }

    async fn room_delete_on_conn_with_timeout(
        &self,
        expected_conn_id: u64,
        params: RoomDeleteParams,
        timeout: Duration,
    ) -> Result<RoomDeleteResult, RpcError> {
        let conn = self.close_connection(&params.host_id, expected_conn_id)?;
        if !conn.supports_feature(FEATURE_ROOM_DELETE_V1) {
            return Err(RpcError::with_code(
                ErrorKind::Unavailable, "host_update_required",
                "host does not advertise room_delete_v1", None,
            ));
        }
        self.close_call_on(conn, "host.room_delete", json!(params), timeout).await
    }

    pub async fn tab_close_cascade_on_conn(
        &self,
        expected_conn_id: u64,
        params: TabCloseCascadeParams,
    ) -> Result<TabCloseCascadeResult, RpcError> {
        self.tab_close_cascade_on_conn_with_timeout(expected_conn_id, params, CASCADE_CLOSE_RPC_TIMEOUT).await
    }

    async fn tab_close_cascade_on_conn_with_timeout(
        &self,
        expected_conn_id: u64,
        params: TabCloseCascadeParams,
        timeout: Duration,
    ) -> Result<TabCloseCascadeResult, RpcError> {
        let conn = self.close_connection(&params.host_id, expected_conn_id)?;
        self.close_call_on(conn, "host.tab_close_cascade", json!(params), timeout).await
    }

    /// The legacy wire request is unchanged, but Native must not send its
    /// catalog-based fallback on a replacement connection.
    pub async fn tab_close_on_conn(
        &self,
        host_id: &str,
        conn_id: u64,
        tab_id: TabId,
        request_id: String,
    ) -> Result<TabCloseResult, RpcError> {
        let conn = self.close_connection(host_id, conn_id)?;
        let params = TabCloseParams { tab_id, request_id: Some(request_id) };
        self.close_call_on(conn, "host.tab_close", json!(params), RPC_TIMEOUT).await
    }

    fn close_connection(&self, host_id: &str, conn_id: u64) -> Result<Arc<ActiveConn>, RpcError> {
        self.connection()
            .filter(|conn| conn.hello.host_id == host_id && conn.hello.conn_id == conn_id)
            .ok_or_else(|| RpcError::with_code(
                ErrorKind::Unavailable, CLOSE_REQUEST_NOT_SENT,
                "Connection changed before the session could be ended.", None,
            ))
    }

    async fn close_call_on<T: DeserializeOwned>(
        &self,
        conn: Arc<ActiveConn>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, RpcError> {
        let mut enqueued = false;
        let reply = Self::call_on_tracked(
            conn.clone(), method, params, PendingAttach::None, timeout, || enqueued = true,
        ).await;
        let reply = reply.map_err(|mut error| {
            if !enqueued {
                error.data.code = Some(CLOSE_REQUEST_NOT_SENT.into());
            } else if matches!(error.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT | "host_update_required")) {
                // A remote code is not evidence that the writer never queued the request.
                error.data.code = None;
                // Stripping a reserved code must not make an ambiguous reply eligible for fallback.
                if method == "host.tab_close_cascade" && is_unsupported_tab_close_cascade(&error) {
                    return RpcError::new(ErrorKind::Unavailable, error.message, error.data.hint);
                }
            }
            error
        });
        if enqueued && !self.connection().is_some_and(|active| Arc::ptr_eq(&active, &conn)) {
            return Err(RpcError::new(ErrorKind::Unavailable, "host connection changed during close request", None));
        }
        decode_result(reply?.1)
    }

    pub async fn tab_restart(
        &self,
        tab_id: TabId,
        cols: u16,
        rows: u16,
    ) -> Result<TabRestartResult, RpcError> {
        self.tab_restart_with_default_size(tab_id, cols, rows, false)
            .await
    }

    pub async fn tab_restart_with_default_size(
        &self,
        tab_id: TabId,
        cols: u16,
        rows: u16,
        default_size: bool,
    ) -> Result<TabRestartResult, RpcError> {
        let conn = self.require_connection()?;
        let default_size = default_size && conn.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1);
        Self::call_typed_on(
            conn,
            "host.tab_restart",
            json!(TabRestartParams {
                tab_id,
                cols,
                rows,
                default_size
            }),
        )
        .await
    }
}

macro_rules! host_rpc_methods {
    ($call:ident; $($name:ident: $params:ty => $result:ty,)*) => {
        impl HostClient {
            $(
                pub async fn $name(&self, params: $params) -> Result<$result, RpcError> {
                    self.$call(concat!("host.", stringify!($name)), json!(params)).await
                }
            )*
        }
    };
}

host_rpc_methods! { call;
    list_hosts: ListHostsParams => ListHostsResult,
    session_list: SessionListParams => SessionListResult,
    session_move: SessionMoveParams => SessionMoveResult,
    session_close: SessionCloseParams => SessionCloseResult,
    session_restart: SessionRestartParams => SessionRestartResult,
    session_screen: SessionScreenParams => SessionScreenResult,
    session_write: SessionWriteParams => SessionWriteResult,
    msg_send: MsgSendParams => MsgSendResult,
    plugin_badges_get: PluginBadgesGetParams => PluginBadgesGetResult,
    plugin_action_run: PluginActionRunParams => PluginActionRunResult,
    plugin_overlay_close: PluginOverlayCloseParams => PluginOverlayCloseResult,
    plugin_overlay_promote: PluginOverlayPromoteParams => PluginOverlayPromoteResult,
}

host_rpc_methods! { resume_call;
    tab_resume: TabResumeParams => TabResumeResult,
    recovery_snapshot: RecoverySnapshotParams => RecoverySnapshotResult,
    recovery_start: RecoveryStartParams => RecoveryStartResult,
    recovery_cancel: RecoveryCancelParams => RecoveryCancelResult,
    tab_set_resume_excluded: TabSetResumeExcludedParams => TabSetResumeExcludedResult,
    resume_policy_get: ResumePolicyGetParams => ResumePolicyGetResult,
    resume_policy_set: ResumePolicySetParams => ResumePolicySetResult,
    resume_hooks_status: ResumeHooksStatusParams => ResumeHooksStatusResult,
    resume_hooks_install: ResumeHooksInstallParams => ResumeHooksInstallResult,
    resume_hooks_uninstall: ResumeHooksUninstallParams => ResumeHooksUninstallResult,
}

host_rpc_methods! { worktree_call;
    worktree_list: WorktreeListParams => WorktreeListResult,
    worktree_create: WorktreeCreateParams => WorktreeCreateResult,
    worktree_remove: WorktreeRemoveParams => WorktreeRemoveResult,
    session_worktree_list: SessionWorktreeListParams => WorktreeListResult,
    session_worktree_create: SessionWorktreeCreateParams => WorktreeCreateResult,
    session_worktree_remove: SessionWorktreeRemoveParams => WorktreeRemoveResult,
}

/// Result of staging only; no variant implies a change to a runner's draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentStageError {
    Unsupported,
    InvalidBatch,
    Cancelled,
    Refused(ErrorKind),
    /// No commit was sent. Private staging may still be awaiting host cleanup.
    NotPublished,
    /// Commit may have published, but no usable acknowledgement was received.
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StagedAttachmentBatch {
    pub begin: AttachmentStageBeginResult,
    pub commit: AttachmentStageCommitResult,
}

pub struct AttachmentStager {
    client: Arc<HostClient>,
    conn: Arc<ActiveConn>,
}

impl AttachmentStager {
    pub fn hello(&self) -> &HostHelloResult {
        &self.conn.hello
    }

    /// Recheck this as well as the active runner context before any delivery.
    pub fn is_current(&self) -> bool {
        self.client
            .connection()
            .is_some_and(|active| Arc::ptr_eq(&active, &self.conn))
    }

    /// Enqueue only on the captured connection and its registered tab stream.
    /// This is not an acknowledgement or an authority-side expected-epoch write.
    pub fn enqueue_input(&self, tab_id: &str, channel: u32, bytes: &[u8]) -> bool {
        let Ok(frame) = encode_frame(channel, FrameKind::Data, bytes) else {
            return false;
        };
        let active = self.client.active.lock().unwrap_or_else(|p| p.into_inner());
        if !active.as_ref().is_some_and(|conn| Arc::ptr_eq(conn, &self.conn)) {
            return false;
        }
        let channels = self.conn.channels.lock().unwrap_or_else(|p| p.into_inner());
        matches!(channels.get(&channel), Some(ChannelKind::TabStream { tab_id: registered, .. }) if registered == tab_id)
            && self.conn.tx.send(frame).is_ok()
    }

    /// Stage the already format-validated, approved snapshot. Resolve `cancel`
    /// to cancel (do not drop the staging future if a result is needed).
    pub async fn stage(
        &self,
        approved: &AttachmentStageBeginParams,
        bytes: &[&[u8]],
        cancel: impl Future<Output = ()>,
    ) -> Result<StagedAttachmentBatch, AttachmentStageError> {
        use AttachmentStageError as Stage;

        if !self.is_current() {
            return Err(Stage::NotPublished);
        }
        if approved.validate().is_err()
            || approved.items.len() != bytes.len()
            || approved.items.iter().zip(bytes).any(|(item, bytes)| {
                item.byte_len != bytes.len() as u64
                    || item.sha256 != crate::install::sha256_hex(bytes)
            })
        {
            return Err(Stage::InvalidBatch);
        }
        let mut cancel = std::pin::pin!(cancel);
        tokio::select! {
            biased;
            _ = &mut cancel => return Err(Stage::Cancelled),
            () = std::future::ready(()) => {}
        }

        // If cancelled during begin, wait for its ID (or timeout) so we can
        // abort the private upload on its owner rather than guess an ID.
        let begin: AttachmentStageBeginResult = self
            .rpc("host.attachment_stage_begin", json!(approved), false)
            .await?;
        if validate_attachment_upload_id(&begin.upload_id).is_err()
            || begin.chunk_max_bytes != ATTACHMENT_CHUNK_MAX_BYTES
            || self.hello().platform.as_deref().is_some_and(|platform| {
                platform.starts_with("windows-")
                    != (begin.managed_root_os == ManagedRootOs::Windows)
            })
            || !valid_attachment_prefix(&begin, approved)
        {
            return Err(Stage::NotPublished);
        }

        let chunks = async {
            for (item_index, bytes) in bytes.iter().enumerate() {
                let mut offset = 0;
                for part in bytes.chunks(begin.chunk_max_bytes) {
                    let params = AttachmentStageChunkParams {
                        upload_id: begin.upload_id.clone(),
                        item_index,
                        offset,
                        data_b64: encode_base64(part),
                    };
                    let reply: AttachmentStageChunkResult = self
                        .rpc("host.attachment_stage_chunk", json!(params), false)
                        .await?;
                    offset += part.len() as u64;
                    if reply.next_offset != offset {
                        return Err(Stage::NotPublished);
                    }
                }
            }
            Ok(())
        };
        let transfer = tokio::select! {
            biased;
            _ = &mut cancel => Err(Stage::Cancelled),
            result = chunks => result,
        };
        if let Err(error) = transfer {
            self.abort(begin.upload_id).await;
            return Err(error);
        }

        let params = AttachmentStageCommitParams {
            upload_id: begin.upload_id.clone(),
            session_id: approved.session_id.clone(),
            run_generation: approved.run_generation,
            pty_id: approved.pty_id,
            control_epoch: approved.control_epoch,
        };
        let mut commit_started = false;
        let result = tokio::select! {
            biased;
            _ = &mut cancel => {
                if commit_started {
                    return Err(Stage::Unknown);
                }
                self.abort(begin.upload_id).await;
                return Err(Stage::Cancelled);
            }
            result = async {
                commit_started = true;
                self.rpc("host.attachment_stage_commit", json!(params), true).await
            } => result?,
        };
        if !valid_attachment_commit(&result, &begin, approved) || !self.is_current() {
            return Err(Stage::Unknown);
        }
        Ok(StagedAttachmentBatch { begin, commit: result })
    }

    async fn abort(&self, upload_id: String) {
        // Best effort. If the owner is gone the host reclaims private staging.
        let _ = self
            .rpc::<AttachmentStageAbortResult>(
                "host.attachment_stage_abort",
                json!(AttachmentStageAbortParams { upload_id }),
                false,
            )
            .await;
    }

    async fn rpc<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        commit: bool,
    ) -> Result<T, AttachmentStageError> {
        use AttachmentStageError as Stage;
        if !self.is_current() {
            return Err(Stage::NotPublished);
        }
        let uncertain = if commit {
            Stage::Unknown
        } else {
            Stage::NotPublished
        };
        let response = HostClient::call_response_on(
            &self.conn,
            method,
            params,
            PendingAttach::None,
            RPC_TIMEOUT,
        )
        .await
        .map_err(|_| uncertain.clone())?;
        if !self.is_current() || response.jsonrpc != JSONRPC_VERSION {
            return Err(uncertain);
        }
        match (response.result, response.error) {
            (Some(value), None) => serde_json::from_value(value).map_err(|_| uncertain),
            (None, Some(error))
                if error.code == RpcError::new(error.data.kind.clone(), "", None).code =>
            {
                // Generic service failures do not establish that commit did not publish.
                match error.data.kind {
                    ErrorKind::Internal | ErrorKind::Unavailable if commit => Err(Stage::Unknown),
                    kind => Err(Stage::Refused(kind)),
                }
            }
            _ => Err(uncertain),
        }
    }
}

fn attachment_separator(os: ManagedRootOs) -> char {
    match os {
        ManagedRootOs::Unix => '/',
        ManagedRootOs::Windows => '\\',
    }
}

fn valid_attachment_prefix(
    begin: &AttachmentStageBeginResult,
    approved: &AttachmentStageBeginParams,
) -> bool {
    let prefix = &begin.managed_live_prefix;
    let windows = begin.managed_root_os == ManagedRootOs::Windows;
    let sep = attachment_separator(begin.managed_root_os);
    let absolute_dir = match (begin.managed_root_os, prefix.as_bytes()) {
        (ManagedRootOs::Windows, [drive, b':', b'\\', ..]) if drive.is_ascii_alphabetic() => {
            &prefix[3..]
        }
        (ManagedRootOs::Unix, [b'/', ..]) => &prefix[1..],
        _ => return false,
    };
    let suffix = format!(
        "{sep}live{sep}{}{sep}g{}{sep}",
        approved.session_id, approved.run_generation
    );
    let Some(root) = absolute_dir.strip_suffix(&suffix) else {
        return false;
    };
    root.split(sep).all(|component| {
        !matches!(component, "" | "." | "..")
            && !component.chars().any(char::is_control)
            && (!windows || valid_windows_attachment_component(component))
    })
}

fn valid_windows_attachment_component(component: &str) -> bool {
    if component.contains(['/', ':', '<', '>', '"', '|', '?', '*'])
        || component.ends_with([' ', '.'])
    {
        return false;
    }
    // Win32 aliases device names even when followed by a file extension.
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn valid_attachment_commit(
    result: &AttachmentStageCommitResult,
    begin: &AttachmentStageBeginResult,
    approved: &AttachmentStageBeginParams,
) -> bool {
    if result.client_request_id != approved.client_request_id
        || result.session_id != approved.session_id
        || result.run_generation != approved.run_generation
        || result.pty_id != approved.pty_id
        || result.control_epoch != approved.control_epoch
        || result.managed_root_os != begin.managed_root_os
        || !is_attachment_staged_batch_id(&result.staged_batch_id)
        || result.items.len() != approved.items.len()
    {
        return false;
    }
    let sep = attachment_separator(begin.managed_root_os);
    result
        .items
        .iter()
        .zip(&approved.items)
        .enumerate()
        .all(|(index, (item, expected))| {
            item.index == index
                && item.kind == expected.kind
                && item.byte_len == expected.byte_len
                && item.sha256 == expected.sha256
                && item.host_path
                    == format!(
                        "{}{}{sep}{:02}.{}",
                        begin.managed_live_prefix,
                        result.staged_batch_id,
                        index + 1,
                        expected.kind.extension(),
                    )
        })
}

fn decode_result<T: DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value)
        .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string(), None))
}

impl PendingAttach {
    fn register(
        self,
        value: Option<&Value>,
        channels: &mut HashMap<u32, ChannelKind>,
        events: &mpsc::UnboundedSender<HostEvent>,
        deferred_tab_credit: bool,
    ) -> Result<Option<u32>, RpcError> {
        if matches!(self, Self::None) {
            return Ok(None);
        }
        let result = value.unwrap_or(&Value::Null);
        let channel = result["channel"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .filter(|&id| id != CONTROL_CHANNEL);
        if channel.is_some_and(|ch| channels.contains_key(&ch))
            || (channel.is_none()
                && !(matches!(self, Self::CatalogSub(..)) && result["channel"].is_null()))
        {
            return Err(RpcError::new(
                ErrorKind::Internal,
                "invalid or duplicate stream channel",
                None,
            ));
        }

        let stream = match self {
            Self::None => return Ok(None),
            Self::CatalogSub(updates, publish) => {
                let CatalogSubscribeResult { seq, catalog, reset_notice, activities, .. } =
                    CatalogSubscribeResult::deserialize(result)
                        .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string(), None))?;
                if publish {
                    let _ = events.send(HostEvent::CatalogSubscribed { seq, catalog, reset_notice, activities });
                }
                ChannelKind::CatalogSub {
                    line: Vec::new(),
                    events: updates,
                }
            }
            Self::TabStream(tab_id) => {
                TabAttachResult::deserialize(result)
                    .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string(), None))?;
                ChannelKind::TabStream {
                    tab_id,
                    credit: deferred_tab_credit.then(|| TabCreditWindow {
                        registration: Arc::new(()),
                        available: INITIAL_CREDIT,
                    }),
                }
            }
            Self::Ndjson(stream) => ChannelKind::Ndjson(stream),
            Self::Plugin(updates) => {
                let PluginSubscribeResult { plugins_rev, plugins, badges, .. } =
                    PluginSubscribeResult::deserialize(result)
                        .map_err(|e| RpcError::new(ErrorKind::Internal, e.to_string(), None))?;
                updates.send_replace(Some(Arc::new(PluginStreamEvent::Snapshot { plugins_rev, plugins, badges })));
                ChannelKind::Plugin(PluginIngress { latest_rev: plugins_rev, updates })
            },
        };
        if let Some(ch) = channel {
            channels.insert(ch, stream);
        }
        Ok(channel)
    }
}

fn host_notification(note: Notification, catalog_channel: bool) -> Option<HostEvent> {
    let mut params = note.params;
    match (catalog_channel, note.method.as_str()) {
        (false, "host.tab_control_changed") => Some(HostEvent::TabControlChanged {
            tab_id: params["tab_id"].as_str()?.to_owned(),
            pty_id: u32::try_from(params["pty_id"].as_u64()?).ok()?,
            mode: ControlMode::deserialize(&params["mode"]).ok()?,
            control_epoch: params["control_epoch"].as_u64()?,
        }),
        (_, "host.catalog_changed") => {
            let CatalogChange { seq, catalog } = serde_json::from_value(params).ok()?;
            Some(HostEvent::CatalogChanged { seq, catalog })
        }
        (false, "host.external_input" | "host.session_exited")
        | (true, "host.tab_activity_changed" | "host.tab_seen_changed") => {
            let method = note.method.strip_prefix("host.")?;
            params.as_object_mut()?.insert("type".into(), json!(method));
            match serde_json::from_value(params).ok()? {
                WireHostEvent::TabActivityChanged {
                    tab_id,
                    room_id,
                    run_generation,
                    agent_status,
                    foreground,
                    activity_seq,
                    seen_seq,
                } => Some(HostEvent::TabActivityChanged {
                    tab_id,
                    room_id,
                    run_generation,
                    agent_status,
                    foreground,
                    activity_seq,
                    seen_seq,
                }),
                WireHostEvent::TabSeenChanged {
                    tab_id,
                    run_generation,
                    activity_seq,
                    seen_seq,
                } => Some(HostEvent::TabSeenChanged {
                    tab_id,
                    run_generation,
                    activity_seq,
                    seen_seq,
                }),
                WireHostEvent::ExternalInput {
                    session_id,
                    pty_id,
                    run_generation,
                    byte_len,
                    from_session_id,
                    from_host_id,
                    is_remote,
                } => Some(HostEvent::ExternalInput {
                    session_id,
                    pty_id,
                    run_generation,
                    byte_len,
                    from_session_id,
                    from_host_id,
                    is_remote,
                }),
                WireHostEvent::SessionExited {
                    session_id,
                    room_id,
                    run_generation,
                    exit_code,
                } => Some(HostEvent::SessionExited {
                    session_id,
                    room_id,
                    run_generation,
                    exit_code,
                }),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dial::TransportGuard;
    use ddg_agents_proto::frame::{Frame, INITIAL_CREDIT};
    use ddg_agents_proto::host::RelayFrame;
    use ddg_agents_proto::terminal::CloseReason;
    use tokio::io::{BufReader, DuplexStream, duplex, split};

    #[tokio::test]
    async fn protocol_incompatibility_stops_managed_reconnect() {
        use ddg_agents_os::ipc::LocalListener;
        use tokio::io::AsyncBufReadExt;

        // Use a short private directory to stay below the Unix socket limit.
        let dir = std::env::temp_dir().join(format!("ddg-incompat-{}", std::process::id()));
        ddg_agents_os::fs::ensure_private_dir(&dir).unwrap();
        let socket = dir.join("host.sock");
        let listener = LocalListener::bind(&socket).unwrap().into_tokio().unwrap();
        let profile = HostProfile {
            transport: crate::HostTransport::Local {
                sock_path: Some(socket.to_str().unwrap().into()),
            },
            ..HostProfile::local_default()
        };
        let (client, mut events) = HostClient::start_managed(profile, "test");
        let mut peer = BufReader::new(listener.accept().await.unwrap().0);
        let mut request = String::new();
        peer.read_line(&mut request).await.unwrap();
        peer.get_mut().write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol_version\":99,\"host_id\":\"peer\",\"boot_generation\":1,\"conn_id\":1,\"app_version\":\"9.9.9\"}}\n").await.unwrap();
        assert!(
            matches!(event(&mut events).await, HostEvent::StateChanged(ConnectionState::ProtocolIncompatible { remote_protocol: 99, remote_version: Some(version), .. }) if version == "9.9.9")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_err()
        );
        drop(client);
        drop(listener);
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn managed_catalog_subscribe_retries_then_closes_and_redials() {
        use ddg_agents_os::ipc::LocalListener;
        use tokio::io::AsyncBufReadExt;
        use tokio::time::{Instant, timeout};

        let dir = std::env::temp_dir().join(format!("ddg-sub-{}", std::process::id()));
        ddg_agents_os::fs::ensure_private_dir(&dir).unwrap();
        let socket = dir.join("host.sock");
        let listener = LocalListener::bind(&socket).unwrap().into_tokio().unwrap();
        let profile = HostProfile {
            transport: crate::HostTransport::Local {
                sock_path: Some(socket.to_str().unwrap().into()),
            },
            ..HostProfile::local_default()
        };
        let (client, mut events) = HostClient::start_managed(profile, "test");
        let accept = async |conn_id| {
            let (stream, _) = timeout(Duration::from_secs(2), listener.accept())
                .await
                .expect("managed client did not dial")
                .unwrap();
            let mut peer = BufReader::new(stream);
            let mut line = String::new();
            assert_ne!(peer.read_line(&mut line).await.unwrap(), 0);
            assert_eq!(
                serde_json::from_str::<Request>(&line).unwrap().method,
                "hello"
            );
            let hello = Response::ok(
                json!(1),
                json!({
                    "protocol_version": ddg_agents_proto::terminal::PROTOCOL_VERSION,
                    "host_id": "peer", "boot_generation": 1, "conn_id": conn_id,
                }),
            );
            peer.write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                .await
                .unwrap();
            peer
        };

        let mut first = accept(1).await;
        assert!(matches!(
            event(&mut events).await,
            HostEvent::StateChanged(ConnectionState::Connected { conn_id: 1, .. })
        ));
        assert!(matches!(
            event(&mut events).await,
            HostEvent::VersionInfo { .. }
        ));
        let mut replied_at = Instant::now();
        for (id, delay) in [(2, 0), (3, 250), (4, 500)] {
            let frame = read_frame(&mut first).await;
            assert!(replied_at.elapsed() >= Duration::from_millis(delay));
            assert_eq!(
                (frame.channel, frame.kind),
                (CONTROL_CHANNEL, FrameKind::Data)
            );
            let request: Request = serde_json::from_slice(&frame.payload).unwrap();
            assert_eq!(request.method, "host.catalog_subscribe");
            assert_eq!(request.id, json!(id));
            let response = Response::err(
                request.id,
                RpcError::new(ErrorKind::Internal, "catalog\u{202e} unavailable\n", None),
            );
            replied_at = Instant::now();
            first
                .write_all(
                    &Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&response).unwrap())
                        .encode()
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        assert!(matches!(
            event(&mut events).await,
            HostEvent::StateChanged(ConnectionState::Reconnecting { attempt: 1, reason })
                if reason == "catalog subscribe failed: catalog unavailable"
        ));
        assert!(!client.is_connected());
        // The peer stays open: EOF must come from the client, not the fixture.
        assert_eq!(
            timeout(Duration::from_secs(2), first.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );

        let mut second = accept(2).await;
        assert!(matches!(
            event(&mut events).await,
            HostEvent::StateChanged(ConnectionState::Connected { conn_id: 2, .. })
        ));
        assert!(matches!(
            event(&mut events).await,
            HostEvent::VersionInfo { .. }
        ));
        rpc_reply(
            &mut second,
            "host.catalog_subscribe",
            json!({}),
            json!({"catalog": Catalog::empty("peer"), "seq": 1, "channel": 5}),
        )
        .await;
        assert!(matches!(
            event(&mut events).await,
            HostEvent::CatalogSubscribed { seq: 1, .. }
        ));
        client.close();
        drop(listener);
        std::fs::remove_dir(dir).unwrap();
    }

    fn mock_client() -> (
        Arc<HostClient>,
        mpsc::UnboundedReceiver<HostEvent>,
        DuplexStream,
    ) {
        mock_client_with_features(vec![])
    }

    fn mock_client_with_features(
        features: Vec<String>,
    ) -> (
        Arc<HostClient>,
        mpsc::UnboundedReceiver<HostEvent>,
        DuplexStream,
    ) {
        mock_client_with_options(features, false)
    }

    fn mock_client_with_options(
        features: Vec<String>,
        deferred_tab_credit: bool,
    ) -> (
        Arc<HostClient>,
        mpsc::UnboundedReceiver<HostEvent>,
        DuplexStream,
    ) {
        mock_profile_client(HostProfile::local_default(), features, deferred_tab_credit)
    }

    fn mock_profile_client(
        profile: HostProfile,
        features: Vec<String>,
        deferred_tab_credit: bool,
    ) -> (
        Arc<HostClient>,
        mpsc::UnboundedReceiver<HostEvent>,
        DuplexStream,
    ) {
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let client = Arc::new(HostClient {
            profile,
            active: Mutex::new(None),
            state: Mutex::new(ConnectionState::Connecting),
            closed: AtomicBool::new(false),
            deferred_tab_credit,
            event_tx,
            closed_signal: Notify::new(),
        });
        let peer = install_mock_connection(&client, features);
        assert!(matches!(
            events.try_recv().unwrap(),
            HostEvent::StateChanged(ConnectionState::Connected { .. })
        ));
        assert!(
            matches!(events.try_recv().unwrap(), HostEvent::VersionInfo {
            app_version: Some(app), platform: Some(platform), terminal_server_version: Some(terminal),
            holder_protocol_version: Some(3), active_pty_count: Some(4), rollback_version: Some(rollback),
        } if app == "1.2.3" && platform == "linux-x86_64" && terminal == "1.2.2" && rollback == "1.2.1")
        );
        (client, events, peer)
    }

    fn install_mock_connection(client: &Arc<HostClient>, features: Vec<String>) -> DuplexStream {
        install_mock_connection_with_id(client, features, 1)
    }

    fn install_mock_connection_with_id(client: &Arc<HostClient>, features: Vec<String>, conn_id: u64) -> DuplexStream {
        let (client_io, peer) = duplex(32 * 1024);
        let (reader, writer) = split(client_io);
        let _done = client.install_transport(FramedTransport {
            hello: HostHelloResult {
                protocol_version: 1,
                host_id: client
                    .profile
                    .expected_host_id
                    .clone()
                    .unwrap_or_else(|| "peer".into()),
                boot_generation: 1,
                conn_id,
                features,
                app_version: Some("1.2.3".into()),
                platform: Some("linux-x86_64".into()),
                terminal_server_version: Some("1.2.2".into()),
                holder_protocol_version: Some(3),
                active_pty_count: Some(4),
                rollback_version: Some("1.2.1".into()),
            },
            reader: BufReader::new(Box::new(reader)),
            writer: Box::new(writer),
            guard: TransportGuard::default(),
        });
        peer
    }

    async fn read_frame(peer: &mut (impl tokio::io::AsyncRead + Unpin)) -> Frame {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut header = [0; HEADER_LEN];
            peer.read_exact(&mut header).await.unwrap();
            let (channel, kind, len) = decode_header(&header).unwrap();
            let mut payload = vec![0; len];
            peer.read_exact(&mut payload).await.unwrap();
            Frame {
                channel,
                kind,
                payload,
            }
        })
        .await
        .expect("frame timed out")
    }

    async fn rpc_reply(
        peer: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
        method: &str,
        params: Value,
        result: Value,
    ) {
        let frame = read_frame(peer).await;
        assert_eq!(
            (frame.channel, frame.kind),
            (CONTROL_CHANNEL, FrameKind::Data)
        );
        let request: Request = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.method, method);
        assert_eq!(request.params, params);
        let response = Response::ok(request.id, result);
        peer.write_all(
            &Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&response).unwrap())
                .encode()
                .unwrap(),
        )
        .await
        .unwrap();
    }

    async fn notify(peer: &mut DuplexStream, channel: u32, method: &str, params: Value) {
        let mut bytes =
            serde_json::to_vec(&ddg_agents_proto::rpc::Notification::new(method, params)).unwrap();
        if channel != CONTROL_CHANNEL {
            bytes.push(b'\n');
        }
        peer.write_all(&Frame::data(channel, bytes).encode().unwrap())
            .await
            .unwrap();
    }

    async fn event(events: &mut mpsc::UnboundedReceiver<HostEvent>) -> HostEvent {
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    const ROOM_ID: &str = "rm_00000000000000000000000001";
    const TAB_ID: &str = "ses_00000000000000000000000001";
    const SENDER_ID: &str = "ses_00000000000000000000000002";

    #[tokio::test]
    async fn operator_resume_calls_are_gated_and_use_typed_wire_contracts() {
        let (old, _old_events, mut old_peer) = mock_client();
        let (client, _events, mut peer) =
            mock_client_with_features(vec![FEATURE_AGENT_RESUME_V1.into()]);
        macro_rules! check {
            ($method:ident, $params:expr, $reply:expr) => {{
                let params = $params;
                let reply = $reply;
                let err = old
                    .$method(serde_json::from_value(params.clone()).unwrap())
                    .await
                    .unwrap_err();
                assert_eq!(err.data.code.as_deref(), Some("host_update_required"));
                let (result, _) = tokio::join!(
                    client.$method(serde_json::from_value(params.clone()).unwrap()),
                    rpc_reply(&mut peer, concat!("host.", stringify!($method)), params, reply.clone())
                );
                let result = result.unwrap();
                assert_eq!(result, serde_json::from_value(reply).unwrap());
                result
            }};
        }
        let policy = json!({"policy": "off", "hook_consent": {
            "approved_providers": [], "auto_link_future_detected": false
        }, "remote_auto_resume_approved": false});
        let resumed = check!(tab_resume, json!({
            "tab_id": TAB_ID, "expected_run_generation": 3, "expected_binding_rev": 7,
            "cols": 80, "rows": 24, "default_size": true, "trigger": "manual"
        }), json!({"tab": {
            "id": TAB_ID, "run_generation": 4, "executor": {"kind": "default_shell"},
            "runtime": {"state": "running", "pty_id": 1, "pid": 2}
        }}));
        assert_eq!(resumed.tab.executor, ExecutorSpec::DefaultShell);
        check!(recovery_snapshot, json!({}), json!({
            "host_id": "peer", "recovery_epoch": "epoch", "cancelled": false,
            "policy": "off", "candidates": []
        }));
        check!(recovery_start, json!({
            "recovery_epoch": "epoch", "targets": [{"tab_id": TAB_ID,
                "expected_run_generation": 3, "expected_binding_rev": 7}],
            "cols": 80, "rows": 24, "default_size": true
        }), json!({"queued_tab_ids": [TAB_ID]}));
        check!(recovery_cancel, json!({"recovery_epoch": "epoch"}), json!({"cancelled": true}));
        check!(tab_set_resume_excluded, json!({
            "tab_id": TAB_ID, "expected_run_generation": 3, "expected_binding_rev": 7,
            "auto_resume_excluded": true
        }), json!({"resume": {"provider": "pi", "availability": "ready", "binding_rev": 8,
            "auto_resume_excluded": true}}));
        check!(resume_policy_get, json!({}), policy.clone());
        check!(resume_policy_set, json!({"policy": "off"}), policy);
        let hooks = json!({"auto_link_future_detected": false, "providers": []});
        check!(resume_hooks_status, json!({}), hooks.clone());
        check!(resume_hooks_install, json!({"providers": ["pi"], "grant_consent": false}), hooks.clone());
        check!(resume_hooks_uninstall, json!({"providers": [], "revoke_consent": true}), hooks);

        let mut byte = [0];
        assert!(
            tokio::time::timeout(Duration::from_millis(50), old_peer.read(&mut byte))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn room_icon_calls_require_feature_and_use_the_typed_wire_contract() {
        let (client, _events, mut old_peer) = mock_client();
        let get = RoomIconGetParams {
            room_id: ROOM_ID.into(),
            sha256: "a".repeat(64),
        };
        let update = RoomUpdateParams {
            room_id: ROOM_ID.into(),
            name: None,
            icon: Some(ddg_agents_proto::host::RoomIconPatch::Clear),
        };
        assert!(!client.supports_room_icons());
        assert_eq!(
            client
                .room_update(update.clone())
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::Unavailable
        );
        assert_eq!(
            client
                .room_icon_get(get.clone())
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::Unavailable
        );
        // Legacy rename and clear still use the original RPC on a legacy peer.
        let room = json!({"id": ROOM_ID, "kind": "standard", "visibility": "visible", "auto_name": "room", "tabs": []});
        let (result, _) = tokio::join!(
            client.room_rename(ROOM_ID.into(), None),
            rpc_reply(
                &mut old_peer,
                "host.room_rename",
                json!({"room_id": ROOM_ID}),
                json!({"room": room})
            )
        );
        assert_eq!(result.unwrap().room.icon, None);

        client.clear_active();
        let mut peer = install_mock_connection(&client, vec![FEATURE_ROOM_ICONS_V1.into()]);
        assert!(client.supports_room_icons());
        let (result, _) = tokio::join!(
            client.room_update(update),
            rpc_reply(
                &mut peer,
                "host.room_update",
                json!({"room_id": ROOM_ID, "icon": {"op": "clear"}}),
                json!({"room": room, "catalog_seq": 2})
            )
        );
        assert_eq!(result.unwrap().catalog_seq, 2);

        let meta = json!({"sha256": get.sha256, "mime": "image/png", "width": 1, "height": 1, "bytes": 70});
        let (result, _) = tokio::join!(
            client.room_icon_get(get.clone()),
            rpc_reply(
                &mut peer,
                "host.room_icon_get",
                json!({"room_id": ROOM_ID, "sha256": get.sha256}),
                json!({"icon": meta, "data_b64": "AA=="})
            )
        );
        let result = result.unwrap();
        assert_eq!(result.icon.sha256, get.sha256);
        assert_eq!(result.data_b64, "AA==");
        client.close();
        assert!(!client.supports_room_icons());
        assert_eq!(
            client.room_icon_get(get).await.unwrap_err().data.kind,
            ErrorKind::Unavailable
        );
    }

    #[tokio::test]
    async fn room_icon_call_does_not_cross_connections_or_accept_a_stale_reply() {
        let (client, _events, mut peer) =
            mock_client_with_features(vec![FEATURE_ROOM_ICONS_V1.into()]);
        let mut call = Box::pin(client.room_update(RoomUpdateParams {
            room_id: ROOM_ID.into(),
            name: None,
            icon: Some(ddg_agents_proto::host::RoomIconPatch::Clear),
        }));
        let frame = tokio::select! {
            frame = read_frame(&mut peer) => frame,
            result = &mut call => panic!("completed before request: {result:?}"),
        };
        let request: Request = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.method, "host.room_update");

        // Leave the previous peer alive to deliver a late reply after replacement,
        // even with the same advertised host and connection IDs.
        let mut replacement = install_mock_connection(&client, vec![FEATURE_ROOM_ICONS_V1.into()]);
        let room = json!({"id": ROOM_ID, "kind": "standard", "visibility": "visible", "auto_name": "room", "tabs": []});
        let response = Response::ok(request.id, json!({"room": room, "catalog_seq": 2}));
        peer.write_all(
            &Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&response).unwrap())
                .encode()
                .unwrap(),
        )
        .await
        .unwrap();
        let err = call.await.unwrap_err();
        assert_eq!(err.data.kind, ErrorKind::Unavailable);
        assert!(err.message.contains("connection changed"));
        let (ping, _) = tokio::join!(
            client.call_raw("ping", json!({})),
            rpc_reply(&mut replacement, "ping", json!({}), json!({"ok": true}))
        );
        ping.unwrap();
    }

    #[tokio::test]
    async fn v2_ids_and_attached_run_generation() {
        let (client, mut events, mut peer) = mock_client();
        let serve = tokio::spawn(async move {
            rpc_reply(&mut peer, "host.room_rename", json!({"room_id": ROOM_ID, "name": "new"}),
                json!({"room": {"id": ROOM_ID, "kind": "standard", "visibility": "visible", "name": "new", "auto_name": "room", "tabs": []}})).await;
            rpc_reply(&mut peer, "host.tab_attach", json!({"tab_id": TAB_ID, "want_control": true, "cols": 80, "rows": 24, "history_lines": 10}),
                json!({"channel": 3, "run_generation": 8, "mode": "control", "control_epoch": 1, "cols": 80, "rows": 24, "runtime": {"state": "running", "pty_id": 7, "pid": 8}})).await;
            peer.write_all(&Frame::data(3, b"paint".to_vec()).encode().unwrap())
                .await
                .unwrap();
            notify(
                &mut peer,
                0,
                "host.tab_control_changed",
                json!({"tab_id": TAB_ID, "pty_id": 7, "mode": "readonly", "control_epoch": 2}),
            )
            .await;
            assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 5));
        });
        let room = client
            .room_rename(ROOM_ID.into(), Some("new".into()))
            .await
            .unwrap()
            .room;
        assert_eq!(room.id, ROOM_ID);
        let tab = client
            .tab_attach(TAB_ID.into(), true, 80, 24, 10)
            .await
            .unwrap();
        assert_eq!(tab.tab_id, TAB_ID);
        assert_eq!(tab.run_generation, 8);
        assert!(
            matches!(event(&mut events).await, HostEvent::StreamData { tab_id, channel: 3, bytes } if tab_id == TAB_ID && bytes == b"paint")
        );
        assert!(
            matches!(event(&mut events).await, HostEvent::TabControlChanged { tab_id, pty_id: 7, mode: ControlMode::Readonly, control_epoch: 2 } if tab_id == TAB_ID)
        );
        serve.await.unwrap();
    }

    async fn mock_attach(client: &HostClient, peer: &mut DuplexStream) {
        let (attached, _) = tokio::join!(
            client.tab_attach(TAB_ID.into(), true, 80, 24, 0),
            rpc_reply(
                peer,
                "host.tab_attach",
                json!({"tab_id": TAB_ID, "want_control": true, "cols": 80, "rows": 24, "history_lines": 0}),
                json!({"channel": 3, "run_generation": 8, "mode": "control", "control_epoch": 1, "cols": 80, "rows": 24, "runtime": {"state": "running", "pty_id": 7, "pid": 8}})
            ),
        );
        assert_eq!(attached.unwrap().channel, 3);
    }

    #[tokio::test]
    async fn deferred_credit_splits_oversized_data_and_cannot_cross_registrations() {
        let (client, mut events, mut peer) = mock_client_with_options(vec![], true);
        mock_attach(&client, &mut peer).await;
        peer.write_all(&Frame::data(3, vec![b'a'; DATA_CHUNK + 7]).encode().unwrap())
            .await
            .unwrap();
        peer.write_all(&Frame::resize(3, 100, 30).encode().unwrap())
            .await
            .unwrap();
        let HostEvent::DeferredStreamData {
            bytes,
            credit: stale,
            ..
        } = event(&mut events).await
        else {
            panic!("expected first DATA chunk");
        };
        assert_eq!(bytes, vec![b'a'; DATA_CHUNK]);
        let HostEvent::DeferredStreamData { bytes, credit, .. } = event(&mut events).await else {
            panic!("expected last DATA chunk");
        };
        assert_eq!(bytes, b"aaaaaaa");
        assert!(matches!(
            event(&mut events).await,
            HostEvent::StreamResize {
                channel: 3,
                cols: 100,
                rows: 30,
                ..
            }
        ));
        let copy = credit.clone();
        drop(credit);
        assert!(!HostClient::grant_tab_credit(&copy, 8));
        assert!(HostClient::grant_tab_credit(&copy, 2));
        drop(copy);
        assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 2));
        assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 5));

        client.detach_channel(3);
        assert_eq!(read_frame(&mut peer).await, Frame::close(3, vec![]));
        mock_attach(&client, &mut peer).await;
        assert!(!HostClient::grant_tab_credit(&stale, 1));
        drop(stale);
        peer.write_all(&Frame::data(3, vec![b'b']).encode().unwrap())
            .await
            .unwrap();
        let HostEvent::DeferredStreamData { credit, .. } = event(&mut events).await else {
            panic!("expected fresh DATA");
        };
        drop(credit);
        assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 1));
    }

    #[tokio::test]
    async fn deferred_credit_cannot_cross_reconnect_with_reused_ids() {
        let (client, mut events, mut peer) = mock_client_with_options(vec![], true);
        mock_attach(&client, &mut peer).await;
        let data = Frame::data(3, vec![b'a'; 5]).encode().unwrap();
        peer.write_all(&data).await.unwrap();
        let HostEvent::DeferredStreamData { credit: stale, .. } = event(&mut events).await else {
            panic!("expected original connection DATA");
        };

        client.clear_active();
        let mut peer = install_mock_connection(&client, vec![]);
        assert!(matches!(
            event(&mut events).await,
            HostEvent::StateChanged(ConnectionState::Connected { conn_id: 1, .. })
        ));
        assert!(matches!(
            event(&mut events).await,
            HostEvent::VersionInfo { .. }
        ));
        mock_attach(&client, &mut peer).await;
        assert!(!HostClient::grant_tab_credit(&stale, 1));
        drop(stale);

        peer.write_all(&data).await.unwrap();
        let HostEvent::DeferredStreamData { credit, .. } = event(&mut events).await else {
            panic!("expected replacement connection DATA");
        };
        assert!(HostClient::grant_tab_credit(&credit, 2));
        assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 2));
        drop(credit);
        assert_eq!(read_frame(&mut peer).await, Frame::credit(3, 3));
    }

    #[tokio::test]
    async fn deferred_credit_rejects_peer_overdraw() {
        let (client, mut events, mut peer) = mock_client_with_options(vec![], true);
        mock_attach(&client, &mut peer).await;
        peer.write_all(
            &Frame::data(3, vec![0; INITIAL_CREDIT + 1])
                .encode()
                .unwrap(),
        )
        .await
        .unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), peer.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert!(events.try_recv().is_err());
    }

    fn room_delete_params() -> RoomDeleteParams {
        RoomDeleteParams {
            host_id: "peer".into(), room_id: "rm_fixture".into(),
            expected_tab_ids: vec!["ses_fixture".into()], request_id: "delete-fixture".into(),
        }
    }

    #[tokio::test]
    async fn direct_close_checks_connection_before_sending() {
        let (client, _, mut peer) = mock_client();
        for (host, conn) in [("other", 1), ("peer", 2)] {
            let error = client.tab_close_on_conn(host, conn, TAB_ID.into(), "close".into()).await.unwrap_err();
            assert_eq!(error.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        }
        let (result, _) = tokio::join!(
            client.tab_close_on_conn("peer", 1, TAB_ID.into(), "close".into()),
            rpc_reply(&mut peer, "host.tab_close", json!({"tab_id":TAB_ID,"request_id":"close"}), json!({"removed_room":true})),
        );
        assert!(result.unwrap().removed_room);
    }

    #[tokio::test]
    async fn room_delete_rejects_unsupported_and_stale_before_enqueue() {
        let (client, _, mut peer) = mock_client_with_features(vec!["parent_close_v1".into()]);
        assert!(!client.supports_room_delete());
        for (id, code) in [(1, "host_update_required"), (2, CLOSE_REQUEST_NOT_SENT)] {
            let err = client.room_delete_on_conn(id, room_delete_params()).await.unwrap_err();
            assert_eq!(err.data.code.as_deref(), Some(code));
        }
        let (ping, _) = tokio::join!(client.call_raw("ping", json!({})), rpc_reply(&mut peer, "ping", json!({}), json!({})));
        ping.unwrap();
    }

    #[tokio::test]
    async fn room_delete_does_not_retry_after_timeout_or_disconnect() {
        for disconnect in [false, true] {
            let (client, _, mut peer) = mock_client_with_features(vec![FEATURE_ROOM_DELETE_V1.into()]);
            assert!(client.supports_room_delete());
            let conn = client.require_connection().unwrap();
            let params = room_delete_params();
            let timeout = if disconnect { Duration::from_secs(2) } else { Duration::from_millis(30) };
            let mut call = Box::pin(client.room_delete_on_conn_with_timeout(1, params.clone(), timeout));
            let frame = tokio::select! {
                frame = read_frame(&mut peer) => frame,
                result = &mut call => panic!("returned before enqueue: {result:?}"),
            };
            let request: Request = serde_json::from_slice(&frame.payload).unwrap();
            assert_eq!(request.method, "host.room_delete");
            assert_eq!(request.params, json!(params));
            if disconnect {
                drop(peer);
                assert_ne!(call.await.unwrap_err().data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
                let mut replacement = install_mock_connection_with_id(&client, vec![FEATURE_ROOM_DELETE_V1.into()], 2);
                let (ping, _) = tokio::join!(client.call_raw("ping", json!({})), rpc_reply(&mut replacement, "ping", json!({}), json!({})));
                ping.unwrap();
            } else {
                assert!(call.await.unwrap_err().message.contains("timed out"));
                let (ping, _) = tokio::join!(client.call_raw("ping", json!({})), rpc_reply(&mut peer, "ping", json!({}), json!({})));
                ping.unwrap();
            }
            assert!(conn.pending.lock().unwrap().is_empty());
        }
    }

    fn cascade_params() -> TabCloseCascadeParams {
        TabCloseCascadeParams {
            host_id: "peer".into(),
            parent: ddg_agents_proto::host::CloseTargetRef { tab_id: "parent".into(), run_generation: 3 },
            request_id: "cascade-fixture".into(),
        }
    }

    #[test]
    fn cascade_unsupported_requires_definitive_method_not_found() {
        let legacy = RpcError::not_found(r#"unknown method "host.tab_close_cascade""#);
        let standard = RpcError { code: -32601, message: "Method not found".into(), ..legacy.clone() };
        assert!(is_unsupported_tab_close_cascade(&legacy));
        assert!(is_unsupported_tab_close_cascade(&standard));
        for error in [
            RpcError::with_code(ErrorKind::NotFound, CLOSE_REQUEST_NOT_SENT, &legacy.message, None),
            RpcError::session_not_found(&legacy.message),
            RpcError::room_not_found(&legacy.message),
            RpcError::host_not_found(&legacy.message),
            RpcError::generation_mismatch(&legacy.message),
            RpcError::session_not_running(&legacy.message),
            RpcError::permission_denied(&legacy.message),
            RpcError::not_found("not found"),
            RpcError::not_found(r#"unknown method "host.tab_close""#),
            RpcError::new(ErrorKind::Unavailable, "request timed out", None),
            RpcError::new(ErrorKind::Unavailable, "broken pipe", None),
            RpcError::new(ErrorKind::Unavailable, "host connection changed during close request", None),
            RpcError { code: -32601, ..RpcError::permission_denied("denied") },
        ] {
            assert!(!is_unsupported_tab_close_cascade(&error), "{error:?}");
        }
    }

    #[tokio::test]
    async fn cascade_sends_with_or_without_historical_advertisement() {
        for features in [vec![], vec![concat!("parent_close_", "cascade_v1").into()]] {
            let (client, _, mut peer) = mock_client_with_features(features);
            let params = cascade_params();
            let (result, _) = tokio::join!(client.tab_close_cascade_on_conn(1, params.clone()),
                rpc_reply(&mut peer, "host.tab_close_cascade", json!(params), json!({"removed_room": true, "descendants": []})));
            assert!(result.unwrap().removed_room);
        }
    }

    #[tokio::test]
    async fn cascade_reserved_remote_codes_do_not_become_unsupported() {
        for code in [CLOSE_REQUEST_NOT_SENT, "host_update_required"] {
            for (number, message) in [(-32001, r#"unknown method "host.tab_close_cascade""#), (-32601, "Method not found")] {
                let (client, _, mut peer) = mock_client_with_features(vec![]);
                let mut close = Box::pin(client.tab_close_cascade_on_conn(1, cascade_params()));
                let frame = tokio::select! {
                    frame = read_frame(&mut peer) => frame,
                    result = &mut close => panic!("returned before enqueue: {result:?}"),
                };
                let request: Request = serde_json::from_slice(&frame.payload).unwrap();
                let error = RpcError { code: number, ..RpcError::with_code(ErrorKind::NotFound, code, message, None) };
                let reply = Response::err(request.id, error);
                peer.write_all(&Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&reply).unwrap()).encode().unwrap()).await.unwrap();
                let error = close.await.unwrap_err();
                assert!(error.data.code.is_none());
                assert!(!is_unsupported_tab_close_cascade(&error));
            }
        }
    }

    #[tokio::test]
    async fn cascade_requires_pinned_connection() {
        let (client, _, mut peer) = mock_client_with_features(vec![]);
        let params = cascade_params();
        let mut wrong = params.clone();
        wrong.host_id = "other".into();
        for (conn_id, params) in [(1, wrong), (7, params)] {
            let error = client.tab_close_cascade_on_conn(conn_id, params).await.unwrap_err();
            assert_eq!(error.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        }
        let (ping, _) = tokio::join!(client.call_raw("ping", json!({})), rpc_reply(&mut peer, "ping", json!({}), json!({})));
        ping.unwrap();
    }

    #[tokio::test]
    async fn cascade_rejects_old_request_and_reply_on_same_host_replacement() {
        let (client, _, mut peer) = mock_client_with_features(vec![]);
        let old = client.require_connection().unwrap();
        let params = cascade_params();
        let mut close = Box::pin(client.tab_close_cascade_on_conn(1, params.clone()));
        let frame = tokio::select! {
            frame = read_frame(&mut peer) => frame,
            result = &mut close => panic!("close returned before reply: {result:?}"),
        };
        let request: Request = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.method, "host.tab_close_cascade");
        assert_eq!(request.params, json!(params));
        let (reply, _) = old.pending.lock().unwrap().remove(&request.id.as_u64().unwrap()).unwrap();
        reply.send(Response::err(request.id, RpcError::not_found(r#"unknown method "host.tab_close_cascade""#))).unwrap();
        client.clear_active();
        let mut replacement = install_mock_connection_with_id(&client, vec![], 2);
        let stale_reply = close.await.unwrap_err();
        assert!(stale_reply.message.contains("connection changed"));
        assert!(!is_unsupported_tab_close_cascade(&stale_reply));
        assert_ne!(stale_reply.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        let stale_request = client.tab_close_cascade_on_conn(1, params).await.unwrap_err();
        assert_eq!(stale_request.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        let (ping, _) = tokio::join!(client.call_raw("ping", json!({})), rpc_reply(&mut replacement, "ping", json!({}), json!({})));
        ping.unwrap();
    }

    #[tokio::test]
    async fn cascade_closed_writer_is_known_unsent() {
        let (client, _, peer) = mock_client_with_features(vec![]);
        let conn = client.require_connection().unwrap();
        drop(peer);
        tokio::time::timeout(Duration::from_secs(2), conn.tx.closed()).await.unwrap();
        let error = client.tab_close_cascade_on_conn(1, cascade_params()).await.unwrap_err();
        assert_eq!(error.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        assert!(conn.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cascade_mock_timeout_after_enqueue_is_uncertain_and_cleans_pending() {
        assert_eq!(CASCADE_CLOSE_RPC_TIMEOUT, Duration::from_secs(120));
        let (client, _, mut peer) = mock_client_with_features(vec![]);
        let params = cascade_params();
        let (result, frame) = tokio::join!(
            client.tab_close_cascade_on_conn_with_timeout(1, params.clone(), Duration::from_millis(20)),
            read_frame(&mut peer),
        );
        let request: Request = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.method, "host.tab_close_cascade");
        assert_eq!(request.params, json!(params));
        let error = result.unwrap_err();
        assert!(error.message.contains("timed out"));
        assert!(!is_unsupported_tab_close_cascade(&error));
        assert_ne!(error.data.code.as_deref(), Some(CLOSE_REQUEST_NOT_SENT));
        assert!(client.require_connection().unwrap().pending.lock().unwrap().is_empty());
    }

    const WORKTREE_TEST_ROOM: &str = "rm_00000000000000000000000001";
    const WORKTREE_TEST_REPO: &str = "repo_0123456789abcdef";
    const WORKTREE_TEST_PATH: &str = "/src/작업 tree";

    fn scoped_create_test_params() -> (TabCreateParams, SessionCreateParams) {
        let scope = json!({"repo_id":WORKTREE_TEST_REPO, "worktree_path":WORKTREE_TEST_PATH});
        (
            serde_json::from_value(json!({"room_id":WORKTREE_TEST_ROOM, "cols":80, "rows":24, "worktree_scope":scope})).unwrap(),
            serde_json::from_value(json!({"room_id":WORKTREE_TEST_ROOM, "session_token":"test-token", "worktree_scope":scope})).unwrap(),
        )
    }

    #[tokio::test]
    async fn scoped_and_unscoped_creates_work_without_feature_advertisement() {
        let (old, _events, mut peer) = mock_client();
        let (mut tab, mut session) = scoped_create_test_params();
        tab.worktree_scope = None;
        session.worktree_scope = None;
        let tab_result = json!({"tab":{
            "id":"ses_00000000000000000000000001", "run_generation":1,
            "runtime":{"state":"stopped_after_reboot"}
        }});
        let session_result = json!({"session":{
            "session_id":"ses_00000000000000000000000001", "room_id":WORKTREE_TEST_ROOM,
            "room_kind":"standard", "visibility":"visible", "host_id":"peer", "title":"test",
            "run_generation":1, "runtime":{"state":"stopped_after_reboot"}
        }});
        let (result, _) = tokio::join!(
            old.tab_create_with_agent(tab),
            rpc_reply(
                &mut peer,
                "host.tab_create",
                json!({"room_id":WORKTREE_TEST_ROOM, "cols":80, "rows":24, "executor":{"kind":"default_shell"}}),
                tab_result.clone()
            )
        );
        assert!(result.is_ok());
        let (result, _) = tokio::join!(
            old.session_create(session),
            rpc_reply(
                &mut peer,
                "host.session_create",
                json!({"room_id":WORKTREE_TEST_ROOM, "session_token":"test-token"}),
                session_result.clone()
            )
        );
        assert!(result.is_ok());

        let (new, _events, mut peer) = mock_client();
        let (tab, mut session) = scoped_create_test_params();
        session.host_id = Some("other-host".into());
        assert_eq!(
            new.session_create(session.clone())
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::InvalidParams
        );
        session.host_id = None;
        let (result, _) = tokio::join!(
            new.tab_create_with_agent(tab.clone()),
            rpc_reply(&mut peer, "host.tab_create", json!(tab), tab_result)
        );
        assert!(result.is_ok());
        let (result, _) = tokio::join!(
            new.session_create(session.clone()),
            rpc_reply(
                &mut peer,
                "host.session_create",
                json!(session),
                session_result
            )
        );
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn worktree_calls_reject_late_success_and_error_replies_without_replay() {
        async fn replace_and_reply<T: std::fmt::Debug>(
            client: &Arc<HostClient>,
            peer: &mut DuplexStream,
            expected_method: &str,
            request: impl std::future::Future<Output = Result<T, RpcError>>,
            error: bool,
        ) -> DuplexStream {
            let mut pending = std::pin::pin!(request);
            let sent = tokio::select! {
                frame = read_frame(peer) => serde_json::from_slice::<Request>(&frame.payload).unwrap(),
                result = &mut pending => panic!("replied before request: {result:?}"),
            };
            assert_eq!(sent.method, expected_method);
            // Keep the old peer alive to exercise the check after a reply actually arrives.
            let mut replacement =
                install_mock_connection(client, vec![]);
            let reply = if error {
                Response::err(sent.id, RpcError::invalid_params("old host result"))
            } else {
                Response::ok(sent.id, json!({}))
            };
            peer.write_all(
                &Frame::data(CONTROL_CHANNEL, serde_json::to_vec(&reply).unwrap())
                    .encode()
                    .unwrap(),
            )
            .await
            .unwrap();
            let err = pending.await.unwrap_err();
            assert_eq!(err.data.kind, ErrorKind::Unavailable);
            assert!(err.message.contains("connection changed"));
            let (ping, _) = tokio::join!(
                client.call_raw("ping", json!({})),
                rpc_reply(&mut replacement, "ping", json!({}), json!({"ok":true}))
            );
            assert!(ping.is_ok());
            replacement
        }

        let (client, _events, mut peer) = mock_client();
        let mut peer = replace_and_reply(
            &client,
            &mut peer,
            "host.worktree_list",
            client.worktree_list(WorktreeListParams {
                room_id: WORKTREE_TEST_ROOM.into(),
            }),
            false,
        )
        .await;
        let (tab, session) = scoped_create_test_params();
        let mut peer = replace_and_reply(
            &client,
            &mut peer,
            "host.tab_create",
            client.tab_create_with_agent(tab),
            true,
        )
        .await;
        let _peer = replace_and_reply(
            &client,
            &mut peer,
            "host.session_create",
            client.session_create(session),
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn worktree_list_uses_single_repo_results_on_both_routes() {
        let (client, _events, mut peer) = mock_client();
        let room_id = WORKTREE_TEST_ROOM.to_owned();
        let report = json!({"repo":{"repo_id":WORKTREE_TEST_REPO,"status":{"kind":"ok","items":[]}}});
        let (listed, _) = tokio::join!(
            client.worktree_list(WorktreeListParams { room_id: room_id.clone() }),
            rpc_reply(&mut peer, "host.worktree_list", json!({"room_id":room_id}), report.clone()),
        );
        assert_eq!(json!(listed.unwrap()), report);

        let (listed, _) = tokio::join!(
            client.session_worktree_list(SessionWorktreeListParams {
                room_id: room_id.clone(),
                session_token: "test-token".into(),
            }),
            rpc_reply(&mut peer, "host.session_worktree_list",
                json!({"room_id":room_id,"session_token":"test-token"}), json!({})),
        );
        assert_eq!(listed.unwrap().repo, None);
    }

    #[tokio::test]
    async fn identical_worktree_paths_are_isolated_on_mock_ssh_and_docker_hosts() {
        let profiles: Vec<HostProfile> = serde_json::from_value(json!([
            {"id":"ssh", "label":"SSH", "expected_host_id":"ssh-host", "transport":{"kind":"ssh", "target":"example"}},
            {"id":"docker", "label":"Docker", "expected_host_id":"docker-host", "transport":{"kind":"docker_exec", "container":"example"}}
        ])).unwrap();
        let mut hosts = profiles.into_iter().map(|profile| {
            mock_profile_client(profile, vec![], false)
        });
        let (ssh, _ssh_events, mut ssh_peer) = hosts.next().unwrap();
        let (docker, _docker_events, mut docker_peer) = hosts.next().unwrap();
        assert_ne!(
            ssh.hello().unwrap().host_id,
            docker.hello().unwrap().host_id
        );
        let params = WorktreeRemoveParams {
            room_id: WORKTREE_TEST_ROOM.into(),
            repo_id: WORKTREE_TEST_REPO.into(),
            worktree_path: WORKTREE_TEST_PATH.into(),
            force_level: 0,
        };
        let ssh_result = json!({
            "removed_path":WORKTREE_TEST_PATH,"git_removed":true,"catalog_saved":false,
            "catalog_save_error":"test partial success","reclassified_tabs":[],
            "repo_worktrees":{"repo_id":WORKTREE_TEST_REPO,"status":{"kind":"ok","items":[]}}
        });
        let mut docker_result = ssh_result.clone();
        docker_result["catalog_saved"] = json!(true);
        docker_result
            .as_object_mut()
            .unwrap()
            .remove("catalog_save_error");
        let (a, b, _, _) = tokio::join!(
            ssh.worktree_remove(params.clone()),
            docker.worktree_remove(params.clone()),
            rpc_reply(
                &mut ssh_peer,
                "host.worktree_remove",
                json!(params),
                ssh_result.clone()
            ),
            rpc_reply(
                &mut docker_peer,
                "host.worktree_remove",
                json!(params),
                docker_result.clone()
            ),
        );
        assert_eq!(json!(a.unwrap()), ssh_result);
        assert_eq!(json!(b.unwrap()), docker_result);
    }

    #[tokio::test]
    async fn room_icons_require_capability_and_use_typed_wire_contract() {
        let (client, _events, mut peer) = mock_client();
        let update = RoomUpdateParams {
            room_id: ROOM_ID.into(),
            name: None,
            icon: Some(ddg_agents_proto::host::RoomIconPatch::Clear),
        };
        let get = RoomIconGetParams {
            room_id: ROOM_ID.into(),
            sha256: "a".repeat(64),
        };
        assert!(!client.supports_room_icons());
        assert_eq!(
            client.room_update(update.clone()).await.unwrap_err().data.kind,
            ErrorKind::Unavailable
        );
        assert_eq!(
            client.room_icon_get(get.clone()).await.unwrap_err().data.kind,
            ErrorKind::Unavailable
        );
        let (ping, _) = tokio::join!(
            client.call_raw("ping", json!({})),
            rpc_reply(&mut peer, "ping", json!({}), json!({"ok": true}))
        );
        ping.unwrap();
        client.close();

        let (client, _events, mut peer) =
            mock_client_with_features(vec![FEATURE_ROOM_ICONS_V1.into()]);
        assert!(client.supports_room_icons());
        let room = json!({
            "id": ROOM_ID, "kind": "standard", "visibility": "visible",
            "auto_name": "folder", "tabs": []
        });
        let (updated, _) = tokio::join!(
            client.room_update(update),
            rpc_reply(&mut peer, "host.room_update", json!({"room_id": ROOM_ID, "icon":{"op":"clear"}}),
                json!({"room": room, "catalog_seq":7}))
        );
        let updated = updated.unwrap();
        assert_eq!(updated.catalog_seq, 7);
        assert_eq!(updated.room.id, ROOM_ID);
        assert!(updated.room.icon.is_none());

        let wire = json!({"room_id": ROOM_ID, "sha256": get.sha256});
        let icon = json!({"sha256": get.sha256, "mime":"image/png", "width":1, "height":1, "bytes":1});
        let (fetched, _) = tokio::join!(
            client.room_icon_get(get.clone()),
            rpc_reply(&mut peer, "host.room_icon_get", wire.clone(), json!({"icon":icon, "data_b64": "YQ=="}))
        );
        let fetched = fetched.unwrap();
        assert_eq!(fetched.icon.sha256, get.sha256);
        assert_eq!(fetched.data_b64, "YQ==");
        let (malformed, _) = tokio::join!(
            client.room_icon_get(get),
            rpc_reply(&mut peer, "host.room_icon_get", wire, json!("private icon payload"))
        );
        assert_eq!(malformed.unwrap_err().message, "invalid room icon RPC reply");
    }

    #[tokio::test]
    async fn room_icon_update_drops_a_late_reply_without_retrying_on_replacement() {
        let features = vec![FEATURE_ROOM_ICONS_V1.into()];
        let (client, _events, mut peer) = mock_client_with_features(features.clone());
        let old = client.require_connection().unwrap();
        let mut update = Box::pin(client.room_update(RoomUpdateParams {
            room_id: ROOM_ID.into(),
            name: None,
            icon: Some(ddg_agents_proto::host::RoomIconPatch::Clear),
        }));
        let frame = tokio::select! {
            frame = read_frame(&mut peer) => frame,
            result = &mut update => panic!("replied before request: {result:?}"),
        };
        let request: Request = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(request.method, "host.room_update");
        // Queue the reply as the old reader would, then replace the connection before
        // the caller can observe it. The mock replacement reuses the same wire IDs.
        let id = request.id.as_u64().unwrap();
        let (reply, _) = old.pending.lock().unwrap().remove(&id).unwrap();
        reply
            .send(Response::ok(
                request.id,
                json!({
                    "room": {"id":ROOM_ID, "kind":"standard", "visibility":"visible", "auto_name":"folder", "tabs":[]},
                    "catalog_seq":7,
                }),
            ))
            .unwrap();
        client.clear_active();
        let mut replacement = install_mock_connection(&client, features);
        let error = update.await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::Unavailable);
        assert!(error.message.contains("connection changed"));

        let (ping, _) = tokio::join!(
            client.call_raw("ping", json!({})),
            rpc_reply(&mut replacement, "ping", json!({}), json!({"ok": true}))
        );
        ping.unwrap();
    }

    // UT-PRESET-03
    #[tokio::test]
    async fn preset_detection_negotiates_and_normalizes_on_the_wire() {
        use ddg_agents_proto::host::PresetDetectStatus::{Found, NotFound, Unknown};

        let (client, _events, mut peer) = mock_client();
        assert!(!client.supports_agent_presets());
        assert_eq!(
            client.detect_agent_presets().await.unwrap(),
            PresetDetectOutcome::Unsupported
        );
        // The next frame must be ping, not an unadvertised preset RPC.
        let (ping, _) = tokio::join!(
            client.call_raw("ping", json!({})),
            rpc_reply(&mut peer, "ping", json!({}), json!({"ok": true}))
        );
        ping.unwrap();
        client.close();
        assert!(matches!(
            client.detect_agent_presets().await,
            Err(PresetDetectError::Rpc(e)) if e.data.kind == ErrorKind::Unavailable
        ));

        let (client, _events, mut peer) =
            mock_client_with_features(vec![FEATURE_AGENT_PRESETS_V1.into()]);
        assert!(client.supports_agent_presets());
        let complete = json!([
            {"id":"claude-code","status":"unknown"}, {"id":"codex","status":"found"},
            {"id":"antigravity","status":"not_found"}, {"id":"pi","status":"found"},
            {"id":"opencode","status":"unknown"}
        ]);
        let partial = json!([
            {"id":"future-agent","status":"found"}, {"id":"codex","status":"not_found"}
        ]);
        for (items, expected) in [
            (complete, [Found, NotFound, Found, Unknown, Unknown]),
            (partial, [Unknown, Unknown, NotFound, Unknown, Unknown]),
        ] {
            let (result, _) = tokio::join!(
                client.detect_agent_presets(),
                rpc_reply(&mut peer, "host.agent_presets_detect", json!({}), json!({"items": items}))
            );
            let PresetDetectOutcome::Detected(items) = result.unwrap() else {
                panic!("advertised preset detection unsupported");
            };
            assert_eq!(
                items
                    .iter()
                    .map(|item| item.id.as_str())
                    .collect::<Vec<_>>(),
                ["pi", "antigravity", "codex", "opencode", "claude-code"]
            );
            assert_eq!(
                items.into_iter().map(|item| item.status).collect::<Vec<_>>(),
                expected
            );
        }
        for invalid in [
            json!([{"id":"pi","status":"found"},{"id":"pi","status":"unknown"}]),
            json!([{"id":"future","status":"found"},{"id":"future","status":"unknown"}]),
            json!(
                (0..33)
                    .map(|i| json!({"id": format!("future-{i}"), "status":"found"}))
                    .collect::<Vec<_>>()
            ),
            json!([{"id":"pi","status":"maybe"}]),
        ] {
            let (result, _) = tokio::join!(
                client.detect_agent_presets(),
                rpc_reply(&mut peer, "host.agent_presets_detect", json!({}), json!({"items": invalid}))
            );
            assert!(matches!(result, Err(PresetDetectError::Protocol(_))));
        }
    }

    #[tokio::test]
    async fn preset_detection_cleans_pending_on_cancel_timeout_and_reconnect() {
        let (client, _events, mut peer) =
            mock_client_with_features(vec![FEATURE_AGENT_PRESETS_V1.into()]);
        let conn = client.require_connection().unwrap();
        let mut timed = Box::pin(client.detect_agent_presets());
        tokio::select! {
            _ = read_frame(&mut peer) => {},
            result = &mut timed => panic!("replied before request: {result:?}"),
        }
        assert_eq!(conn.pending.lock().unwrap().len(), 1);
        drop(timed);
        assert!(conn.pending.lock().unwrap().is_empty());

        let (result, _) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), client.detect_agent_presets()),
            read_frame(&mut peer),
        );
        assert!(matches!(
            result.unwrap(),
            Err(PresetDetectError::Rpc(e)) if e.data.kind == ErrorKind::Unavailable
                && e.message.contains("timed out")
        ));
        assert!(conn.pending.lock().unwrap().is_empty());

        let mut detect = Box::pin(client.detect_agent_presets());
        tokio::select! {
            _ = read_frame(&mut peer) => {},
            result = &mut detect => panic!("replied before request: {result:?}"),
        }
        client.clear_active();
        let mut replacement = install_mock_connection(&client, vec![]);
        assert!(matches!(
            detect.await,
            Err(PresetDetectError::Rpc(e)) if e.data.kind == ErrorKind::Unavailable
        ));
        assert!(conn.pending.lock().unwrap().is_empty());
        let (ping, _) = tokio::join!(
            client.call_raw("ping", json!({})),
            rpc_reply(&mut replacement, "ping", json!({}), json!({"ok": true}))
        );
        ping.unwrap();
    }

    #[tokio::test]
    async fn create_name_is_only_sent_to_a_negotiated_peer() {
        for supported in [false, true] {
            let features = if supported {
                vec!["tab_create_name_v1".into()]
            } else {
                vec![]
            };
            let (client, _events, mut peer) = mock_client_with_features(features);
            let names = [Some("worker"), Some(""), None];
            let payloads = |name| {
                let mut tab = json!({"executor":{"kind":"default_shell"}, "cols":80, "rows":24});
                let mut session = json!({"session_token":"test-token"});
                if let Some(name) = name {
                    tab["name"] = json!(name);
                    session["name"] = json!(name);
                }
                (tab, session)
            };
            let serve = async {
                for name in names {
                    if name.is_some() && !supported {
                        continue;
                    }
                    let (tab, session) = payloads(name);
                    let runtime = json!({"state":"running", "pty_id":1, "pid":2});
                    rpc_reply(
                        &mut peer,
                        "host.tab_create",
                        tab,
                        json!({"tab":{"id":TAB_ID, "run_generation":1, "runtime":runtime}}),
                    )
                    .await;
                    rpc_reply(
                        &mut peer,
                        "host.session_create",
                        session,
                        json!({"session":{"session_id":TAB_ID, "room_id":ROOM_ID,
                            "room_kind":"standard", "visibility":"visible", "host_id":"peer",
                            "title":"", "run_generation":1, "runtime":runtime}}),
                    )
                    .await;
                }
                rpc_reply(
                    &mut peer,
                    "ping",
                    json!({}),
                    json!({"ok":true, "server_id":"peer", "boot_generation":1}),
                )
                .await;
            };
            let call = async {
                for name in names {
                    let (tab, session) = payloads(name);
                    let tab = client
                        .tab_create_with_agent(serde_json::from_value(tab).unwrap())
                        .await
                        .map(|result| result.tab.id);
                    let session = client
                        .session_create(serde_json::from_value(session).unwrap())
                        .await
                        .map(|result| result.session.session_id);
                    for result in [tab, session] {
                        if name.is_some() && !supported {
                            let err = result.unwrap_err();
                            assert_eq!(err.data.kind, ErrorKind::Unavailable);
                            assert_eq!(
                                err.data.code.as_deref(),
                                Some("TAB_CREATE_NAME_UNSUPPORTED")
                            );
                        } else {
                            assert_eq!(result.unwrap(), TAB_ID);
                        }
                    }
                }
                // Exact frame ordering through this ping also proves no extra requests were sent.
                client.ping().await.unwrap();
            };
            tokio::join!(serve, call);
        }
    }

    #[tokio::test]
    async fn create_cwd_defaults_are_optional_on_the_wire() {
        let (client, _events, mut peer) = mock_client_with_features(vec![]);
        for opt_in in [true, false] {
            let mut room = json!({"executor":{"kind":"default_shell"}, "cols":80, "rows":24});
            if opt_in {
                room["default_home_cwd"] = json!(true);
            }
            let mut tab = room.clone();
            if opt_in {
                tab["source_tab_id"] = json!(TAB_ID);
            }
            let serve = async {
                rpc_reply(&mut peer, "host.room_create", room.clone(), Value::Null).await;
                rpc_reply(&mut peer, "host.tab_create", tab.clone(), Value::Null).await;
            };
            let call = async {
                let _ = client
                    .room_create_with_agent(serde_json::from_value(room.clone()).unwrap())
                    .await;
                let _ = client
                    .tab_create_with_agent(serde_json::from_value(tab.clone()).unwrap())
                    .await;
            };
            tokio::join!(serve, call);
        }
    }

    #[tokio::test]
    async fn readonly_attach_succeeds_without_optional_fit() {
        let (client, _, mut peer) = mock_client();
        let (result, _) = tokio::join!(
            client.tab_attach_with_fit(TAB_ID.into(), false, 80, 24, 0, true),
            rpc_reply(&mut peer, "host.tab_attach",
                json!({"tab_id":TAB_ID,"want_control":false,"cols":80,"rows":24,"history_lines":0}),
                json!({"channel":3,"run_generation":8,"mode":"readonly","control_epoch":0,"cols":80,"rows":24,
                       "runtime":{"state":"running","pty_id":7,"pid":8}})),
        );
        let handle = result.unwrap();
        assert_eq!(handle.channel, 3);
        assert_eq!(handle.run_generation, 8);
    }

    #[tokio::test]
    async fn default_size_is_only_sent_to_a_negotiated_peer() {
        for supported in [false, true] {
            let features = if supported {
                vec![FEATURE_DEFAULT_SIZE_FIT_V1.into()]
            } else {
                vec![]
            };
            let (client, _events, mut peer) = mock_client_with_features(features);
            let room = json!({"executor":{"kind":"default_shell"}, "cols":80, "rows":24, "default_size":true});
            let tab = room.clone();
            let split = json!({"anchor_tab_id":TAB_ID, "axis":"horizontal", "request_id":null, "ratio_bp":null,
                "space_cwd":null, "title":null, "executor":{"kind":"default_shell"}, "cols":80, "rows":24, "default_size":true});
            let restart = json!({"tab_id":TAB_ID, "cols":80, "rows":24, "default_size":true});
            let attach = json!({"tab_id":TAB_ID, "cols":80, "rows":24, "want_control":false, "history_lines":0, "fit_initial_readonly":true});
            let serve = async {
                for (method, mut params) in [
                    ("host.room_create", room.clone()),
                    ("host.tab_create", tab.clone()),
                    ("host.tab_split", split.clone()),
                    ("host.tab_restart", restart),
                    ("host.tab_attach", attach),
                ] {
                    if !supported {
                        params.as_object_mut().unwrap().remove("default_size");
                        params
                            .as_object_mut()
                            .unwrap()
                            .remove("fit_initial_readonly");
                    }
                    rpc_reply(&mut peer, method, params, Value::Null).await;
                }
            };
            let call = async {
                let _ = client
                    .room_create_with_agent(serde_json::from_value(room.clone()).unwrap())
                    .await;
                let _ = client
                    .tab_create_with_agent(serde_json::from_value(tab.clone()).unwrap())
                    .await;
                let _ = client
                    .tab_split_with_agent(serde_json::from_value(split.clone()).unwrap())
                    .await;
                let _ = client
                    .tab_restart_with_default_size(TAB_ID.into(), 80, 24, true)
                    .await;
                let _ = client
                    .tab_attach_with_fit(TAB_ID.into(), false, 80, 24, 0, true)
                    .await;
            };
            tokio::join!(serve, call);
        }
    }

    #[tokio::test]
    async fn client_and_install_feature_gates_requests_on_the_wire() {
        let feature = "agent_activity_v1";
        for supported in [false, true] {
            let features = if supported {
                vec![feature.into()]
            } else {
                vec![]
            };
            let (client, _events, mut peer) = mock_client_with_features(features.clone());
            assert_eq!(client.supports_feature(feature), supported);
            assert!(!client.supports_feature("other"));
            assert!(
                matches!(client.state(), ConnectionState::Connected { features: got, .. } if got == features)
            );
            let mut room = json!({"agent_profile":"pi", "executor":{"kind":"default_shell"}, "cols":80, "rows":24});
            let mut tab = room.clone();
            tab["room_id"] = json!(ROOM_ID);
            let mut split = json!({"anchor_tab_id":TAB_ID, "axis":"horizontal", "request_id":null, "ratio_bp":null,
                "space_cwd":null, "title":null, "agent_profile":"pi", "executor":{"kind":"default_shell"}, "cols":80, "rows":24});
            if !supported {
                let results = [
                    client.room_create_with_agent(serde_json::from_value(room.clone()).unwrap()).await.unwrap_err(),
                    client.tab_create_with_agent(serde_json::from_value(tab.clone()).unwrap()).await.unwrap_err(),
                    client.tab_split_with_agent(serde_json::from_value(split.clone()).unwrap()).await.unwrap_err(),
                ];
                for error in results {
                    assert_eq!(error.data.kind, ErrorKind::Unavailable);
                    assert_eq!(error.data.code.as_deref(), Some("host_update_required"));
                }
                for params in [&mut room, &mut tab, &mut split] {
                    params.as_object_mut().unwrap().remove("agent_profile");
                }
            }
            let expected = [room.clone(), tab.clone(), split.clone()];
            let serve = async {
                for (method, params) in ["host.room_create", "host.tab_create", "host.tab_split"]
                    .into_iter()
                    .zip(expected)
                {
                    // Deliberately omit results: this fixture tests exact outgoing JSON.
                    rpc_reply(&mut peer, method, params, Value::Null).await;
                }
                if supported {
                    rpc_reply(
                        &mut peer,
                        "host.tab_mark_seen",
                        json!({"tab_id":TAB_ID,"run_generation":8,"seen_seq":3}),
                        json!({"tab_id":TAB_ID,"run_generation":8,"activity_seq":4,"seen_seq":3}),
                    )
                    .await;
                }
                rpc_reply(&mut peer, "ping", json!({}), json!({"ok":true})).await;
            };
            let call = async {
                let _ = client
                    .room_create_with_agent(serde_json::from_value(room).unwrap())
                    .await;
                let _ = client
                    .tab_create_with_agent(serde_json::from_value(tab).unwrap())
                    .await;
                let _ = client
                    .tab_split_with_agent(serde_json::from_value(split).unwrap())
                    .await;
                let seen = client.tab_mark_seen(TAB_ID.into(), 8, 3).await.unwrap();
                assert_eq!(seen.map(|s| s.seen_seq), supported.then_some(3));
                let _ = client.ping().await;
            };
            tokio::join!(serve, call);
        }
    }

    #[tokio::test]
    async fn client_and_install_catalog_activity_snapshot_precedes_stream_deltas() {
        let (client, mut events, mut peer) =
            mock_client_with_features(vec!["agent_activity_v1".into()]);
        let activity = json!({"tab_id":TAB_ID,"run_generation":8,"activity_seq":3,"seen_seq":2});
        let serve = async {
            rpc_reply(&mut peer, "host.catalog_subscribe", json!({}),
                json!({"catalog":Catalog::empty("peer"),"seq":1,"channel":5,"activities":[activity]})).await;
            notify(&mut peer, 0, "host.tab_seen_changed", activity.clone()).await;
            let mut delta = activity.clone();
            delta["room_id"] = json!(ROOM_ID);
            delta["activity_seq"] = json!(4);
            notify(&mut peer, 5, "host.tab_activity_changed", delta).await;
            notify(
                &mut peer,
                5,
                "host.tab_seen_changed",
                json!({"tab_id":TAB_ID,"run_generation":8,"activity_seq":4,"seen_seq":4}),
            )
            .await;
        };
        let check = async {
            let sub = client.catalog_subscribe().await.unwrap();
            assert_eq!(sub.activities.len(), 1);
            assert!(
                matches!(event(&mut events).await, HostEvent::CatalogSubscribed { activities, .. } if activities == sub.activities)
            );
            assert!(matches!(
                event(&mut events).await,
                HostEvent::TabActivityChanged {
                    activity_seq: 4,
                    ..
                }
            ));
            assert!(matches!(
                event(&mut events).await,
                HostEvent::TabSeenChanged { seen_seq: 4, .. }
            ));
        };
        tokio::join!(serve, check);
    }

    #[tokio::test]
    async fn catalog_reset_notice_and_live_host_notifications() {
        let (client, mut events, mut peer) = mock_client_with_options(vec![], true);
        let expected_catalog = Catalog::empty("peer");
        let expected_notice = ResetNotice {
            notice_id: "v1-reset".into(),
            backup_file: "catalog.json.v1.bak.1".into(),
        };
        let catalog = expected_catalog.clone();
        let notice = expected_notice.clone();
        let serve = tokio::spawn(async move {
            rpc_reply(
                &mut peer,
                "host.catalog_subscribe",
                json!({}),
                json!({"catalog": catalog, "seq": 1, "channel": 5, "reset_notice": notice}),
            )
            .await;
            notify(
                &mut peer,
                5,
                "host.catalog_changed",
                json!({"catalog": catalog, "seq": 2}),
            )
            .await;
            notify(&mut peer, 0, "host.external_input", json!({"session_id": TAB_ID, "pty_id": 7, "run_generation": 8, "byte_len": 47, "from_session_id": SENDER_ID, "from_host_id": "hub", "is_remote": true})).await;
            notify(&mut peer, 0, "host.session_exited", json!({"session_id": TAB_ID, "room_id": ROOM_ID, "run_generation": 8, "exit_code": 42})).await;
            let ack = read_frame(&mut peer).await;
            assert_eq!((ack.channel, ack.kind), (5, FrameKind::Credit));
            assert!(ddg_agents_proto::frame::decode_credit(&ack.payload).unwrap() > 0);
        });
        let mut sub = client.catalog_subscribe().await.unwrap();
        assert_eq!(sub.seq, 1);
        assert_eq!(sub.catalog, expected_catalog);
        assert_eq!(sub.reset_notice.as_ref(), Some(&expected_notice));
        let change = tokio::time::timeout(Duration::from_secs(2), sub.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(change.seq, 2);
        assert_eq!(change.catalog, expected_catalog);
        assert!(
            matches!(event(&mut events).await, HostEvent::CatalogSubscribed { seq: 1, reset_notice: Some(notice), .. } if notice == expected_notice)
        );
        assert!(matches!(
            event(&mut events).await,
            HostEvent::CatalogChanged { seq: 2, .. }
        ));
        assert!(
            matches!(event(&mut events).await, HostEvent::ExternalInput { session_id, pty_id: 7, run_generation: 8, byte_len: 47, from_session_id, from_host_id, is_remote: true } if session_id == TAB_ID && from_session_id == SENDER_ID && from_host_id == "hub")
        );
        assert!(
            matches!(event(&mut events).await, HostEvent::SessionExited { session_id, room_id, run_generation: 8, exit_code: Some(42) } if session_id == TAB_ID && room_id == ROOM_ID)
        );
        serve.await.unwrap();
    }

    #[tokio::test]
    async fn relay_bidirectional_ndjson_credit_and_replacement() {
        let (client, _events, mut peer) = mock_client();
        let request = RelayFrame::Request {
            envelope: ddg_agents_proto::host::RelayEnvelope {
                hop: 1,
                request_id: "r1".into(),
                method: "session_screen".into(),
                params: json!({}),
                from_host_id: "hub".into(),
            },
        };
        let reply = RelayFrame::Response {
            request_id: "r1".into(),
            result: json!("x".repeat(INITIAL_CREDIT)),
        };
        let (actual_request, actual_reply) = (request.clone(), reply.clone());
        let (start_receiving, receive_ready) = oneshot::channel();
        let serve = tokio::spawn(async move {
            rpc_reply(
                &mut peer,
                "host.relay_attach",
                json!({}),
                json!({"channel": 9}),
            )
            .await;
            let line = format!("{}\n", json!(actual_request));
            let (first, second) = line.as_bytes().split_at(10);
            for chunk in [first, second] {
                peer.write_all(&Frame::data(9, chunk.to_vec()).encode().unwrap())
                    .await
                    .unwrap();
            }
            let mut extra = [0];
            assert!(
                tokio::time::timeout(Duration::from_millis(30), peer.read_exact(&mut extra))
                    .await
                    .is_err()
            );
            start_receiving.send(()).unwrap();
            for chunk in [first, second] {
                assert_eq!(
                    read_frame(&mut peer).await,
                    Frame::credit(9, chunk.len() as u32)
                );
            }
            let mut sent = Vec::new();
            while sent.len() < INITIAL_CREDIT {
                let frame = read_frame(&mut peer).await;
                assert_eq!((frame.channel, frame.kind), (9, FrameKind::Data));
                sent.extend(frame.payload);
            }
            assert_eq!(sent.len(), INITIAL_CREDIT);
            let mut extra = [0];
            assert!(
                tokio::time::timeout(Duration::from_millis(30), peer.read_exact(&mut extra))
                    .await
                    .is_err()
            );
            peer.write_all(&Frame::credit(9, 4096).encode().unwrap())
                .await
                .unwrap();
            sent.extend(read_frame(&mut peer).await.payload);
            assert_eq!(sent.last(), Some(&b'\n'));
            assert_eq!(
                serde_json::from_slice::<RelayFrame>(&sent).unwrap(),
                actual_reply
            );
            peer.write_all(
                &Frame::close(9, serde_json::to_vec(&CloseReason::RelayReplaced).unwrap())
                    .encode()
                    .unwrap(),
            )
            .await
            .unwrap();
        });
        let mut relay = client.relay_attach().await.unwrap();
        assert_eq!(relay.channel(), 9);
        receive_ready.await.unwrap();
        assert_eq!(relay.recv().await.unwrap(), request);
        relay.send(&reply).unwrap();
        let close = tokio::time::timeout(Duration::from_secs(2), relay.recv())
            .await
            .unwrap();
        assert_eq!(close, Err(StreamError::Closed(CloseReason::RelayReplaced)));
        assert!(relay.send(&reply).is_err());
        serve.await.unwrap();
    }

    #[tokio::test]
    async fn ut06_plugin_subscription_discards_old_revisions_and_cache_across_reconnect() {
        let (client, mut events, mut peer) = mock_client_with_features(vec!["plugins_v1".into()]);
        async fn update(peer: &mut DuplexStream, channel: u32, rev: u64) {
            let payload = serde_json::to_vec(&PluginStreamEvent::Snapshot {
                plugins_rev: rev, plugins: vec![], badges: vec![],
            }).unwrap();
            peer.write_all(&Frame::data(channel, payload.clone()).encode().unwrap()).await.unwrap();
            assert_eq!(read_frame(peer).await, Frame::credit(channel, payload.len() as u32));
        }
        let (old, _) = tokio::join!(client.plugin_subscribe(), async {
            rpc_reply(&mut peer, "host.plugin_subscribe", json!({}),
                json!({"plugins_rev":80,"plugins":[],"badges":[],"channel":3})).await;
        });
        let mut old = old.unwrap();
        assert!(matches!(&*old.snapshot().unwrap(), PluginStreamEvent::Snapshot { plugins_rev: 80, .. }));
        update(&mut peer, 3, 82).await;
        update(&mut peer, 3, 81).await;
        assert!(matches!(&*old.recv().await.unwrap(), PluginStreamEvent::Snapshot { plugins_rev: 82, .. }));
        assert!(matches!(&*old.snapshot().unwrap(), PluginStreamEvent::Snapshot { plugins_rev: 82, .. }));
        assert!(events.try_recv().is_err(), "plugin events must not enter HostEvent");

        // Model the managed disconnect/reconnect path, reusing the channel ID
        // and accepting the new daemon's revision even though it starts lower.
        update(&mut peer, 3, 83).await;
        client.clear_active();
        assert!(old.snapshot().is_none());
        assert_eq!(old.recv().await, Err(StreamError::Disconnected));
        let mut peer = install_mock_connection(&client, vec!["plugins_v1".into()]);
        let (new, _) = tokio::join!(client.plugin_subscribe(), async {
            rpc_reply(&mut peer, "host.plugin_subscribe", json!({}),
                json!({"plugins_rev":1,"plugins":[],"badges":[],"channel":3})).await;
        });
        let mut new = new.unwrap();
        assert!(matches!(&*new.snapshot().unwrap(), PluginStreamEvent::Snapshot { plugins_rev: 1, .. }));
        drop(old);
        update(&mut peer, 3, 0).await;
        update(&mut peer, 3, 2).await;
        assert!(matches!(&*new.recv().await.unwrap(), PluginStreamEvent::Snapshot { plugins_rev: 2, .. }));
        drop(new);
        assert_eq!(read_frame(&mut peer).await, Frame::close(3, Vec::new()));
    }

    #[tokio::test]
    async fn msg_subscribe_reads_coalesced_records_and_detaches_on_drop() {
        let (client, _events, mut peer) = mock_client();
        let message = json!({
            "message_id": "msg_00000000000000000000000001",
            "to_session_id": TAB_ID, "from_session_id": SENDER_ID,
            "from_host_id": "peer", "is_remote": false, "kind": "message", "data_b64": "aGk=",
        });
        let messages = format!("{message}\n{message}\n");
        let (detached, wait_detached) = oneshot::channel();
        let peer_task = tokio::spawn(async move {
            rpc_reply(
                &mut peer,
                "host.msg_subscribe",
                json!({"session_token": "test-token"}),
                json!({"channel": 4}),
            )
            .await;
            let len = messages.len() as u32;
            peer.write_all(&Frame::data(4, messages.into_bytes()).encode().unwrap())
                .await
                .unwrap();
            assert_eq!(read_frame(&mut peer).await, Frame::credit(4, len));
            assert_eq!(read_frame(&mut peer).await, Frame::close(4, Vec::new()));
            detached.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), peer.read(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        });
        let mut inbox = client
            .msg_subscribe(MsgSubscribeParams {
                session_token: "test-token".into(),
            })
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.from_session_id, SENDER_ID);
        assert_eq!(inbox.recv().await.unwrap(), first);
        drop(inbox);
        wait_detached.await.unwrap();
        client.close();
        peer_task.await.unwrap();
    }

    #[test]
    fn drops_input_and_resize_when_disconnected() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let client = HostClient {
            profile: HostProfile::local_default(),
            active: Mutex::new(None),
            state: Mutex::new(ConnectionState::Reconnecting {
                attempt: 1,
                reason: "network down".into(),
            }),
            closed: AtomicBool::new(false),
            closed_signal: Notify::new(),
            deferred_tab_credit: false,
            event_tx: tx,
        };
        assert!(!client.is_connected());
        assert!(!client.send_input(1, b"rm -rf /\n"));
        assert!(!client.send_resize(1, 80, 24));
    }
}
