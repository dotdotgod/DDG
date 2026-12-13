//! Background Tokio bridge connecting GPUI (`Desktop`) to one or more
//! `ddg-agents-transport::HostClient` instances without ever blocking the UI thread.

use crate::agent_launcher::LaunchTarget;
use crate::config_watch::{ConfigReloadState, auto_seed_detected_presets, spawn_config_watcher};
use crate::ui_scale::UiPrefs;
use crate::worktrees::{WorktreeCommand, WorktreeConnection, WorktreeReply, WorktreeTicket};
use crate::plugin_overlay::{PluginCall, PluginReply};
use ddg_agents_proto::host::{FEATURE_AGENT_RESUME_V1, FEATURE_PLUGINS_V1, PluginStreamEvent};
use ddg_agents_proto::host::{
    RecoveryCancelParams, RecoveryCancelResult, RecoverySnapshotParams, RecoverySnapshotResult,
    RecoveryStartParams, RecoveryStartResult, ResumeHooksInstallParams, ResumeHooksInstallResult,
    ResumeHooksStatusParams, ResumeHooksStatusResult, ResumeHooksUninstallParams,
    ResumeHooksUninstallResult, ResumePolicyGetParams, ResumePolicyGetResult, ResumePolicySetParams,
    ResumePolicySetResult, TabResumeParams, TabResumeResult, TabSetResumeExcludedParams,
    TabSetResumeExcludedResult,
};
use ddg_agents_proto::host::{
    Catalog, CloseTargetRef, ExecutorSpec, FEATURE_AGENT_PRESETS_V1, HostHelloResult, PresetDetectStatus,
    ResetNotice, RoomCreateParams, RoomDeleteParams, RoomDeleteResult, RoomIconGetParams, RoomIconMeta, RoomId, RoomLayout,
    RoomNamePatch, RoomRecord, RoomUpdateParams, SessionMoveTarget, SplitAxis, TabActivity,
    TabCloseCascadeParams, TabCloseCascadeResult, TabCreateParams, TabId, TabRecord, TabSplitParams,
};
use ddg_agents_proto::rpc::ErrorKind;
use ddg_agents_proto::terminal::ControlMode;
use ddg_agents_proto::host::AttachmentStageBeginParams;
use ddg_agents_transport::client::{AttachmentStager, AttachmentStageError, StagedAttachmentBatch};
use ddg_attachment_validate::Snapshot;
use ddg_agents_transport::agent::{AgentsConfig, ResolvedAgent};
use ddg_agents_transport::programs::ProgramsConfig;
use ddg_agents_transport::{
    ConnectionState, DialErrorKind, HostClient, HostEvent, HostProfile, HostTransport, HostsConfig,
    InstallProgress, PresetDetectOutcome, TabStreamHandle, dial_and_handshake, discover_docker_containers,
    discover_ssh_config_hosts,
};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

// Keep only the newest complete snapshot while one wake-up is queued for the UI.
#[derive(Clone, Default)]
pub struct PluginSnapshotQueue(Arc<Mutex<Option<Arc<PluginStreamEvent>>>>);

impl PluginSnapshotQueue {
    fn publish(&self, next: Arc<PluginStreamEvent>) -> bool {
        self.0.lock().unwrap().replace(next).is_none()
    }

    pub fn take(&self) -> Option<Arc<PluginStreamEvent>> {
        self.0.lock().unwrap().take()
    }
}

// Type the operator commands and their replies together; no binding IDs cross this bridge.
macro_rules! recovery_calls {
    ($($variant:ident: $method:ident($params:ty) -> $result:ty),+ $(,)?) => {
        pub enum RecoveryCommand { $($variant($params)),+ }
        pub enum RecoveryReply { $($variant($result)),+ }
        impl RecoveryCommand {
            async fn call(self, client: &HostClient) -> Result<RecoveryReply, String> {
                match self {
                    $(Self::$variant(params) => client.$method(params).await.map(RecoveryReply::$variant)),+
                }.map_err(|e| e.message)
            }
        }
    };
}
recovery_calls! {
    Snapshot: recovery_snapshot(RecoverySnapshotParams) -> RecoverySnapshotResult,
    Start: recovery_start(RecoveryStartParams) -> RecoveryStartResult,
    Cancel: recovery_cancel(RecoveryCancelParams) -> RecoveryCancelResult,
    Resume: tab_resume(TabResumeParams) -> TabResumeResult,
    Exclude: tab_set_resume_excluded(TabSetResumeExcludedParams) -> TabSetResumeExcludedResult,
    Policy: resume_policy_get(ResumePolicyGetParams) -> ResumePolicyGetResult,
    SetPolicy: resume_policy_set(ResumePolicySetParams) -> ResumePolicySetResult,
    Hooks: resume_hooks_status(ResumeHooksStatusParams) -> ResumeHooksStatusResult,
    Install: resume_hooks_install(ResumeHooksInstallParams) -> ResumeHooksInstallResult,
    Uninstall: resume_hooks_uninstall(ResumeHooksUninstallParams) -> ResumeHooksUninstallResult,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryConnection {
    generation: u64,
    identity: PresetConnection,
}

impl RecoveryConnection {
    pub fn host_id(&self) -> &str { &self.identity.host_id }

    fn capture(client: &HostClient, generation: u64, epoch: &AtomicU64) -> Option<Self> {
        let identity = PresetConnection::capture(client, epoch)?;
        identity.resume_supported.then_some(Self { generation, identity })
    }
}

fn builtin_launch(profile: Option<&str>, executor: &ExecutorSpec) -> Option<&'static str> {
    let preset = ddg_agents_transport::presets::BUILTIN_AGENT_PRESETS.iter()
        .find(|p| Some(p.id) == profile)?;
    matches!(executor, ExecutorSpec::Command { argv, env } if argv == preset.argv && env.is_empty())
        .then_some(preset.id)
}

#[cfg(test)]
#[test]
fn launch_hook_only_matches_unmodified_builtin_commands() {
    let command = |args: &[&str]| ExecutorSpec::Command {
        argv: args.iter().map(|s| s.to_string()).collect(), env: Default::default(),
    };
    assert_eq!(builtin_launch(Some("pi"), &command(&["pi"])), Some("pi"));
    assert_eq!(builtin_launch(Some("pi"), &command(&["pi", "-p"])), None);
    assert_eq!(builtin_launch(Some("pi"), &command(&["other"])), None);
    assert_eq!(builtin_launch(Some("custom"), &command(&["pi"])), None);
    assert_eq!(builtin_launch(Some("opencode"), &command(&["opencode"])), Some("opencode"));
}

async fn ensure_launch_hook(client: &HostClient, provider: &str, live: impl Fn() -> bool) -> bool {
    use ddg_agents_proto::host::ResumeHookState;
    let Ok(status) = client.resume_hooks_status(ResumeHooksStatusParams {}).await else { return false; };
    if !live() { return false; }
    let Some(p) = status.providers.iter().find(|p| p.provider == provider) else { return false; };
    if p.state == ResumeHookState::Installed { return true; }
    if p.state != ResumeHookState::NotInstalled || !(p.approved || status.auto_link_future_detected) { return false; }
    client.resume_hooks_install(ResumeHooksInstallParams {
        providers: vec![provider.into()], grant_consent: false, auto_link_future_detected: None,
    }).await.is_ok_and(|result| result.providers.iter().any(|p| p.provider == provider && p.state == ResumeHookState::Installed))
}

pub enum BridgeEvent {
    Recovery(RecoveryConnection, u64, Result<RecoveryReply, String>),
    RecoveryPresets(RecoveryConnection, Vec<String>),
    StateChanged(ConnectionState),
    PluginSnapshot(PluginConnection, PluginSnapshotQueue),
    PluginStreamFailed(PluginConnection, String),
    PluginAdminResult(PluginConnection, Result<(), String>),
    PluginReply(PluginConnection, u64, Result<PluginReply, String>),
    AgentPresetsDetected {
        request_id: u64,
        connection: Option<PresetConnection>,
        result: Result<PresetDetectOutcome, String>,
    },
    VersionInfo(crate::update::VersionInfo),
    CatalogSubscribed {
        conn_id: u64,
        seq: u64,
        catalog: Catalog,
        reset_notice: Option<ResetNotice>,
        activities: Vec<TabActivity>,
    },
    CatalogUpdated {
        conn_id: u64,
        seq: u64,
        catalog: Catalog,
    },
    TabActivityChanged(TabActivity),
    TabSeenChanged {
        tab_id: TabId,
        run_generation: u64,
        seen_seq: u64,
        completed: bool,
    },
    TabControlChanged {
        tab_id: TabId,
        pty_id: u32,
        conn_id: u64,
        mode: ControlMode,
        control_epoch: Option<u64>,
    },
    TabClaimFinished {
        request: u64,
        tab_id: TabId,
        conn_id: u64,
        control_epoch: Result<u64, String>,
    },
    PeekReleased { request: u64, tab_id: TabId, conn_id: u64 },
    TabAttached {
        request: u64,
        handle: TabStreamHandle,
    },
    TabAttachFailed {
        request: u64,
        tab_id: TabId,
        run_generation: u64,
        message: String,
    },
    ExternalInput {
        session_id: TabId,
        run_generation: u64,
        from_host_id: String,
        is_remote: bool,
    },
    SessionExited {
        session_id: TabId,
        room_id: RoomId,
        run_generation: u64,
        exit_code: Option<i32>,
    },
    TabStream {
        tab_id: TabId,
        channel: u32,
        frame: TabFrame,
    },
    LayoutSaveFailed {
        room_id: RoomId,
        attempted: RoomLayout,
        connection: Option<PresetConnection>,
        message: String,
    },
    SelectRoomAndTab {
        room_id: RoomId,
        tab_id: TabId,
    },
    TabCloseFailed {
        tab_id: TabId,
        peek_request: Option<String>,
        message: String,
    },
    CloseCatalogRefreshed { request_id: String, conn_id: u64, seq: u64, catalog: Catalog },
    CloseCatalogRefreshFailed { request_id: String, conn_id: u64 },
    TabCloseCascadeFinished {
        request_id: String,
        parent_tab_id: TabId,
        peek: bool,
        outcome: TabCloseCascadeOutcome,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabCloseCascadeOutcome {
    Completed(TabCloseCascadeResult),
    Unsupported,
    Failed(TabCloseCascadeError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabCloseCascadeError {
    pub message: String,
    pub uncertain: bool,
}

impl TabCloseCascadeOutcome {
    fn from_rpc(result: Result<TabCloseCascadeResult, ddg_agents_proto::rpc::RpcError>) -> Self {
        use ddg_agents_transport::client::{CLOSE_REQUEST_NOT_SENT, is_unsupported_tab_close_cascade};

        match result {
            Ok(result) => Self::Completed(result),
            Err(error) if is_unsupported_tab_close_cascade(&error) => Self::Unsupported,
            Err(error) => {
                let uncertain = error.data.code.as_deref() != Some(CLOSE_REQUEST_NOT_SENT);
                let message = if uncertain {
                    format!("The end request was not confirmed: {}. Inspect current sessions before trying again.", error.message)
                } else {
                    error.message
                };
                Self::Failed(TabCloseCascadeError { message, uncertain })
            }
        }
    }
}

pub enum TabFrame {
    Data(TabData),
    Resize(u16, u16),
    Close(String),
}

pub struct TabData {
    bytes: Vec<u8>,
    _credit: Option<ddg_agents_transport::client::TabCredit>,
    #[cfg(test)]
    on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl std::ops::Deref for TabData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<Vec<u8>> for TabData {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            _credit: None,
            #[cfg(test)]
            on_drop: None,
        }
    }
}

#[cfg(test)]
impl TabData {
    pub(crate) fn with_test_credit(
        bytes: Vec<u8>,
        on_drop: impl FnOnce() + Send + Sync + 'static,
    ) -> Self {
        Self {
            bytes,
            _credit: None,
            on_drop: Some(Box::new(on_drop)),
        }
    }
}

#[cfg(test)]
impl Drop for TabData {
    fn drop(&mut self) {
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
    }
}

pub enum BridgeMessage {
    Host(String, Option<u64>, BridgeEvent),
    Worktree(WorktreeTicket, Result<WorktreeReply, ddg_agents_proto::rpc::RpcError>),
    UpdateResult {
        req_id: u64,
        machine_id: Option<String>,
        result: crate::update::UpdateResult,
    },
    RoomIcon(RoomRpcTarget, RoomRpcReply),
    TabRenamed {
        host_id: String,
        generation: u64,
        connection: PresetConnection,
        req_id: u64,
        tab: Box<TabRecord>,
    },
    TabRenameFailed {
        host_id: String,
        generation: u64,
        connection: PresetConnection,
        req_id: u64,
        message: String,
    },
    HostsConfigReloaded(HostsConfig),
    UiPrefsReloaded(UiPrefs),
    AgentsReloaded(Result<AgentsConfig, String>),
    ProgramsReloaded(Result<ProgramsConfig, String>),
    DiscoveredCandidates {
        ssh_hosts: Vec<String>,
        docker_containers: Vec<String>,
    },
    TestConnectionResult {
        req_id: u64,
        result: Result<String, (DialErrorKind, String)>,
    },
    InstallProgress {
        req_id: u64,
        machine_id: Option<String>,
        progress: InstallProgress,
    },
    InstallResult {
        req_id: u64,
        machine_id: Option<String>,
        result: Result<String, (DialErrorKind, String)>,
    },
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetConnection {
    host_id: String,
    conn_id: u64,
    boot_generation: u64,
    epoch: u64,
    supported: bool,
    resume_supported: bool,
}

impl PresetConnection {
    fn from_hello(hello: HostHelloResult, epoch: u64) -> Self {
        Self {
            host_id: hello.host_id,
            conn_id: hello.conn_id,
            boot_generation: hello.boot_generation,
            epoch,
            supported: hello.features.iter().any(|f| f == FEATURE_AGENT_PRESETS_V1),
            resume_supported: hello.features.iter().any(|f| f == FEATURE_AGENT_RESUME_V1),
        }
    }

    fn capture(client: &HostClient, epoch: &AtomicU64) -> Option<Self> {
        let before = epoch.load(Ordering::Acquire);
        let hello = client.hello()?;
        (epoch.load(Ordering::Acquire) == before).then(|| Self::from_hello(hello, before))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomConnection {
    identity: PresetConnection,
    generation: u64,
    pub supported: bool,
    pub delete_supported: bool,
}

impl RoomConnection {
    pub fn host_id(&self) -> &str {
        &self.identity.host_id
    }

    pub fn conn_id(&self) -> u64 {
        self.identity.conn_id
    }

    fn is_live(&self, client: &HostClient, epoch: &AtomicU64, generation: u64) -> bool {
        self.generation == generation
            && PresetConnection::capture(client, epoch).as_ref() == Some(&self.identity)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomRpcTarget {
    pub profile: String,
    pub connection: RoomConnection,
}

pub enum RoomRpcReply {
    Icon {
        req_id: u64,
        pixels: Result<image::RgbaImage, ()>,
    },
    Delete {
        room_id: RoomId,
        instance_id: u64,
        req_id: u64,
        result: Result<RoomDeleteResult, ddg_agents_proto::rpc::RpcError>,
    },
    Update {
        room_id: RoomId,
        instance_id: u64,
        req_id: u64,
        result: Result<Box<(RoomRecord, Option<u64>)>, &'static str>,
        uploaded: Option<(RoomIconMeta, Arc<gpui::RenderImage>)>,
        base_seq: Option<u64>,
    },
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginConnection {
    generation: u64,
    epoch: u64,
    pub host_id: String,
    boot: u64,
    conn_id: u64,
}

impl PluginConnection {
    fn from_hello(hello: HostHelloResult, generation: u64, epoch: u64) -> Option<Self> {
        hello.features.iter().any(|f| f == FEATURE_PLUGINS_V1).then_some(Self {
            generation, epoch, host_id: hello.host_id, conn_id: hello.conn_id,
            boot: hello.boot_generation,
        })
    }

    fn capture(client: &HostClient, generation: u64, epoch: &AtomicU64) -> Option<Self> {
        let before = epoch.load(Ordering::Acquire);
        let hello = client.hello()?;
        if before != epoch.load(Ordering::Acquire) {
            return None;
        }
        Self::from_hello(hello, generation, before)
    }

    fn is_live(&self, client: &HostClient, epoch: &AtomicU64) -> bool {
        Self::capture(client, self.generation, epoch).as_ref() == Some(self)
    }
}

struct PresetFlight {
    connection: PresetConnection,
    modal_request: Option<u64>,
    seed_paths: Option<(PathBuf, PathBuf)>,
    abort: AbortHandle,
}

struct ClientState {
    client: Arc<HostClient>,
    forward: AbortHandle,
    generation: u64,
    preset_flight: Arc<Mutex<Option<PresetFlight>>>,
    seeded_connection: Option<PresetConnection>,
    preset_epoch: Arc<AtomicU64>,
    catalog: Arc<Mutex<Option<(u64, Catalog)>>>,
    plugin_refresh: Arc<tokio::sync::Notify>,
}

fn invalidate_preset_flight(epoch: &AtomicU64, flight: &Mutex<Option<PresetFlight>>) {
    let mut flight = flight.lock().unwrap();
    // conn_id can repeat after a host-only restart while the terminal boot is unchanged.
    epoch.fetch_add(1, Ordering::Release);
    if let Some(old) = flight.take() {
        old.abort.abort();
    }
}

struct PluginSubscriptionTask(AbortHandle);

impl Drop for PluginSubscriptionTask {
    fn drop(&mut self) { self.0.abort(); }
}

impl ClientState {
    fn preset_connection(&self) -> Option<PresetConnection> {
        PresetConnection::capture(&self.client, &self.preset_epoch)
    }

    fn retire(&self) {
        invalidate_preset_flight(&self.preset_epoch, &self.preset_flight);
        self.forward.abort();
        self.client.close();
    }
}

fn on_connection(client: &HostClient, conn_id: u64) -> bool {
    matches!(client.state(), ConnectionState::Connected { conn_id: current, .. } if current == conn_id)
}

#[derive(Default)]
pub struct PeekClaim(Mutex<PeekClaimState>);

#[derive(Default)]
struct PeekClaimState {
    acquired: bool,
    finished: bool,
    closed: Option<(Option<u32>, bool)>,
    revoked: Option<u64>,
}

impl PeekClaim {
    // If the RPC is still in flight, its task owns cleanup so a late claim cannot leak.
    pub fn close(&self, channel: Option<u32>, release: bool) -> Option<bool> {
        let mut state = self.0.lock().unwrap();
        if state.finished {
            Some(release && state.acquired)
        } else {
            state.closed = Some((channel, release));
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn test_acquired() -> Arc<Self> {
        Arc::new(Self(Mutex::new(PeekClaimState {
            acquired: true, finished: true, closed: None, revoked: None,
        })))
    }

    #[cfg(test)]
    pub(crate) fn test_closed(&self) -> Option<(Option<u32>, bool)> {
        self.0.lock().unwrap().closed
    }

    pub fn relinquished(&self, revoked_epoch: u64) {
        let mut state = self.0.lock().unwrap();
        state.acquired = false;
        state.revoked = Some(revoked_epoch.max(state.revoked.unwrap_or(0)));
    }

    pub(crate) fn finish(&self, epoch: Option<u64>) -> (Option<(Option<u32>, bool)>, bool) {
        let mut state = self.0.lock().unwrap();
        state.finished = true;
        state.acquired = epoch.is_some_and(|epoch| state.revoked.is_none_or(|revoked| epoch > revoked));
        (state.closed, state.acquired)
    }
}

pub struct QueuedMessage {
    pub message: BridgeMessage,
    pub queued_at: Option<Instant>,
}

impl BridgeMessage {
    pub fn data_bytes(&self) -> usize {
        match self {
            Self::Host(
                _,
                _,
                BridgeEvent::TabStream {
                    frame: TabFrame::Data(data),
                    ..
                },
            ) => data.len(),
            _ => 0,
        }
    }
}

#[derive(Clone)]
struct BridgeSender(mpsc::UnboundedSender<QueuedMessage>);

impl BridgeSender {
    fn send(&self, message: BridgeMessage) -> Result<(), ()> {
        self.0
            .send(QueuedMessage {
                message,
                queued_at: crate::perf_enabled().then(Instant::now),
            })
            .map_err(|_| ())
    }

    fn deliver_room_catalog_refresh(
        &self,
        target: RoomRpcTarget,
        seq: u64,
        catalog: Catalog,
        channel: Option<u32>,
        detach: impl FnOnce(u32),
    ) {
        let _ = self.send(BridgeMessage::Host(
            target.profile,
            Some(target.connection.generation),
            BridgeEvent::CatalogUpdated { conn_id: target.connection.conn_id(), seq, catalog },
        ));
        if let Some(channel) = channel {
            detach(channel);
        }
    }

    fn stream_data(
        &self,
        host: &str,
        generation: u64,
        tab_id: TabId,
        channel: u32,
        bytes: Vec<u8>,
    ) -> Result<(), ()> {
        let send = |tab_id, data: Vec<u8>| {
            self.send(BridgeMessage::Host(
                host.to_owned(),
                Some(generation),
                BridgeEvent::TabStream {
                    tab_id,
                    channel,
                    frame: TabFrame::Data(data.into()),
                },
            ))
        };
        let chunk = ddg_agents_proto::frame::DATA_CHUNK;
        if bytes.len() <= chunk {
            return send(tab_id, bytes);
        }
        // Bound even a peer's oversized DATA event without moving Resize/Close ahead of it.
        for data in bytes.chunks(chunk) {
            send(tab_id.clone(), data.to_vec())?;
        }
        Ok(())
    }
}

pub struct BridgeInbox {
    rx: mpsc::UnboundedReceiver<QueuedMessage>,
    replay: VecDeque<QueuedMessage>,
}

impl BridgeInbox {
    pub async fn recv(&mut self) -> Option<QueuedMessage> {
        match self.replay.pop_front() {
            Some(item) => Some(item),
            None => self.rx.recv().await,
        }
    }

    pub fn try_recv(&mut self) -> Option<QueuedMessage> {
        self.replay.pop_front().or_else(|| self.rx.try_recv().ok())
    }

    pub fn len(&self) -> usize {
        self.replay.len() + self.rx.len()
    }

    pub fn replay(
        &mut self,
        host: &str,
        generation: Option<u64>,
        tab_id: &str,
        frames: Vec<(u32, TabFrame)>,
    ) {
        let queued_at = crate::perf_enabled().then(Instant::now);
        for (channel, frame) in frames.into_iter().rev() {
            self.replay.push_front(QueuedMessage {
                message: BridgeMessage::Host(
                    host.to_owned(),
                    generation,
                    BridgeEvent::TabStream {
                        tab_id: tab_id.to_owned(),
                        channel,
                        frame,
                    },
                ),
                queued_at,
            });
        }
    }
}

async fn resolve_cross_darwin_daemons(
    platform: ddg_agents_transport::RemotePlatform,
    step_index: u8,
    total_steps: Option<u8>,
    progress: Option<mpsc::UnboundedSender<InstallProgress>>,
) -> Result<ddg_agents_transport::VerifiedDaemonPair, ddg_agents_transport::DialError> {
    let rt = Handle::current();
    let (tx, rx) = oneshot::channel();
    // The updater's streaming futures are !Send. Drive them on the existing runtime without blocking its GUI bridge thread.
    std::thread::Builder::new()
        .name("ddg-verified-bootstrap".into())
        .spawn(move || {
            let result = rt.block_on(
                ddg_agents_update::bootstrap::resolve_verified_darwin_daemons_with_progress(
                    platform.slug(),
                    env!("CARGO_PKG_VERSION"),
                    step_index,
                    total_steps,
                    progress.as_ref(),
                ),
            );
            let _ = tx.send(result);
        })
        .map_err(|e| {
            ddg_agents_transport::DialError::new(DialErrorKind::Unavailable, e.to_string())
        })?;
    let pair = rx.await.map_err(|_| {
        ddg_agents_transport::DialError::new(DialErrorKind::Unavailable, "release verifier stopped")
    })??;
    Ok(ddg_agents_transport::VerifiedDaemonPair {
        host_bin: pair.host_bin,
        host_sha256: pair.host_sha256,
        terminal_server_bin: pair.terminal_server_bin,
        terminal_server_sha256: pair.terminal_server_sha256,
    })
}

pub struct HostBridge {
    rt: Handle,
    _shutdown: Option<oneshot::Sender<()>>,
    clients: HashMap<String, ClientState>,
    inbox: Option<BridgeInbox>,
    tx: BridgeSender,
    req_seq: AtomicU64,
    cascade_nonce: Option<u128>,
    #[cfg(test)]
    pub(crate) test_rename: Option<TestRename>,
    #[cfg(test)]
    pub(crate) test_worktrees: Option<TestWorktrees>,
    #[cfg(test)]
    pub(crate) test_room_icons: Option<TestRoomIcons>,
    #[cfg(test)]
    pub(crate) test_terminal_requests: Option<std::cell::RefCell<Vec<TestTerminalRequest>>>,
    #[cfg(test)]
    pub(crate) test_attach_requests: Option<std::cell::RefCell<Vec<TestTerminalRequest>>>,
    #[cfg(test)]
    pub(crate) test_plugins: Option<TestPlugins>,
    #[cfg(test)]
    pub(crate) test_recovery: Option<TestRecovery>,
}

#[cfg(test)]
pub(crate) struct TestRecovery {
    pub conn: RecoveryConnection,
    pub requests: std::cell::RefCell<Vec<(u64, RecoveryCommand)>>,
}

#[cfg(test)]
impl RecoveryConnection {
    pub(crate) fn fixture() -> Self {
        Self { generation: 1, identity: PresetConnection {
            host_id: "test-local".into(), conn_id: 1, boot_generation: 1,
            epoch: 1, supported: true, resume_supported: true,
        } }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestPlugins {
    pub connection: Option<PluginConnection>,
    pub requests: std::cell::RefCell<Vec<(u64, PluginCall)>>,
}

#[cfg(test)]
impl PluginConnection {
    pub(crate) fn fixture(epoch: u64) -> Self {
        let hello = serde_json::from_value(serde_json::json!({
            "protocol_version": 1, "host_id": "test-local", "conn_id": 7, "boot_generation": 3,
            "features": [FEATURE_PLUGINS_V1],
        })).unwrap();
        Self::from_hello(hello, 1, epoch).unwrap()
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TestTerminalRequest {
    Attach(String, TabId, (u16, u16), bool, bool),
    Claim(String, TabId, bool),
    Release(String, TabId),
    Resize(String, u32, u16, u16),
    Data(String, u32, Vec<u8>),
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestRename {
    pub generation: u64,
    pub requests: std::cell::RefCell<Vec<(u64, ddg_agents_proto::host::TabRenameParams)>>,
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestRoomIcons {
    pub connections: HashMap<String, RoomConnection>,
    pub updates: std::cell::RefCell<Vec<(RoomRpcTarget, u64, u64, RoomUpdateParams)>>,
    pub gets: std::cell::RefCell<Vec<(RoomRpcTarget, u64, RoomIconGetParams)>>,
    pub deletes: std::cell::RefCell<Vec<(RoomRpcTarget, u64, u64, RoomDeleteParams)>>,
}

#[cfg(test)]
impl TestRoomIcons {
    pub fn connection(host_id: &str, epoch: u64, supported: bool) -> RoomConnection {
        RoomConnection {
            identity: PresetConnection { host_id: host_id.into(), epoch, conn_id: 1, boot_generation: 1, supported: false, resume_supported: false },
            generation: 1,
            supported,
            delete_supported: false,
        }
    }
}

#[cfg(test)]
impl TestRename {
    pub fn connection(&self) -> PresetConnection {
        PresetConnection {
            host_id: "local".into(),
            conn_id: 1,
            boot_generation: 1,
            epoch: self.generation,
            supported: false,
            resume_supported: false,
        }
    }
}

#[cfg(test)]
type TestLayoutRequest = (String, RoomId, Option<u64>, RoomLayout);

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestWorktrees {
    pub generation: u64,
    pub requests: std::cell::RefCell<Vec<(WorktreeTicket, WorktreeCommand)>>,
    pub layouts: std::cell::RefCell<Vec<TestLayoutRequest>>,
}

impl HostBridge {
    pub fn new(profiles: &[HostProfile]) -> Self {
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        std::thread::Builder::new()
            .name("ddg-host-bridge".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build tokio runtime for host bridge");
                let _ = handle_tx.send(rt.handle().clone());
                rt.block_on(async move {
                    let _ = stop_rx.await;
                });
            })
            .expect("spawn host bridge thread");
        let rt = handle_rx.recv().expect("receive tokio handle");
        let (tx, rx) = mpsc::unbounded_channel();
        let mut bridge = Self {
            rt,
            _shutdown: Some(stop_tx),
            clients: HashMap::new(),
            inbox: Some(BridgeInbox {
                rx,
                replay: VecDeque::new(),
            }),
            tx: BridgeSender(tx),
            req_seq: AtomicU64::new(1),
            cascade_nonce: {
                let mut nonce = [0; 16];
                ddg_agents_proto::id::fill_csprng(&mut nonce).ok().map(|_| u128::from_be_bytes(nonce))
            },
            #[cfg(test)]
            test_rename: None,
            #[cfg(test)]
            test_worktrees: None,
            #[cfg(test)]
            test_room_icons: None,
            #[cfg(test)]
            test_terminal_requests: None,
            #[cfg(test)]
            test_attach_requests: None,
            #[cfg(test)]
            test_plugins: None,
            #[cfg(test)]
            test_recovery: None,
        };
        for profile in profiles {
            bridge.add_or_update_machine(profile.clone());
        }
        bridge
    }

    pub fn start_config_watcher(
        &self,
        hosts_path: Option<PathBuf>,
        initial_hosts: HostsConfig,
        ui_prefs_path: Option<PathBuf>,
        initial_ui: UiPrefs,
    ) {
        // The watcher has a plain message channel; route its events through the same UI inbox.
        let (config_tx, mut config_rx) = mpsc::unbounded_channel();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            while let Some(message) = config_rx.recv().await {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        spawn_config_watcher(
            &self.rt,
            ConfigReloadState {
                hosts_path,
                last_hosts: initial_hosts,
                ui_prefs_path,
                last_ui: initial_ui,
                agents_path: AgentsConfig::default_path().ok(),
                programs_path: ProgramsConfig::default_path().ok(),
            },
            config_tx,
        );
    }

    fn spawn_client(
        rt: &Handle,
        profile: HostProfile,
        generation: u64,
        out_tx: BridgeSender,
        mesh: Option<ddg_agents_transport::mesh::OperatorDial>,
    ) -> ClientState {
        let host_id = profile.id.clone();
        let _guard = rt.enter();
        let (client, mut ev_rx) = match mesh {
            Some(dial) => HostClient::start_managed_mesh(profile, dial),
            None => HostClient::start_managed_with_deferred_tab_credit(profile, "ddg-native"),
        };
        let preset_flight = Arc::new(Mutex::new(None));
        let preset_epoch = Arc::new(AtomicU64::new(0));
        let flight = preset_flight.clone();
        let epoch = preset_epoch.clone();
        let catalog = Arc::new(Mutex::new(None));
        let latest = catalog.clone();
        let plugin_client = Arc::downgrade(&client);
        let plugin_refresh = Arc::new(tokio::sync::Notify::new());
        let refresh = plugin_refresh.clone();
        let forward = rt.spawn(async move {
            let mut plugins: Option<PluginSubscriptionTask> = None;
            let mut event_conn = None;
            while let Some(ev) = ev_rx.recv().await {
                let mapped = match ev {
                    HostEvent::StateChanged(state) => {
                        event_conn = match &state {
                            ConnectionState::Connected { conn_id, .. } => Some(*conn_id),
                            _ => None,
                        };
                        drop(plugins.take());
                        if !matches!(state, ConnectionState::Connected { .. }) {
                            invalidate_preset_flight(&epoch, &flight);
                        } else if let Some(client) = plugin_client.upgrade()
                            && let Some(connection) = PluginConnection::capture(&client, generation, &epoch)
                            && matches!(&state, ConnectionState::Connected { host_id, conn_id, .. }
                                if *host_id == connection.host_id && *conn_id == connection.conn_id)
                        {
                            let out = out_tx.clone();
                            let host = host_id.clone();
                            let epoch = epoch.clone();
                            let refresh = refresh.clone();
                            let task = tokio::spawn(async move {
                                let send = |event| out.send(BridgeMessage::Host(host.clone(), Some(generation), event));
                                let queue = PluginSnapshotQueue::default();
                                while connection.is_live(&client, &epoch) {
                                    let failure = match client.plugin_subscribe().await {
                                        Ok(mut sub) => {
                                            let mut snapshot = sub.snapshot();
                                            loop {
                                                if !connection.is_live(&client, &epoch) {
                                                    return;
                                                }
                                                let Some(current) = snapshot.take() else {
                                                    break "Plugin snapshot stream disconnected".to_owned();
                                                };
                                                if queue.publish(current)
                                                    && send(BridgeEvent::PluginSnapshot(connection.clone(), queue.clone())).is_err()
                                                {
                                                    return;
                                                }
                                                snapshot = tokio::select! {
                                                    next = sub.recv() => next.ok(),
                                                    _ = refresh.notified() => sub.snapshot(),
                                                };
                                            }
                                        }
                                        Err(error) => error.message,
                                    };
                                    if !connection.is_live(&client, &epoch)
                                        || send(BridgeEvent::PluginStreamFailed(connection.clone(), failure)).is_err()
                                    { return; }
                                    // Only try a replacement after the old stream has closed
                                    // and the operator explicitly asks to refresh.
                                    refresh.notified().await;
                                }
                            });
                            plugins = Some(PluginSubscriptionTask(task.abort_handle()));
                        }
                        BridgeEvent::StateChanged(state)
                    }
                    HostEvent::VersionInfo {
                        app_version,
                        platform,
                        terminal_server_version,
                        #[cfg(target_os = "macos")]
                        holder_protocol_version,
                        #[cfg(target_os = "macos")]
                        active_pty_count,
                        rollback_version,
                        ..
                    } => BridgeEvent::VersionInfo(crate::update::VersionInfo {
                        app_version,
                        platform,
                        terminal_server_version,
                        #[cfg(target_os = "macos")]
                        holder_protocol_version,
                        #[cfg(target_os = "macos")]
                        active_pty_count,
                        rollback_version,
                    }),
                    HostEvent::CatalogSubscribed {
                        seq,
                        catalog,
                        reset_notice,
                        activities,
                    } => {
                        let Some(conn_id) = event_conn else { continue };
                        BridgeEvent::CatalogSubscribed { conn_id, seq, catalog, reset_notice, activities }
                    }
                    HostEvent::TabActivityChanged {
                        tab_id,
                        run_generation,
                        agent_status,
                        foreground,
                        activity_seq,
                        seen_seq,
                        ..
                    } => BridgeEvent::TabActivityChanged(TabActivity {
                        tab_id,
                        run_generation,
                        agent_status,
                        foreground,
                        activity_seq,
                        seen_seq,
                    }),
                    HostEvent::TabSeenChanged {
                        tab_id,
                        run_generation,
                        seen_seq,
                        ..
                    } => BridgeEvent::TabSeenChanged {
                        tab_id,
                        run_generation,
                        seen_seq,
                        completed: false,
                    },
                    HostEvent::CatalogChanged { seq, catalog } => {
                        let Some(conn_id) = event_conn else { continue };
                        BridgeEvent::CatalogUpdated { conn_id, seq, catalog }
                    }
                    HostEvent::TabControlChanged { tab_id, mode, pty_id, control_epoch } => {
                        let Some(conn_id) = event_conn else { continue };
                        BridgeEvent::TabControlChanged {
                            tab_id, pty_id, conn_id, mode,
                            control_epoch: (control_epoch != 0).then_some(control_epoch),
                        }
                    }
                    HostEvent::ExternalInput {
                        session_id,
                        run_generation,
                        from_host_id,
                        is_remote,
                        ..
                    } => BridgeEvent::ExternalInput {
                        session_id,
                        run_generation,
                        from_host_id,
                        is_remote,
                    },
                    HostEvent::SessionExited {
                        session_id,
                        room_id,
                        run_generation,
                        exit_code,
                    } => BridgeEvent::SessionExited {
                        session_id,
                        room_id,
                        run_generation,
                        exit_code,
                    },
                    HostEvent::StreamData {
                        tab_id,
                        channel,
                        bytes,
                    } => {
                        if out_tx
                            .stream_data(&host_id, generation, tab_id, channel, bytes)
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    HostEvent::DeferredStreamData {
                        tab_id,
                        channel,
                        bytes,
                        credit,
                    } => BridgeEvent::TabStream {
                        tab_id,
                        channel,
                        frame: TabFrame::Data(TabData {
                            bytes,
                            _credit: Some(credit),
                            #[cfg(test)]
                            on_drop: None,
                        }),
                    },
                    HostEvent::StreamResize {
                        tab_id,
                        channel,
                        cols,
                        rows,
                    } => BridgeEvent::TabStream {
                        tab_id,
                        channel,
                        frame: TabFrame::Resize(cols, rows),
                    },
                    HostEvent::StreamClose {
                        tab_id,
                        channel,
                        reason,
                    } => BridgeEvent::TabStream {
                        tab_id,
                        channel,
                        frame: TabFrame::Close(reason),
                    },
                };
                match &mapped {
                    BridgeEvent::StateChanged(state) if !matches!(state, ConnectionState::Connected { .. }) => {
                        *latest.lock().unwrap() = None;
                    }
                    BridgeEvent::CatalogSubscribed { seq, catalog, .. }
                    | BridgeEvent::CatalogUpdated { seq, catalog, .. } => {
                        *latest.lock().unwrap() = Some((*seq, catalog.clone()));
                    }
                    _ => {}
                }
                if out_tx
                    .send(BridgeMessage::Host(
                        host_id.clone(),
                        Some(generation),
                        mapped,
                    ))
                    .is_err()
                {
                    break;
                }
            }
        });
        ClientState {
            client,
            forward: forward.abort_handle(),
            generation,
            preset_flight,
            seeded_connection: None,
            preset_epoch,
            catalog,
            plugin_refresh,
        }
    }

    pub fn take_inbox(&mut self) -> BridgeInbox {
        self.inbox.take().expect("one UI consumer")
    }

    #[cfg(test)]
    pub(crate) fn enqueue_test(&self, message: BridgeMessage) {
        self.tx.send(message).unwrap();
    }

    pub fn is_current(&self, message: &BridgeMessage) -> bool {
        // The retired client may already have queued events when the config changes.
        match message {
            BridgeMessage::Host(
                id,
                generation,
                BridgeEvent::AgentPresetsDetected { connection, .. },
            ) => {
                *generation == self.generation(id)
                    && *connection == self.preset_connection(id)
            }
            BridgeMessage::Host(id, generation, BridgeEvent::LayoutSaveFailed { connection, .. }) => {
                *generation == self.generation(id) && *connection == self.preset_connection(id)
            }
            BridgeMessage::Host(
                id, generation,
                BridgeEvent::PluginSnapshot(connection, _)
                | BridgeEvent::PluginStreamFailed(connection, _)
                | BridgeEvent::PluginAdminResult(connection, _)
                | BridgeEvent::PluginReply(connection, ..),
            ) => *generation == self.generation(id)
                && self.plugin_connection(id).as_ref() == Some(connection),
            BridgeMessage::Host(id, generation, BridgeEvent::Recovery(connection, ..) | BridgeEvent::RecoveryPresets(connection, ..)) =>
                *generation == self.generation(id) && self.recovery_connection(id).as_ref() == Some(connection),
            BridgeMessage::Host(id, generation, _) => *generation == self.generation(id),
            BridgeMessage::RoomIcon(target, _) => {
                self.room_connection(&target.profile).as_ref() == Some(&target.connection)
            }
            BridgeMessage::TabRenamed { host_id, generation, connection, .. }
            | BridgeMessage::TabRenameFailed { host_id, generation, connection, .. } => {
                #[cfg(test)]
                if let Some(test) = &self.test_rename {
                    return host_id == "local" && *generation == test.generation && *connection == test.connection();
                }
                Some(*generation) == self.generation(host_id)
                    && Some(connection) == self.preset_connection(host_id).as_ref()
            }
            _ => true,
        }
    }

    pub fn recovery_connection(&self, host: &str) -> Option<RecoveryConnection> {
        #[cfg(test)]
        if let Some(test) = &self.test_recovery { return (host == "local").then(|| test.conn.clone()); }
        let state = self.clients.get(host)?;
        RecoveryConnection::capture(&state.client, state.generation, &state.preset_epoch)
    }

    pub fn recovery(&self, host: &str, connection: &RecoveryConnection, command: RecoveryCommand) -> Option<u64> {
        if self.recovery_connection(host).as_ref() != Some(connection) { return None; }
        let request = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(test) = &self.test_recovery { test.requests.borrow_mut().push((request, command)); return Some(request); }
        let state = self.clients.get(host)?;
        let client = state.client.clone();
        let epoch = state.preset_epoch.clone();
        let generation = state.generation;
        let connection = connection.clone();
        let host = host.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            // Reconnect and the first RPC poll run on the same current-thread runtime.
            let live = || RecoveryConnection::capture(&client, generation, &epoch).as_ref() == Some(&connection);
            if !live() { return; }
            let reply = command.call(&client).await;
            if live() {
                let _ = tx.send(BridgeMessage::Host(host, Some(generation), BridgeEvent::Recovery(connection, request, reply)));
            }
        });
        Some(request)
    }

    pub fn worktree_connection(&self, machine: &str) -> Option<WorktreeConnection> {
        #[cfg(test)]
        if let Some(test) = &self.test_worktrees {
            let generation = test.generation;
            return Some(WorktreeConnection(generation, PresetConnection {
                host_id: machine.into(),
                conn_id: generation,
                boot_generation: 1,
                epoch: generation,
                supported: false,
                resume_supported: false,
            }));
        }
        let state = self.clients.get(machine)?;
        Some(WorktreeConnection(state.generation, state.preset_connection()?))
    }

    pub fn request_worktree(&self, ticket: WorktreeTicket, mut command: WorktreeCommand) {
        #[cfg(test)]
        if let Some(test) = &self.test_worktrees {
            test.requests.borrow_mut().push((ticket, command));
            return;
        }
        let Some(state) = self.clients.get(&ticket.key.host_id) else {
            return;
        };
        let client = state.client.clone();
        let epoch = state.preset_epoch.clone();
        let tx = self.tx.clone();
        if let WorktreeCommand::Tab(params) = &mut command {
            params.request_id = Some(self.next_req_id("scoped-tab"));
        }
        if let WorktreeCommand::Split(params) = &mut command {
            params.request_id = Some(self.next_req_id("scoped-split"));
        }
        self.rt.spawn(async move {
            if PresetConnection::capture(&client, &epoch).as_ref() != Some(&ticket.connection.1) {
                return;
            }
            let provider = match &command {
                WorktreeCommand::Tab(p) => builtin_launch(p.agent_profile.as_deref(), &p.executor),
                WorktreeCommand::Split(p) => builtin_launch(p.agent_profile.as_deref(), &p.executor),
                _ => None,
            };
            if let Some(provider) = provider.filter(|_| ticket.connection.1.resume_supported) {
                let live = || PresetConnection::capture(&client, &epoch).as_ref() == Some(&ticket.connection.1);
                let installed = ensure_launch_hook(&client, provider, live).await;
                if !live() { return; }
                if !installed { let _ = tx.send(BridgeMessage::Error("Launching without conversation linking. Review Recovery settings to enable or retry linking.".into())); }
            }
            let result = match command {
                WorktreeCommand::List(params) => client.worktree_list(params).await.map(WorktreeReply::List),
                WorktreeCommand::Create(params) => client.worktree_create(params).await.map(WorktreeReply::Created),
                WorktreeCommand::Remove(params) => client.worktree_remove(params).await.map(WorktreeReply::Removed),
                WorktreeCommand::Tab(params) => client.tab_create_with_agent(params).await.map(|r| WorktreeReply::Tab(r.tab.id)),
                WorktreeCommand::Split(params) => client.tab_split_with_agent(params).await.map(|r| WorktreeReply::Tab(r.tab.id)),
            };
            let _ = tx.send(BridgeMessage::Worktree(ticket, result));
        });
    }

    pub fn plugin_connection(&self, host: &str) -> Option<PluginConnection> {
        #[cfg(test)]
        if host == "local" && let Some(test) = &self.test_plugins {
            return test.connection.clone();
        }
        let state = self.clients.get(host)?;
        PluginConnection::capture(&state.client, state.generation, &state.preset_epoch)
    }

    pub fn plugin_refresh(&self, host: &str, connection: PluginConnection) {
        if let Some(state) = self.clients.get(host)
            && state.generation == connection.generation
            && connection.is_live(&state.client, &state.preset_epoch)
        {
            state.plugin_refresh.notify_one();
        }
    }

    pub fn cloud_runtime(&self) -> Handle { self.rt.clone() }

    pub async fn cloud_admin_local(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        use ddg_agents_proto::rpc::{Request, Response, JSONRPC_VERSION};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let path = ddg_agents_os::paths::run_dir().map_err(|_| "Cannot locate local DDG host")?.join("host-admin.sock");
        tokio::time::timeout(std::time::Duration::from_secs(if method == "mesh.enable" { 150 } else { 35 }), async {
            let stream = ddg_agents_os::ipc::connect_async(&path).await.map_err(|_| "Start the local ddg-host to manage registration")?;
            let mut stream = BufReader::new(stream);
            let mut bytes = serde_json::to_vec(&Request::new(1, method, params)).map_err(|_| "Invalid Cloud request")?;
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.map_err(|_| "Could not send Cloud request")?;
            let invalid = "Invalid local Cloud response";
            let mut line = String::new();
            stream.take(16 * 1024).read_line(&mut line).await.map_err(|_| invalid)?;
            let r: Response = serde_json::from_str(&line).map_err(|_| invalid)?;
            if !line.ends_with('\n') || r.id != 1 || r.jsonrpc != JSONRPC_VERSION { return Err(invalid.into()); }
            if let Some(e) = r.error { return Err(e.message); }
            r.result.ok_or_else(|| invalid.into())
        }).await.map_err(|_| "Local Cloud request timed out")?
    }

    pub fn plugin_admin(&self, host: &str, connection: PluginConnection, name: String, revoke: bool) {
        let Some(state) = self.clients.get(host).filter(|state| state.generation == connection.generation) else { return };
        let HostTransport::Local { sock_path } = &state.client.profile().transport else { return };
        let sock_path = sock_path.clone();
        let (client, epoch, tx, host) = (state.client.clone(), state.preset_epoch.clone(), self.tx.clone(), host.to_owned());
        self.rt.spawn_blocking(move || {
            let live = || connection.is_live(&client, &epoch);
            if !live() { return; }
            let result = plugin_admin_local(sock_path, &connection.host_id, &name, revoke, &live);
            if live() {
                let _ = tx.send(BridgeMessage::Host(host, Some(connection.generation), BridgeEvent::PluginAdminResult(connection, result)));
            }
        });
    }

    pub fn plugin_call(&self, host: &str, connection: PluginConnection, call: PluginCall) -> Option<u64> {
        #[cfg(test)]
        if host == "local" && let Some(test) = &self.test_plugins {
            if test.connection.as_ref() != Some(&connection) {
                return None;
            }
            let id = self.req_seq.fetch_add(1, Ordering::Relaxed);
            test.requests.borrow_mut().push((id, call));
            return Some(id);
        }
        let state = self.clients.get(host)?;
        if state.generation != connection.generation {
            return None;
        }
        let client = state.client.clone();
        let epoch = state.preset_epoch.clone();
        let id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let host = host.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            // Managed reconnect also runs on this single-thread runtime. Each
            // initial RPC poll captures the active Arc before yielding.
            let live = || connection.is_live(&client, &epoch);
            if !live() {
                return;
            }
            let reply = match call {
                PluginCall::Action { params, view, expected_view } => {
                    if view.load(Ordering::Acquire) != expected_view {
                        return;
                    }
                    client.plugin_action_run(params).await.map(PluginReply::Action)
                }
                PluginCall::Terminate(params) => client.plugin_overlay_close(params).await.map(|_| PluginReply::Terminated),
                PluginCall::Promote(params) => client
                    .plugin_overlay_promote(params)
                    .await
                    .map(|result| PluginReply::Promoted(Box::new(result))),
                PluginCall::Attach { tab, grid: (cols, rows) } =>
                    client.tab_attach_with_fit(tab, false, cols, rows, 2000, false).await.map(PluginReply::Attached),
                PluginCall::Claim { tab, claim } => {
                    let result = client.tab_claim_control(tab.clone(), true).await;
                    if !live() {
                        return;
                    }
                    let (closed, acquired) = claim.finish(result.as_ref().ok().map(|reply| reply.control_epoch));
                    if let Some((channel, release)) = closed {
                        if release && acquired {
                            let _ = client.tab_release_control(tab).await;
                        }
                        if let Some(channel) = channel && live() {
                            client.detach_channel(channel);
                        }
                        Ok(PluginReply::Detached)
                    } else {
                        result.map(|reply| PluginReply::Claimed(reply.control_epoch))
                    }
                }
                PluginCall::Detach { tab, channel, release } => {
                    if release {
                        let _ = client.tab_release_control(tab).await;
                    }
                    if !live() { return; }
                    if let Some(channel) = channel {
                        client.detach_channel(channel);
                    }
                    Ok(PluginReply::Detached)
                }
                PluginCall::Input(channel, bytes) => {
                    client.send_input(channel, &bytes);
                    return;
                }
                PluginCall::Resize(channel, cols, rows) => {
                    client.send_resize(channel, cols, rows);
                    return;
                }
            }.map_err(|e| e.message);
            if live() {
                let channel = match &reply {
                    Ok(PluginReply::Attached(handle)) => Some(handle.channel),
                    _ => None,
                };
                if tx.send(BridgeMessage::Host(host, Some(connection.generation),
                    BridgeEvent::PluginReply(connection.clone(), id, reply))).is_err()
                    && let Some(channel) = channel
                {
                    client.detach_channel(channel);
                }
            }
        });
        Some(id)
    }

    pub fn preset_connection(&self, host_id: &str) -> Option<PresetConnection> {
        self.clients.get(host_id).and_then(ClientState::preset_connection)
    }

    pub fn add_or_update_machine(&mut self, profile: HostProfile) {
        self.add_machine_with_scope(profile, None);
    }

    pub fn add_machine_with_scope(&mut self, profile: HostProfile, mesh: Option<ddg_agents_transport::mesh::OperatorDial>) {
        self.remove_machine(&profile.id);
        let id = profile.id.clone();
        let generation = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let client = Self::spawn_client(&self.rt, profile, generation, self.tx.clone(), mesh);
        self.clients.insert(id, client);
    }

    pub fn remove_machine(&mut self, host_id: &str) {
        if let Some(state) = self.clients.remove(host_id) {
            state.retire();
        }
    }

    pub fn detect_agent_presets(&self, host_id: &str) -> u64 {
        let request_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(state) = self.clients.get(host_id)
            && let Some(connection) = state.preset_connection()
        {
            self.probe_presets(state, connection, Some(request_id), None);
        } else {
            let _ = self.tx.send(BridgeMessage::Host(
                host_id.into(),
                self.generation(host_id),
                BridgeEvent::AgentPresetsDetected {
                    request_id,
                    connection: None,
                    result: Err("Not connected to this machine".into()),
                },
            ));
        }
        request_id
    }

    pub fn start_preset_seed(&mut self, host_id: &str, ui_path: PathBuf, agents_path: PathBuf) {
        let Some(state) = self.clients.get_mut(host_id) else {
            return;
        };
        let local = matches!(state.client.profile().transport, HostTransport::Local { .. });
        let Some(connection) = state.preset_connection() else {
            return;
        };
        if !connection.supported || (!local && !connection.resume_supported) || state.seeded_connection.as_ref() == Some(&connection) {
            return;
        }
        state.seeded_connection = Some(connection.clone());
        self.probe_presets(
            &self.clients[host_id],
            connection,
            None,
            local.then_some((ui_path, agents_path)),
        );
    }

    fn probe_presets(
        &self,
        state: &ClientState,
        connection: PresetConnection,
        modal_request: Option<u64>,
        seed_paths: Option<(PathBuf, PathBuf)>,
    ) {
        let mut pending = state.preset_flight.lock().unwrap();
        if state.preset_epoch.load(Ordering::Acquire) != connection.epoch {
            return;
        }
        if let Some(flight) = pending
            .as_mut()
            .filter(|flight| flight.connection == connection)
        {
            if modal_request.is_some() {
                flight.modal_request = modal_request;
            }
            if seed_paths.is_some() {
                flight.seed_paths = seed_paths;
            }
            return;
        }
        if let Some(flight) = pending.take() {
            flight.abort.abort();
        }
        let client = state.client.clone();
        let host_id = client.profile().id.clone();
        let generation = state.generation;
        let epoch = state.preset_epoch.clone();
        let flight_slot = state.preset_flight.clone();
        let snapshot = connection.clone();
        let tx = self.tx.clone();
        let task = self.rt.spawn(async move {
            let current = || PresetConnection::capture(&client, &epoch).as_ref() == Some(&snapshot);
            // Managed reconnect and the first RPC poll run on this same current-thread runtime.
            let result = if current() {
                Some(
                    client
                        .detect_agent_presets()
                        .await
                        .map_err(|err| err.to_string()),
                )
            } else {
                None
            };
            let Some(flight) = flight_slot
                .lock()
                .unwrap()
                .take_if(|flight| flight.connection == snapshot)
            else {
                return;
            };
            let Some(result) = result.filter(|_| current()) else {
                return;
            };
            if let Ok(PresetDetectOutcome::Detected(items)) = &result {
                let found: Vec<_> = items
                    .iter()
                    .filter(|item| item.status == PresetDetectStatus::Found)
                    .map(|item| item.id.clone())
                    .collect();
                if let Some(connection) = RecoveryConnection::capture(&client, generation, &epoch) {
                    let _ = tx.send(BridgeMessage::Host(host_id.clone(), Some(generation), BridgeEvent::RecoveryPresets(connection, found.clone())));
                }
                if let Some((ui_path, agents_path)) = flight.seed_paths && !found.is_empty() && current() {
                    tokio::task::spawn_blocking(move || {
                        if PresetConnection::capture(&client, &epoch).as_ref() == Some(&snapshot)
                            && let Err(err) =
                                auto_seed_detected_presets(&ui_path, &agents_path, &found)
                        {
                            eprintln!("Skipping automatic agent preset registration: {err}");
                        }
                    });
                }
            }
            if let Some(request_id) = flight.modal_request {
                let _ = tx.send(BridgeMessage::Host(
                    host_id,
                    Some(generation),
                    BridgeEvent::AgentPresetsDetected {
                        request_id,
                        connection: Some(flight.connection),
                        result,
                    },
                ));
            }
        });
        *pending = Some(PresetFlight {
            connection,
            modal_request,
            seed_paths,
            abort: task.abort_handle(),
        });
    }

    pub fn discover_candidates(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let ssh_hosts = discover_ssh_config_hosts();
            let docker_containers = discover_docker_containers();
            let _ = tx.send(BridgeMessage::DiscoveredCandidates {
                ssh_hosts,
                docker_containers,
            });
        });
    }

    pub fn run_update<F: std::future::Future<Output = crate::update::UpdateResult>>(
        &self,
        machine_id: Option<String>,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> u64 {
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let tx = self.tx.clone();
        let rt = self.rt.clone();
        self.rt.spawn_blocking(move || {
            let result = rt.block_on(work());
            let _ = tx.send(BridgeMessage::UpdateResult {
                req_id,
                machine_id,
                result,
            });
        });
        req_id
    }

    pub fn test_connection(&self, profile: HostProfile) -> u64 {
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = match dial_and_handshake(&profile, "ddg-native-test").await {
                Ok(t) => Ok(t.hello.host_id),
                Err(err) => Err((err.kind, err.message)),
            };
            let _ = tx.send(BridgeMessage::TestConnectionResult { req_id, result });
        });
        req_id
    }

    pub fn install_remote_host(&self, profile: HostProfile, machine_id: Option<String>) -> u64 {
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
            let forward_progress = async {
                while let Some(mut progress) = progress_rx.recv().await {
                    while let Ok(next) = progress_rx.try_recv() {
                        progress = next;
                    }
                    if tx.send(BridgeMessage::InstallProgress {
                        req_id,
                        machine_id: machine_id.clone(),
                        progress,
                    }).is_err() {
                        break;
                    }
                }
            };
            let (result, ()) = tokio::join!(
                ddg_agents_transport::install_remote_host_with_progress(
                    &profile,
                    Some(progress_tx),
                    resolve_cross_darwin_daemons,
                ),
                forward_progress,
            );
            let result = result
                .map(|info| info.host_id)
                .map_err(|err| (err.kind, err.message));
            let _ = tx.send(BridgeMessage::InstallResult {
                req_id,
                machine_id,
                result,
            });
        });
        req_id
    }

    pub(super) fn next_req_id(&self, prefix: &str) -> String {
        let n = self.req_seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{n}", std::process::id())
    }

    fn client(&self, host_id: &str) -> Option<Arc<HostClient>> {
        self.clients.get(host_id).map(|state| state.client.clone())
    }

    pub(super) fn generation(&self, host_id: &str) -> Option<u64> {
        self.clients.get(host_id).map(|state| state.generation)
    }

    pub fn create_room(&self, host_id: &str, cols: u16, rows: u16) {
        let Some(client) = self.client(host_id) else {
            return;
        };
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        let req_id = self.next_req_id("room-create");
        self.rt.spawn(async move {
            match client
                .room_create_with_agent(RoomCreateParams {
                    default_home_cwd: true,
                    default_size: false,
                    agent_profile: None,
                    request_id: Some(req_id),
                    name: None,
                    space_cwd: None,
                    executor: ExecutorSpec::DefaultShell,
                    cols,
                    rows,
                })
                .await
            {
                Ok(res) => {
                    if let Some(tab) = res.room.tabs.first() {
                        let _ = tx.send(BridgeMessage::Host(
                            host_id,
                            generation,
                            BridgeEvent::SelectRoomAndTab {
                                room_id: res.room.id,
                                tab_id: tab.id.clone(),
                            },
                        ));
                    }
                }
                Err(e) => {
                    let _ = tx.send(BridgeMessage::Error(format!("Failed to create room: {}", e.message)));
                }
            }
        });
    }

    pub fn launch_agent(
        &self,
        host: &str,
        target: LaunchTarget,
        profile: String,
        resolved: ResolvedAgent,
        (cols, rows): (u16, u16),
    ) {
        let Some(state) = self.clients.get(host) else { return; };
        let client = state.client.clone();
        let epoch = state.preset_epoch.clone();
        let conn = state.preset_connection();
        let generation = Some(state.generation);
        let host = host.to_owned();
        let tx = self.tx.clone();
        let request_id = Some(self.next_req_id("agent-launch"));
        let agent_profile = Some(profile);
        let ResolvedAgent {
            executor,
            cwd: space_cwd,
        } = resolved;
        self.rt.spawn(async move {
            let live = || conn.is_some() && PresetConnection::capture(&client, &epoch) == conn;
            if !live() { return; }
            if let Some(provider) = builtin_launch(agent_profile.as_deref(), &executor)
                .filter(|_| conn.as_ref().is_some_and(|c| c.resume_supported)) {
                let installed = ensure_launch_hook(&client, provider, live).await;
                if !live() { return; }
                if !installed { let _ = tx.send(BridgeMessage::Error("Launching without conversation linking. Review Recovery settings to enable or retry linking.".into())); }
            }
            let result = match target {
                LaunchTarget::Room => client
                    .room_create_with_agent(RoomCreateParams {
                        default_home_cwd: false,
                        default_size: false,
                        agent_profile,
                        request_id,
                        name: None,
                        space_cwd,
                        executor,
                        cols,
                        rows,
                    })
                    .await
                    .map(|res| {
                        res.room
                            .tabs
                            .first()
                            .map(|tab| (res.room.id.clone(), tab.id.clone()))
                    }),
                LaunchTarget::Split(anchor_tab_id) => client
                    .tab_split_with_agent(TabSplitParams {
                        default_size: false,
                        agent_profile,
                        request_id,
                        anchor_tab_id,
                        axis: SplitAxis::Horizontal,
                        ratio_bp: None,
                        space_cwd,
                        title: None,
                        executor,
                        cols,
                        rows,
                    })
                    .await
                    .map(|res| Some((res.room.id, res.tab.id))),
                target => {
                    let room_id = match target {
                        LaunchTarget::Tab(id) => Some(id),
                        _ => None,
                    };
                    let background = room_id.is_none();
                    client
                        .tab_create_with_agent(TabCreateParams {
                            worktree_scope: None,
                            default_home_cwd: false,
                            source_tab_id: None,
                            default_size: false,
                            agent_profile,
                            request_id,
                            room_id: room_id.clone(),
                            background,
                            space_cwd,
                            name: None,
                            title: None,
                            executor,
                            cols,
                            rows,
                        })
                        .await
                        .map(|res| room_id.map(|id| (id, res.tab.id)))
                }
            };
            match result {
                Ok(Some((room_id, tab_id))) => {
                    let _ = tx.send(BridgeMessage::Host(
                        host,
                        generation,
                        BridgeEvent::SelectRoomAndTab { room_id, tab_id },
                    ));
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = tx.send(BridgeMessage::Error("Failed to launch agent".into()));
                }
            }
        });
    }

    pub fn mark_seen(&self, host: &str, tab_id: TabId, run_generation: u64, seq: u64) {
        let Some(client) = self.client(host) else {
            return;
        };
        let generation = self.generation(host);
        let host = host.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let seen_seq = client
                .tab_mark_seen(tab_id.clone(), run_generation, seq)
                .await
                .ok()
                .flatten()
                .map_or(0, |result| result.seen_seq);
            let _ = tx.send(BridgeMessage::Host(
                host,
                generation,
                BridgeEvent::TabSeenChanged {
                    tab_id,
                    run_generation,
                    seen_seq,
                    completed: true,
                },
            ));
        });
    }

    pub fn claim_peek(&self, host: &str, tab_id: TabId, conn_id: u64) -> Option<(u64, Arc<PeekClaim>)> {
        let request = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(requests) = &self.test_terminal_requests {
            requests.borrow_mut().push(TestTerminalRequest::Claim(host.into(), tab_id, true));
            return Some((request, PeekClaim::test_acquired()));
        }
        let client = self.client(host)?;
        let generation = self.generation(host);
        let host = host.to_owned();
        let tx = self.tx.clone();
        let claim = Arc::new(PeekClaim::default());
        let task = claim.clone();
        self.rt.spawn(async move {
            if !on_connection(&client, conn_id) { return; }
            let control_epoch = client.tab_claim_control(tab_id.clone(), true).await
                .map(|reply| reply.control_epoch).map_err(|error| error.message);
            if !on_connection(&client, conn_id) { return; }
            let (closed, acquired) = task.finish(control_epoch.as_ref().ok().copied());
            let event = if let Some((channel, release)) = closed {
                if acquired && release {
                    let _ = client.tab_release_control(tab_id.clone()).await;
                }
                if !on_connection(&client, conn_id) { return; }
                if let Some(channel) = channel { client.detach_channel(channel); }
                BridgeEvent::PeekReleased { request, tab_id, conn_id }
            } else {
                BridgeEvent::TabClaimFinished { request, tab_id, conn_id, control_epoch }
            };
            let _ = tx.send(BridgeMessage::Host(host, generation, event));
        });
        Some((request, claim))
    }

    pub fn close_peek(&self, host: &str, tab_id: TabId, channel: Option<u32>, release: bool, conn_id: u64) -> Option<u64> {
        let request = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(requests) = &self.test_terminal_requests {
            if release { requests.borrow_mut().push(TestTerminalRequest::Release(host.into(), tab_id)); }
            return Some(request);
        }
        let client = self.client(host)?;
        let generation = self.generation(host);
        let host = host.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if !on_connection(&client, conn_id) { return; }
            if release { let _ = client.tab_release_control(tab_id.clone()).await; }
            if !on_connection(&client, conn_id) { return; }
            if let Some(channel) = channel { client.detach_channel(channel); }
            let _ = tx.send(BridgeMessage::Host(host, generation,
                BridgeEvent::PeekReleased { request, tab_id, conn_id }));
        });
        Some(request)
    }

    pub fn move_tab(&self, host: &str, tab: TabId, target: SessionMoveTarget) {
        let Some(client) = self.client(host) else {
            return;
        };
        let generation = self.generation(host);
        let host = host.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let message = match client.tab_move(tab.clone(), target).await {
                Ok(res) => BridgeMessage::Host(
                    host,
                    generation,
                    BridgeEvent::SelectRoomAndTab {
                        room_id: res.session.room_id,
                        tab_id: tab,
                    },
                ),
                Err(_) => BridgeMessage::Error("Failed to move background session".into()),
            };
            let _ = tx.send(message);
        });
    }

    pub fn room_connection(&self, profile: &str) -> Option<RoomConnection> {
        #[cfg(test)]
        if let Some(test) = &self.test_room_icons {
            return test.connections.get(profile).cloned();
        }
        let state = self.clients.get(profile)?;
        let identity = state.preset_connection()?;
        let supported = state.client.supports_room_icons();
        let delete_supported = state.client.supports_room_delete();
        (state.preset_connection().as_ref() == Some(&identity)).then_some(RoomConnection {
            identity,
            generation: state.generation,
            supported,
            delete_supported,
        })
    }

    pub fn get_room_icon(&self, target: RoomRpcTarget, room_id: RoomId, meta: RoomIconMeta) -> Option<u64> {
        if self.room_connection(&target.profile).as_ref() != Some(&target.connection) { return None; }
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let params = RoomIconGetParams { room_id, sha256: meta.sha256.clone() };
        #[cfg(test)]
        if let Some(test) = &self.test_room_icons {
            test.gets.borrow_mut().push((target, req_id, params));
            return Some(req_id);
        }
        let state = self.clients.get(&target.profile)?;
        let (client, epoch, generation, tx) = (state.client.clone(), state.preset_epoch.clone(), state.generation, self.tx.clone());
        self.rt.spawn(async move {
            // The identity check and first RPC poll share the managed client's current-thread runtime.
            let pixels = if target.connection.is_live(&client, &epoch, generation) {
                match client.room_icon_get(params).await {
                    Ok(result) => tokio::task::spawn_blocking(move || crate::room_icon::verify_download(&meta, result).map_err(|_| ())).await.unwrap_or(Err(())),
                    Err(_) => Err(()),
                }
            } else {
                Err(())
            };
            let _ = tx.send(BridgeMessage::RoomIcon(target, RoomRpcReply::Icon { req_id, pixels }));
        });
        Some(req_id)
    }

    pub fn delete_room(
        &self,
        target: RoomRpcTarget,
        instance_id: u64,
        room_id: RoomId,
        expected_tab_ids: Vec<TabId>,
    ) -> Option<u64> {
        if !target.connection.delete_supported
            || self.room_connection(&target.profile).as_ref() != Some(&target.connection)
        {
            return None;
        }
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let params = RoomDeleteParams {
            host_id: target.connection.host_id().to_owned(),
            room_id: room_id.clone(),
            expected_tab_ids,
            request_id: format!("room-delete-{:032x}-{req_id}", self.cascade_nonce?),
        };
        #[cfg(test)]
        if let Some(test) = &self.test_room_icons {
            test.deletes.borrow_mut().push((target, instance_id, req_id, params));
            return Some(req_id);
        }
        let state = self.clients.get(&target.profile)?;
        let (client, epoch, generation, tx) = (state.client.clone(), state.preset_epoch.clone(), state.generation, self.tx.clone());
        self.rt.spawn(async move {
            if !target.connection.is_live(&client, &epoch, generation) {
                return;
            }
            let conn_id = target.connection.conn_id();
            let result = client.room_delete_on_conn(conn_id, params).await;
            let uncertain = result.as_ref().is_err_and(|err| {
                matches!(err.data.kind, ErrorKind::Unavailable | ErrorKind::Internal)
                    && !matches!(err.data.code.as_deref(), Some(ddg_agents_transport::client::CLOSE_REQUEST_NOT_SENT | "host_update_required"))
            });
            let _ = tx.send(BridgeMessage::RoomIcon(target.clone(), RoomRpcReply::Delete {
                room_id, instance_id, req_id, result,
            }));
            if uncertain && target.connection.is_live(&client, &epoch, generation)
                && let Ok(snapshot) = client.close_reconciliation_catalog(target.connection.host_id(), conn_id).await
                && target.connection.is_live(&client, &epoch, generation)
            {
                tx.deliver_room_catalog_refresh(target, snapshot.seq, snapshot.catalog, None, |_| {});
            }
        });
        Some(req_id)
    }

    pub fn update_room(
        &self,
        target: RoomRpcTarget,
        instance_id: u64,
        params: RoomUpdateParams,
        uploaded: Option<(RoomIconMeta, Arc<gpui::RenderImage>)>,
        base_seq: Option<u64>,
    ) -> Option<u64> {
        if self.room_connection(&target.profile).as_ref() != Some(&target.connection) { return None; }
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(test) = &self.test_room_icons {
            test.updates.borrow_mut().push((target, instance_id, req_id, params));
            return Some(req_id);
        }
        let state = self.clients.get(&target.profile)?;
        let (client, epoch, generation, tx) = (state.client.clone(), state.preset_epoch.clone(), state.generation, self.tx.clone());
        self.rt.spawn(async move {
            if !target.connection.is_live(&client, &epoch, generation) {
                return;
            }
            let room_id = params.room_id.clone();
            let result = if target.connection.supported {
                client.room_update(params).await.map(|res| (res.room, Some(res.catalog_seq)))
            } else if let Some(RoomNamePatch::Set { name }) = params.name {
                client.room_rename(params.room_id, name).await.map(|res| (res.room, None))
            } else {
                return;
            };
            let uncertain = result.as_ref().is_err_and(|err| err.data.kind == ErrorKind::Unavailable && err.data.code.as_deref() != Some("room_icon_busy"));
            let result = result.map(Box::new).map_err(|err| match (err.data.kind, err.data.code.as_deref()) {
                (_, Some("room_icon_quota_exceeded")) => "Host room icon storage is full.",
                (_, Some("room_icon_busy")) => "The host is busy. Try again.",
                (ErrorKind::NotFound, _) => "The room is no longer available.",
                _ if uncertain => "No confirmation from the host. Check the room state before retrying.",
                _ => "The host did not save the room update.",
            });
            let _ = tx.send(BridgeMessage::RoomIcon(target.clone(), RoomRpcReply::Update {
                room_id, instance_id, req_id, result, uploaded, base_seq,
            }));
            if uncertain && target.connection.is_live(&client, &epoch, generation)
                && let Ok(subscription) = client.catalog_subscribe().await
                && target.connection.is_live(&client, &epoch, generation)
            {
                // No await between the live check, snapshot delivery, and cleanup on this runtime.
                tx.deliver_room_catalog_refresh(
                    target, subscription.seq, subscription.catalog, subscription.channel,
                    |channel| client.detach_channel(channel),
                );
            }
        });
        Some(req_id)
    }

    pub fn rename_tab(&self, host_id: &str, tab_id: TabId, name: Option<String>) -> Option<u64> {
        #[cfg(test)]
        if let Some(test) = &self.test_rename {
            assert_eq!(host_id, "local");
            let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
            test.requests.borrow_mut().push((req_id, ddg_agents_proto::host::TabRenameParams { tab_id, name }));
            return Some(req_id);
        }
        let client = self.client(host_id)?;
        if !matches!(client.state(), ConnectionState::Connected { .. }) {
            return None;
        }
        let generation = self.generation(host_id)?;
        let connection = self.preset_connection(host_id)?;
        let epoch = self.clients.get(host_id)?.preset_epoch.clone();
        let req_id = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if PresetConnection::capture(&client, &epoch).as_ref() != Some(&connection) {
                return;
            }
            let message = match client.tab_rename(tab_id, name).await {
                Ok(result) => BridgeMessage::TabRenamed {
                    host_id,
                    generation,
                    connection,
                    req_id,
                    tab: Box::new(result.tab),
                },
                Err(e) => BridgeMessage::TabRenameFailed {
                    host_id,
                    generation,
                    connection,
                    req_id,
                    message: format!("Failed to rename tab: {}", e.message),
                },
            };
            let _ = tx.send(message);
        });
        Some(req_id)
    }

    pub fn create_tab(
        &self,
        host_id: &str,
        room_id: RoomId,
        source_tab_id: Option<TabId>,
        cols: u16,
        rows: u16,
    ) {
        let Some(client) = self.client(host_id) else {
            return;
        };
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        let req_id = self.next_req_id("tab-create");
        self.rt.spawn(async move {
            match client
                .tab_create_with_agent(TabCreateParams {
                    worktree_scope: None,
                    default_home_cwd: true,
                    source_tab_id,
                    default_size: false,
                    agent_profile: None,
                    request_id: Some(req_id),
                    room_id: Some(room_id.clone()),
                    background: false,
                    space_cwd: None,
                    name: None,
                    title: None,
                    executor: ExecutorSpec::DefaultShell,
                    cols,
                    rows,
                })
                .await
            {
                Ok(res) => {
                    let _ = tx.send(BridgeMessage::Host(
                        host_id,
                        generation,
                        BridgeEvent::SelectRoomAndTab {
                            room_id,
                            tab_id: res.tab.id,
                        },
                    ));
                }
                Err(e) => {
                    let _ = tx.send(BridgeMessage::Error(format!("Failed to create tab: {}", e.message)));
                }
            }
        });
    }

    pub fn split_tab(
        &self,
        host_id: &str,
        anchor_tab_id: TabId,
        axis: SplitAxis,
        cols: u16,
        rows: u16,
    ) {
        let Some(client) = self.client(host_id) else {
            return;
        };
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        let req_id = self.next_req_id("tab-split");
        self.rt.spawn(async move {
            let message = match client
                .tab_split(TabSplitParams {
                    default_size: false,
                    agent_profile: None,
                    request_id: Some(req_id),
                    anchor_tab_id,
                    axis,
                    ratio_bp: None,
                    space_cwd: None,
                    title: None,
                    executor: ExecutorSpec::DefaultShell,
                    cols,
                    rows,
                })
                .await
            {
                Ok(res) => BridgeMessage::Host(
                    host_id,
                    generation,
                    BridgeEvent::SelectRoomAndTab {
                        room_id: res.room.id,
                        tab_id: res.tab.id,
                    },
                ),
                Err(e) if e.data.kind == ErrorKind::NotFound && e.data.code.is_none() => {
                    BridgeMessage::Error(
                        "Failed to split pane: remote host upgrade required (ddg machine install)"
                            .into(),
                    )
                }
                Err(e) => BridgeMessage::Error(format!("Failed to split pane: {}", e.message)),
            };
            let _ = tx.send(message);
        });
    }

    pub fn set_room_layout(&self, host_id: &str, room_id: RoomId, seq: Option<u64>, layout: RoomLayout) {
        #[cfg(test)]
        if let Some(test) = &self.test_worktrees {
            test.layouts.borrow_mut().push((host_id.into(), room_id, seq, layout));
            return;
        }
        let state = self.clients.get(host_id);
        let client = state.map(|state| (state.client.clone(), state.catalog.clone(),
            state.preset_connection(), state.preset_epoch.clone()));
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let connection = client.as_ref().and_then(|(_, _, connection, _)| connection.clone());
            let error = match client {
                Some((client, latest, _, epoch)) => {
                    let current = latest.lock().unwrap().as_ref().is_some_and(|(latest_seq, catalog)| {
                        seq == Some(*latest_seq) && catalog.rooms.iter().find(|room| room.id == room_id)
                            .is_some_and(|room| crate::worktrees::layout_matches_tabs(&layout, &room.tabs))
                    });
                    if current && connection.is_some() && connection == PresetConnection::capture(&client, &epoch) {
                        client.room_set_layout(room_id.clone(), Some(layout.clone())).await.err().map(|e| e.message)
                    } else {
                        Some("Room changed before the layout could be saved.".into())
                    }
                }
                None => Some("No machine connection.".into()),
            };
            if let Some(error) = error {
                let _ = tx.send(BridgeMessage::Host(
                    host_id,
                    generation,
                    BridgeEvent::LayoutSaveFailed {
                        room_id,
                        attempted: layout,
                        connection,
                        message: error,
                    },
                ));
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn attach_tab(
        &self,
        host_id: &str,
        conn_id: Option<u64>,
        _room_id: RoomId,
        tab_id: TabId,
        run_generation: u64,
        (cols, rows): (u16, u16),
        want_control: bool,
        fit_initial_readonly: bool,
    ) -> u64 {
        let request = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(requests) = &self.test_attach_requests {
            requests.borrow_mut().push(TestTerminalRequest::Attach(
                host_id.into(),
                tab_id,
                (cols, rows),
                want_control,
                fit_initial_readonly,
            ));
            return request;
        }
        let client = self.client(host_id);
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = match client {
                Some(ref client) if conn_id.is_some_and(|id| on_connection(client, id)) => client
                    .tab_attach_with_fit(
                        tab_id.clone(),
                        want_control,
                        cols,
                        rows,
                        2000,
                        fit_initial_readonly,
                    )
                    .await
                    .map_err(|e| format!("Failed to attach tab: {}", e.message)),
                _ => Err("No machine connection.".into()),
            };
            if client.as_ref().is_some_and(|client| !conn_id.is_some_and(|id| on_connection(client, id))) { return; }
            let event = match result {
                Ok(handle) => BridgeEvent::TabAttached { request, handle },
                Err(message) => BridgeEvent::TabAttachFailed {
                    request,
                    tab_id,
                    run_generation,
                    message,
                },
            };
            let _ = tx.send(BridgeMessage::Host(host_id, generation, event));
        });
        request
    }

    pub fn detach_channel(&self, host_id: &str, channel: u32) {
        if let Some(client) = self.client(host_id) {
            client.detach_channel(channel);
        }
    }

    pub fn claim_control(&self, host_id: &str, tab_id: TabId, conn_id: u64) -> Option<u64> {
        let request = self.req_seq.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(requests) = &self.test_terminal_requests {
            requests.borrow_mut().push(TestTerminalRequest::Claim(host_id.into(), tab_id, true));
            return Some(request);
        }
        let client = self.client(host_id)?;
        let generation = self.generation(host_id);
        let host_id = host_id.to_owned();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if !on_connection(&client, conn_id) { return; }
            let control_epoch = client.tab_claim_control(tab_id.clone(), true).await
                .map(|reply| reply.control_epoch).map_err(|error| error.message);
            if on_connection(&client, conn_id) {
                let _ = tx.send(BridgeMessage::Host(host_id, generation,
                    BridgeEvent::TabClaimFinished { request, tab_id, conn_id, control_epoch }));
            }
        });
        Some(request)
    }

    pub fn close_tab(
        &self,
        host: &str,
        identity: &str,
        conn_id: u64,
        tab_id: TabId,
        peek: bool,
    ) -> Option<String> {
        let request_id = self.next_req_id("tab-close");
        #[cfg(test)]
        if self.clients.is_empty() {
            return Some(request_id);
        }
        let client = self.client(host)?;
        let generation = self.generation(host);
        let host = host.to_owned();
        let identity = identity.to_owned();
        let tx = self.tx.clone();
        let request = request_id.clone();
        self.rt.spawn(async move {
            let result = client.tab_close_on_conn(&identity, conn_id, tab_id.clone(), request.clone()).await;
            if let Err(error) = result {
                let action = if peek { "end session" } else { "close tab" };
                let message = format!("Could not confirm {action}: {}", error.message);
                let _ = tx.send(BridgeMessage::Host(host, generation, BridgeEvent::TabCloseFailed {
                    tab_id, peek_request: peek.then_some(request), message,
                }));
            } else if peek {
                Self::send_close_catalog(client, tx, host, identity, conn_id, generation, request).await;
            }
        });
        Some(request_id)
    }

    pub fn close_tab_cascade(
        &self,
        host: &str,
        identity: &str,
        conn_id: u64,
        parent: CloseTargetRef,
        peek: bool,
    ) -> Option<String> {
        let nonce = self.cascade_nonce?;
        let request_id = self.next_req_id(&format!("tab-close-cascade-{nonce:032x}"));
        #[cfg(test)]
        if self.clients.is_empty() {
            return Some(request_id);
        }
        let client = self.client(host)?;
        let generation = self.generation(host);
        let host = host.to_owned();
        let tx = self.tx.clone();
        let params = TabCloseCascadeParams {
            host_id: identity.to_owned(), parent, request_id: request_id.clone(),
        };
        self.rt.spawn(async move {
            let request_id = params.request_id.clone();
            let parent_tab_id = params.parent.tab_id.clone();
            let outcome = TabCloseCascadeOutcome::from_rpc(client.tab_close_cascade_on_conn(conn_id, params).await);
            let _ = tx.send(BridgeMessage::Host(host, generation,
                BridgeEvent::TabCloseCascadeFinished { request_id, parent_tab_id, peek, outcome }));
        });
        Some(request_id)
    }

    pub fn refresh_close_catalog(&self, host: &str, identity: &str, conn_id: u64, request_id: String) {
        let Some(client) = self.client(host) else { return; };
        let (host, identity, generation, tx) = (host.to_owned(), identity.to_owned(), self.generation(host), self.tx.clone());
        self.rt.spawn(Self::send_close_catalog(client, tx, host, identity, conn_id, generation, request_id));
    }

    async fn send_close_catalog(
        client: Arc<HostClient>, tx: BridgeSender, host: String, identity: String,
        conn_id: u64, generation: Option<u64>, request_id: String,
    ) {
        let event = match client.close_reconciliation_catalog(&identity, conn_id).await {
            Ok(snapshot) => BridgeEvent::CloseCatalogRefreshed {
                request_id, conn_id, seq: snapshot.seq, catalog: snapshot.catalog,
            },
            Err(_) => BridgeEvent::CloseCatalogRefreshFailed { request_id, conn_id },
        };
        let _ = tx.send(BridgeMessage::Host(host, generation, event));
    }

    pub fn restart_tab(&self, host_id: &str, tab_id: TabId, cols: u16, rows: u16) {
        let Some(client) = self.client(host_id) else {
            return;
        };
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            if let Err(e) = client.tab_restart(tab_id, cols, rows).await {
                let _ = tx.send(BridgeMessage::Error(format!(
                    "Failed to restart session: {}",
                    e.message
                )));
            }
        });
    }

    pub(super) fn attachment_stager(
        &self,
        target: &crate::attachment_paste::PasteDestination,
    ) -> Result<AttachmentStager, AttachmentStageError> {
        let client = self.client(&target.input.0).ok_or(AttachmentStageError::NotPublished)?;
        let stager = client.attachment_stager()?;
        let hello = stager.hello();
        if hello.conn_id != target.conn_id || hello.host_id != target.host_id {
            return Err(AttachmentStageError::NotPublished);
        }
        Ok(stager)
    }

    pub(super) fn stage_attachment(
        &self,
        stager: Arc<AttachmentStager>,
        approved: AttachmentStageBeginParams,
        snapshots: Vec<Snapshot>,
        cancel: oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<Result<StagedAttachmentBatch, AttachmentStageError>> {
        self.rt.spawn(async move {
            let bytes: Vec<_> = snapshots.iter().map(Snapshot::bytes).collect();
            stager.stage(&approved, &bytes, async { let _ = cancel.await; }).await
        })
    }

    pub(super) fn attachment_input(
        &self,
        stager: &AttachmentStager,
        expected: &crate::attachment_paste::PasteDestination,
        observed: &crate::attachment_paste::PasteDestination,
        bytes: &[u8],
    ) -> bool {
        expected == observed
            && stager.hello().conn_id == expected.conn_id
            && stager.hello().host_id == expected.host_id
            && stager.enqueue_input(&expected.input.1, expected.input.3, bytes)
    }

    pub fn send_input(&self, host_id: &str, conn_id: Option<u64>, channel: u32, bytes: &[u8]) -> bool {
        #[cfg(test)]
        if let Some(requests) = &self.test_terminal_requests {
            requests.borrow_mut().push(TestTerminalRequest::Data(
                host_id.into(),
                channel,
                bytes.to_vec(),
            ));
            return true;
        }
        let (Some(client), Some(conn_id)) = (self.client(host_id), conn_id) else { return false };
        let bytes = bytes.to_vec();
        self.rt.spawn(async move {
            if on_connection(&client, conn_id) { client.send_input(channel, &bytes); }
        });
        true
    }

    pub fn send_resize(&self, host_id: &str, conn_id: Option<u64>, channel: u32, cols: u16, rows: u16) {
        #[cfg(test)]
        if let Some(requests) = &self.test_terminal_requests {
            requests.borrow_mut().push(TestTerminalRequest::Resize(
                host_id.into(),
                channel,
                cols,
                rows,
            ));
            return;
        }
        if let (Some(client), Some(conn_id)) = (self.client(host_id), conn_id) {
            self.rt.spawn(async move {
                if on_connection(&client, conn_id) { client.send_resize(channel, cols, rows); }
            });
        }
    }
}

fn plugin_admin_local(
    sock_path: Option<String>, host_id: &str, name: &str, revoke: bool, live: &impl Fn() -> bool,
) -> Result<(), String> {
    use ddg_agents_proto::rpc::{Request, Response, JSONRPC_VERSION};
    use std::io::{BufRead, BufReader, Read, Write};

    let public = sock_path.map(PathBuf::from).map_or_else(ddg_agents_transport::dial::default_local_host_sock, Ok)
        .map_err(|e| e.to_string())?;
    let path = public.with_file_name("host-admin.sock");
    let socket = ddg_agents_os::ipc::connect(&path).map_err(|e| e.to_string())?;
    let timeout = Some(std::time::Duration::from_secs(30));
    socket.set_read_timeout(timeout).map_err(|e| e.to_string())?;
    socket.set_write_timeout(timeout).map_err(|e| e.to_string())?;
    let mut socket = BufReader::new(socket);
    let mut call = |id, method, params| -> Result<serde_json::Value, String> {
        let mut bytes = serde_json::to_vec(&Request::new(id, method, params)).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        socket.get_mut().write_all(&bytes).map_err(|e| e.to_string())?;
        let mut line = String::new();
        (&mut socket).take(4 * 1024 * 1024).read_line(&mut line).map_err(|e| e.to_string())?;
        let res: Response = serde_json::from_str(&line).map_err(|e| e.to_string())?;
        if !line.ends_with('\n') || res.id != id || res.jsonrpc != JSONRPC_VERSION {
            return Err("Invalid local plugin admin response".into());
        }
        match (res.result, res.error) {
            (Some(result), None) => Ok(result),
            (_, Some(error)) => Err(error.message),
            _ => Err("Missing local plugin admin result".into()),
        }
    };
    let bound = call(1, "plugin_admin_bind", serde_json::json!({"expected_host_id": host_id}))?;
    if bound["host_id"].as_str() != Some(host_id) || !live() {
        return Err("Local plugin host changed".into());
    }
    let method = if revoke { "admin.plugin_revoke" } else { "admin.plugin_reload" };
    call(2, method, serde_json::json!({"name": name})).map(|_| ())
}

#[cfg(test)]
#[test]
fn oversized_data_is_bounded_without_reordering_resize_or_close() {
    let mut bridge = HostBridge::new(&[]);
    let mut inbox = bridge.take_inbox();
    let chunk = ddg_agents_proto::frame::DATA_CHUNK;
    let data = (0..(chunk * 2 + 7))
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    bridge
        .tx
        .stream_data("test", 1, "tab".into(), 7, data.clone())
        .unwrap();
    for frame in [TabFrame::Resize(80, 24), TabFrame::Close(String::new())] {
        bridge.enqueue_test(BridgeMessage::Host(
            "test".into(),
            Some(1),
            BridgeEvent::TabStream {
                tab_id: "tab".into(),
                channel: 7,
                frame,
            },
        ));
    }
    let mut frames = std::iter::from_fn(|| inbox.try_recv()).map(|item| match item.message {
        BridgeMessage::Host(
            _,
            Some(1),
            BridgeEvent::TabStream {
                channel: 7, frame, ..
            },
        ) => frame,
        _ => panic!("unexpected queue item"),
    });
    let mut rebuilt = Vec::new();
    for size in [chunk, chunk, 7] {
        let Some(TabFrame::Data(bytes)) = frames.next() else {
            panic!("DATA must lead")
        };
        assert_eq!(bytes.len(), size);
        rebuilt.extend_from_slice(&bytes);
    }
    assert_eq!(rebuilt, data);
    assert!(matches!(frames.next(), Some(TabFrame::Resize(80, 24))));
    assert!(matches!(frames.next(), Some(TabFrame::Close(_))));
    assert!(frames.next().is_none());
}

#[cfg(test)]
#[test]
fn peek_cleanup_respects_revoked_epoch_floor() {
    for (floor, owns) in [(3, true), (4, false)] {
        let claim = PeekClaim::default();
        claim.relinquished(floor);
        claim.relinquished(2);
        assert_eq!(claim.close(Some(7), true), None);
        assert_eq!(claim.finish(Some(4)), (Some((Some(7), true)), owns));
        assert_eq!(claim.close(Some(7), true), Some(owns));
    }
}

#[cfg(test)]
#[test]
fn peek_layout_and_shortcuts_release_only_its_own_claim() {
    for (acquired, eligible, release) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        let claim = PeekClaim(Mutex::new(PeekClaimState {
            acquired,
            finished: true,
            closed: None,
            revoked: None,
        }));
        assert_eq!(claim.close(Some(7), eligible), Some(release));
    }
    let pending = PeekClaim::default();
    assert_eq!(pending.close(Some(7), true), None);
    assert_eq!(pending.0.lock().unwrap().closed, Some((Some(7), true)));
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn ut08_managed_bridge_refresh_reuses_subscription_and_old_connection_cannot_send() {
    use ddg_agents_proto::frame::{CONTROL_CHANNEL, Frame, FrameKind, HEADER_LEN, decode_header};
    use ddg_agents_proto::host::PluginActionRunParams;
    use ddg_agents_proto::rpc::{Request, Response};
    use ddg_agents_proto::terminal::PROTOCOL_VERSION;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::{Duration, timeout};

    async fn request(peer: &mut BufReader<UnixStream>) -> Request {
        let mut header = [0; HEADER_LEN];
        peer.read_exact(&mut header).await.unwrap();
        let (channel, kind, len) = decode_header(&header).unwrap();
        assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
        let mut data = vec![0; len];
        peer.read_exact(&mut data).await.unwrap();
        serde_json::from_slice(&data).unwrap()
    }

    async fn accept(listener: &UnixListener, rev: u64) -> BufReader<UnixStream> {
        let (peer, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(peer);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Request>(&line).unwrap().method, "hello");
        let hello = Response::ok(json!(1), json!({
            "protocol_version": PROTOCOL_VERSION, "host_id": "bridge-fixture", "conn_id": 7,
            "boot_generation": 3, "features": [FEATURE_PLUGINS_V1],
        }));
        peer.get_mut().write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes()).await.unwrap();
        let mut subscriptions = Vec::new();
        for _ in 0..2 {
            let req = request(&mut peer).await;
            let result = match req.method.as_str() {
                "host.catalog_subscribe" => json!({"seq": 1, "catalog": Catalog::empty("bridge-fixture"), "channel": 1}),
                "host.plugin_subscribe" => json!({"plugins_rev": rev, "plugins": [], "badges": [], "channel": 2}),
                other => panic!("unexpected RPC: {other}"),
            };
            subscriptions.push(req.method);
            let payload = serde_json::to_vec(&Response::ok(req.id, result)).unwrap();
            peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();
        }
        assert_ne!(subscriptions[0], subscriptions[1]);
        peer
    }

    async fn snapshot(inbox: &mut BridgeInbox) -> (PluginConnection, u64) {
        loop {
            let queued = inbox.recv().await.unwrap();
            if let BridgeMessage::Host(_, _, BridgeEvent::PluginSnapshot(conn, queue)) = queued.message
                && let Some(snapshot) = queue.take()
            {
                let PluginStreamEvent::Snapshot { plugins_rev, .. } = *snapshot;
                return (conn, plugins_rev);
            }
        }
    }

    timeout(Duration::from_secs(8), async {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("host.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut bridge = HostBridge::new(&[HostProfile {
            transport: HostTransport::Local { sock_path: Some(path.into_os_string().into_string().unwrap()) },
            ..HostProfile::local_default()
        }]);
        let mut inbox = bridge.take_inbox();
        let peer = accept(&listener, 50).await;
        let (old, rev) = snapshot(&mut inbox).await;
        assert_eq!(rev, 50);
        bridge.plugin_refresh("local", old.clone());
        assert_eq!(snapshot(&mut inbox).await, (old.clone(), 50));
        // Refresh can emit the cached snapshot before a fake host replies only if
        // it reuses the existing stream: the fixture does not read a third request.
        drop(peer);

        let mut peer = accept(&listener, 1).await;
        let (current, rev) = snapshot(&mut inbox).await;
        assert_eq!(rev, 1);
        assert_ne!(current, old); // All wire hello fields were intentionally reused.
        let action = |id: &str| PluginCall::Action {
            params: PluginActionRunParams {
                plugin: "demo".into(), action_id: id.into(), expected_action_rev: 1,
                scope_room_id: None, scope_tab_id: None, expected_tab_gen: None, cols: None, rows: None,
            },
            view: Arc::new(AtomicU64::new(0)), expected_view: 0,
        };
        bridge.plugin_call("local", old, action("stale")).unwrap();
        bridge.plugin_call("local", current.clone(), action("current")).unwrap();
        let req = request(&mut peer).await;
        assert_eq!(req.method, "host.plugin_action_run");
        assert_eq!(req.params["action_id"], "current");
        let payload = serde_json::to_vec(&Response::ok(req.id, json!({"kind": "rpc", "result": true}))).unwrap();
        peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();

        let lease = Arc::new(PeekClaim::default());
        bridge.plugin_call("local", current, PluginCall::Claim { tab: "overlay".into(), claim: lease.clone() }).unwrap();
        let req = request(&mut peer).await;
        assert_eq!(req.method, "host.tab_claim_control");
        assert_eq!(req.params["force"], true);
        assert_eq!(lease.close(None, true), None);
        let payload = serde_json::to_vec(&Response::ok(req.id, json!({"control_epoch": 1}))).unwrap();
        peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();
        let req = request(&mut peer).await;
        assert_eq!(req.method, "host.tab_release_control");
        assert_eq!(req.params["tab_id"], "overlay");
        let payload = serde_json::to_vec(&Response::ok(req.id, json!({"released": true}))).unwrap();
        peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(50), request(&mut peer)).await.is_err());
    }).await.expect("isolated bridge fixture timed out");
}

#[cfg(test)]
#[test]
fn cascade_close_ambiguous_errors_are_uncertain() {
    use ddg_agents_proto::rpc::{ErrorKind, RpcError};

    for error in [
        RpcError::new(ErrorKind::Unavailable, "request timed out", None),
        RpcError::new(ErrorKind::Unavailable, "broken pipe", None),
        RpcError::session_not_found("session missing"),
        RpcError::generation_mismatch("session restarted"),
        RpcError::permission_denied("denied"),
        RpcError::not_found("not found"),
    ] {
        assert!(matches!(TabCloseCascadeOutcome::from_rpc(Err(error)),
            TabCloseCascadeOutcome::Failed(TabCloseCascadeError { uncertain: true, .. })));
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn cascade_close_bridge_pins_connection_and_classifies_delivery() {
    use ddg_agents_proto::frame::{CONTROL_CHANNEL, Frame, FrameKind, HEADER_LEN, decode_header};
    use ddg_agents_proto::rpc::{Request, Response, RpcError};
    use ddg_agents_proto::terminal::PROTOCOL_VERSION;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::time::{Duration, timeout};

    async fn request(peer: &mut BufReader<UnixStream>) -> Request {
        let mut header = [0; HEADER_LEN];
        peer.read_exact(&mut header).await.unwrap();
        let (channel, kind, len) = decode_header(&header).unwrap();
        assert_eq!((channel, kind), (CONTROL_CHANNEL, FrameKind::Data));
        let mut data = vec![0; len];
        peer.read_exact(&mut data).await.unwrap();
        serde_json::from_slice(&data).unwrap()
    }

    async fn reply(peer: &mut BufReader<UnixStream>, id: serde_json::Value, result: serde_json::Value) {
        let payload = serde_json::to_vec(&Response::ok(id, result)).unwrap();
        peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();
    }

    async fn finished(inbox: &mut BridgeInbox, expected_id: &str, expected_peek: bool)
        -> TabCloseCascadeOutcome
    {
        loop {
            let event = inbox.recv().await.unwrap().message;
            if let BridgeMessage::Host(profile, Some(_), BridgeEvent::TabCloseCascadeFinished {
                request_id, parent_tab_id, peek, outcome,
            }) = event {
                assert_eq!((profile.as_str(), request_id.as_str(), parent_tab_id.as_str(), peek),
                    ("local", expected_id, "parent", expected_peek));
                return outcome;
            }
        }
    }

    timeout(Duration::from_secs(8), async {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("host.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut bridge = HostBridge::new(&[HostProfile {
            transport: HostTransport::Local { sock_path: Some(path.into_os_string().into_string().unwrap()) },
            ..HostProfile::local_default()
        }]);
        let mut inbox = bridge.take_inbox();
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = BufReader::new(stream);
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        let hello: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(hello.method, "hello");
        let response = Response::ok(hello.id, json!({
            "protocol_version": PROTOCOL_VERSION, "host_id": "fixture", "conn_id": 7,
            "boot_generation": 1, "features": [],
        }));
        peer.get_mut().write_all(format!("{}\n", serde_json::to_string(&response).unwrap()).as_bytes()).await.unwrap();
        let req = request(&mut peer).await;
        assert_eq!(req.method, "host.catalog_subscribe");
        reply(&mut peer, req.id, json!({"seq": 1, "catalog": Catalog::empty("fixture"), "channel": 1})).await;

        let parent = CloseTargetRef { tab_id: "parent".into(), run_generation: 3 };
        for (identity, conn_id) in [("wrong-identity", 7), ("fixture", 6)] {
            let id = bridge.close_tab_cascade("local", identity, conn_id, parent.clone(), true).unwrap();
            assert_eq!(finished(&mut inbox, &id, true).await, TabCloseCascadeOutcome::Failed(TabCloseCascadeError {
                uncertain: false, message: "Connection changed before the session could be ended.".into(),
            }));
        }
        let id = bridge.close_tab_cascade("local", "fixture", 7, parent.clone(), false).unwrap();
        let req = request(&mut peer).await;
        assert_eq!(req.method, "host.tab_close_cascade");
        let error = RpcError::not_found(r#"unknown method "host.tab_close_cascade""#);
        let payload = serde_json::to_vec(&Response::err(req.id, error)).unwrap();
        peer.get_mut().write_all(&Frame::data(CONTROL_CHANNEL, payload).encode().unwrap()).await.unwrap();
        assert_eq!(finished(&mut inbox, &id, false).await, TabCloseCascadeOutcome::Unsupported);

        let mut previous = Some(id);
        for peek in [false, true] {
            let id = bridge.close_tab_cascade("local", "fixture", 7, parent.clone(), peek).unwrap();
            assert_ne!(previous.as_ref(), Some(&id));
            previous = Some(id.clone());
            let req = request(&mut peer).await;
            assert_eq!(req.method, "host.tab_close_cascade");
            assert_eq!(req.params, json!({
                "host_id": "fixture", "parent": parent, "request_id": id,
            }));
            if peek {
                // Disconnect after reading the request, before sending any result.
                drop(peer);
                assert!(matches!(finished(&mut inbox, &id, peek).await,
                    TabCloseCascadeOutcome::Failed(TabCloseCascadeError { uncertain: true, .. })));
                return;
            }
            let outcome = json!({"removed_room": true, "descendants": []});
            reply(&mut peer, req.id, outcome.clone()).await;
            let TabCloseCascadeOutcome::Completed(result) = finished(&mut inbox, &id, peek).await else {
                panic!("expected completed cascade");
            };
            assert_eq!(serde_json::to_value(result).unwrap(), outcome);
        }
    }).await.expect("isolated cascade-close bridge fixture timed out");
}

#[cfg(test)]
#[test]
fn room_catalog_refresh_delivers_snapshot_before_detach_and_without_channel() {
    for channel in [Some(7), None] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut catalog = Catalog::empty("daemon-a");
        catalog.rooms.push(crate::tests::room_rec(1, vec![crate::tests::tab_rec(1, true)]));
        catalog.rooms[0].name = Some("Committed during missing reply".into());
        let target = RoomRpcTarget {
            profile: "local".into(),
            connection: TestRoomIcons::connection("daemon-a", 5, true),
        };
        let generation = target.connection.generation;
        let assert_snapshot = |message| {
            let BridgeMessage::Host(profile, Some(current), BridgeEvent::CatalogUpdated { conn_id, seq, catalog }) = message else {
                panic!("expected catalog snapshot");
            };
            assert_eq!((profile.as_str(), current, conn_id, seq), ("local", generation, 1, 42));
            assert_eq!(catalog.rooms[0].name.as_deref(), Some("Committed during missing reply"));
        };
        let mut detached = None;
        BridgeSender(tx).deliver_room_catalog_refresh(target, 42, catalog, channel, |channel| {
            assert_snapshot(rx.try_recv().unwrap().message);
            detached = Some(channel);
        });
        assert_eq!(detached, channel);
        if channel.is_none() {
            assert_snapshot(rx.try_recv().unwrap().message);
        }
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
#[test]
fn preset_snapshot_rejects_reused_hello_after_disconnect() {
    let hello = serde_json::from_value::<HostHelloResult>(serde_json::json!({
        "protocol_version": 1,
        "host_id": "test",
        "conn_id": 7,
        "boot_generation": 3,
    }))
    .unwrap();
    let epoch = AtomicU64::new(0);
    let before = PresetConnection::from_hello(hello.clone(), epoch.load(Ordering::Acquire));
    assert_eq!(before, PresetConnection::from_hello(hello.clone(), 0));
    invalidate_preset_flight(&epoch, &Mutex::new(None));
    assert_ne!(
        before,
        PresetConnection::from_hello(hello.clone(), epoch.load(Ordering::Acquire))
    );
    assert_ne!(
        before,
        PresetConnection::from_hello(
            HostHelloResult {
                boot_generation: 4,
                ..hello
            },
            0
        )
    );
}

impl Drop for HostBridge {
    fn drop(&mut self) {
        // Window close / Cmd+Q = detach only; remote PTYs stay alive!
        for state in self.clients.values() {
            state.retire();
        }
    }
}
