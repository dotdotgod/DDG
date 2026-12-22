//! Room/session lifecycle, catalog transactions, and terminal event handling.

use crate::catalog_store::{
    SESSION_ENV_KEYS, catalog_bytes, classify_for_startup, display_name, folder_basename,
    has_visible_room, is_reserved_env, load_snapshot, reconcile_with_live_ptys, save_catalog,
};
#[cfg(all(test, unix))]
use crate::catalog_store::load_catalog;
use crate::hub::{Caller, Relay};
use crate::paths::{self, Paths};
use crate::plugin_host::{PluginHost, PluginOutbox, origin_parts};
use crate::room_icons::{self, PrivateDir, StagedBlob, StagedCatalog, storage_error};
use crate::term_conn::TermConn;
use crate::token_store::{AuthenticatedCaller, TokenStore};
use ddg_agents_proto::frame::{CONTROL_CHANNEL, Frame, FrameKind, encode_frame};
use ddg_agents_proto::host::*;
use ddg_agents_proto::id::{
    background_room_id, decode_base64_bounded, encode_base64, generate_room_id, generate_session_id,
    sanitize_display_text, validate_room_id,
};
use ddg_agents_proto::room_icon::is_room_icon_sha256;
use ddg_agents_proto::plugin::{
    PluginActivity, PluginBadge, PluginBadgeClearParams, PluginBadgeSetParams, PluginEvent,
    PluginActionScope, PluginEventTopic, PluginInfo, PluginRoomChange, PluginStatus, PluginTabChange,
    PluginTabOrigin, PluginTuiMode,
    PluginVisibleStateGetResult,
};
use ddg_agents_proto::rpc::{ErrorKind, Notification, RpcError};
use ddg_agents_proto::terminal::*;
use ddg_agents_transport::presets::BUILTIN_AGENT_PRESETS;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
#[cfg(unix)]
use std::fs::{OpenOptions, Permissions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{Notify, RwLock, Semaphore, mpsc, watch};

pub(crate) mod worktrees;
mod browser;
pub(crate) mod browser_live;
mod browser_tabs;
pub(crate) mod view_control;
mod resume;
pub(crate) mod service_registry;

pub(crate) const GUARDED_AGENT_WRITE: &str = "session_write_guarded_v1";
const MAX_PTY_INPUT: usize = 65_536;

struct CatalogSub {
    conn_id: u64,
    channel: u32,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

struct ClientNoticeSink {
    conn_id: u64,
    term_conn_id: Option<u64>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

#[derive(Default)]
struct Operations {
    plugin: PluginState,
    browser_children: HashMap<String, browser::Registration>,
    browser_pointer: HashMap<TabId, browser::PointerLease>,
    browser_live_runs: HashMap<(TabId, u64), watch::Sender<()>>,
    services: service_registry::SessionServices,
    in_flight_creates: HashMap<String, usize>,
    in_flight_restarts: HashSet<String>,
    in_flight_attachment_commits: usize,
    resuming: HashMap<TabId, (String, String)>,
    in_flight_closes: HashSet<String>,
    spawning: HashMap<(String, u64), watch::Sender<()>>,
    idempotency: HashMap<IdempotencyKey, Option<Value>>,
    close_cascade_requests: CloseCascadeCache,
    in_flight_room_deletes: HashSet<RoomId>,
    room_delete_requests: HashMap<String, (RoomDeleteParams, RoomDeleteState)>,
    room_delete_finished: VecDeque<String>,
    deferred_exits: HashMap<(TabId, u64), PtyKillResult>,
}

type IdempotencyKey = (&'static str, String, String);

enum Reservation {
    Create(String),
    Restart(String),
    Close(String),
    Spawn(String, u64),
    Request(IdempotencyKey),
}

struct Guard<'a>(&'a HostService, Reservation);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.lock();
        let ops = &mut st.ops;
        match &self.1 {
            Reservation::Create(id) => {
                let count = ops.in_flight_creates.get_mut(id).expect("reserved create");
                *count -= 1;
                if *count == 0 {
                    ops.in_flight_creates.remove(id);
                }
            }
            Reservation::Restart(id) => {
                ops.in_flight_restarts.remove(id);
                ops.resuming.remove(id);
            }
            Reservation::Close(id) => {
                ops.in_flight_closes.remove(id);
                ops.deferred_exits.retain(|(tab_id, _), _| tab_id != id);
            }
            Reservation::Spawn(id, generation) => {
                ops.spawning.remove(&(id.clone(), *generation));
            }
            Reservation::Request(key) => {
                if ops.idempotency.get(key).is_some_and(Option::is_none) {
                    ops.idempotency.remove(key);
                }
            }
        }
    }
}

impl Guard<'_> {
    fn cache(&self, result: Value) {
        if let Reservation::Request(key) = &self.1 {
            self.0
                .lock()
                .ops
                .idempotency
                .insert(key.clone(), Some(result));
        }
    }
}

const CLOSE_CASCADE_CACHE_LIMIT: usize = 256;
const CLOSE_CASCADE_ERROR_BYTES: usize = 1024;

fn bounded_cascade_error(mut message: String) -> String {
    message.truncate(message.floor_char_boundary(CLOSE_CASCADE_ERROR_BYTES));
    message.shrink_to_fit();
    message
}

#[derive(Default)]
struct CloseCascadeCache {
    requests: HashMap<String, (TabCloseCascadeParams, CloseCascadeState)>,
    completed: VecDeque<String>,
}

enum CloseCascadeState {
    InFlight,
    Completed(TabCloseCascadeResult),
    Uncertain(String),
}

impl CloseCascadeCache {
    fn replay(&self, params: &TabCloseCascadeParams) -> Option<Result<TabCloseCascadeResult, RpcError>> {
        let (stored, state) = self.requests.get(&params.request_id)?;
        Some(if stored != params {
            Err(conflict("request_id already used with different parameters"))
        } else {
            match state {
                CloseCascadeState::InFlight => Err(conflict("idempotent request is already in flight")),
                CloseCascadeState::Completed(result) => Ok(result.clone()),
                CloseCascadeState::Uncertain(message) => Err(conflict(&format!(
                    "previous request outcome uncertain: {message}"
                ))),
            }
        })
    }

    fn admit(&mut self, catalog: &Catalog, parent: &CloseTargetRef) -> Result<(), RpcError> {
        self.requests.retain(|_, (params, state)| {
            !matches!(state, CloseCascadeState::Uncertain(_))
                || find_tab(catalog, &params.parent.tab_id)
                    .is_ok_and(|(_, tab)| tab.run_generation == params.parent.run_generation)
        });
        for (params, state) in self.requests.values() {
            if &params.parent == parent {
                match state {
                    CloseCascadeState::InFlight => return Err(conflict("cascade is already in flight for this parent run")),
                    CloseCascadeState::Uncertain(_) => return Err(conflict("previous cascade outcome uncertain for this parent run")),
                    CloseCascadeState::Completed(_) => {}
                }
            }
        }
        // Any in-flight request may become uncertain. Reserve capacity for both states.
        if self.requests.len() - self.completed.len() >= CLOSE_CASCADE_CACHE_LIMIT {
            return Err(conflict("too many in-flight or uncertain cascade requests"));
        }
        Ok(())
    }

    fn complete(&mut self, request_id: String, result: TabCloseCascadeResult) {
        self.requests.get_mut(&request_id).unwrap().1 = CloseCascadeState::Completed(result);
        self.completed.push_back(request_id);
        if self.completed.len() > CLOSE_CASCADE_CACHE_LIMIT {
            self.requests.remove(&self.completed.pop_front().unwrap());
        }
    }
}

enum RoomDeleteState {
    InFlight,
    Completed(RoomDeleteResult),
    Uncertain,
}

impl Operations {
    fn check_room_delete(&self, room_id: &str) -> Result<(), RpcError> {
        if self.in_flight_room_deletes.contains(room_id) {
            Err(conflict("room delete in flight"))
        } else {
            Ok(())
        }
    }

    fn finish_room_delete_request(&mut self, id: &str, state: RoomDeleteState) {
        self.room_delete_requests.get_mut(id).expect("reserved delete").1 = state;
        self.room_delete_finished.push_back(id.to_owned());
    }
}

enum CloseRequestNamespace {
    Cascade,
    RoomDelete(RoomId),
}

struct CloseBatchGuard {
    host: Arc<HostService>,
    term: Arc<TermConn>,
    request_id: String,
    namespace: CloseRequestNamespace,
    remaining: HashMap<TabId, TabRecord>,
}

impl CloseBatchGuard {
    fn release(&mut self, tab: &TabRecord) {
        let mut st = self.host.lock();
        st.ops
            .deferred_exits
            .remove(&(tab.id.clone(), tab.run_generation));
        st.ops.in_flight_closes.remove(&tab.id);
        self.remaining.remove(&tab.id);
    }

    async fn drain_exit(&mut self, tab: &TabRecord) -> Option<Result<TabCloseResult, RpcError>> {
        let exit = {
            let mut st = self.host.lock();
            let key = (tab.id.clone(), tab.run_generation);
            if let Some(exit) = st.ops.deferred_exits.get(&key)
                && find_tab(&st.catalog, &tab.id).is_ok_and(|(_, current)| {
                    current.run_generation == tab.run_generation && current.pty_id == tab.pty_id
                })
            {
                // Leave it available to the drop guard until finish_exit commits.
                exit.clone()
            } else {
                st.ops.deferred_exits.remove(&key);
                st.ops.in_flight_closes.remove(&tab.id);
                self.remaining.remove(&tab.id);
                return None;
            }
        };
        Some(self.finish_deferred_exit(tab, exit).await)
    }

    async fn reconcile_deferred_exit(&mut self, tab: &TabRecord) -> Option<Result<TabCloseResult, RpcError>> {
        let exit = self.host.lock().ops.deferred_exits
            .get(&(tab.id.clone(), tab.run_generation)).cloned()?;
        Some(self.finish_deferred_exit(tab, exit).await)
    }

    async fn finish_deferred_exit(&mut self, tab: &TabRecord, exit: PtyKillResult) -> Result<TabCloseResult, RpcError> {
        let result = self.host.finish_exit(&self.term, tab, exit, false).await;
        self.release(tab);
        result
    }
}

impl Drop for CloseBatchGuard {
    fn drop(&mut self) {
        let mut st = self.host.lock();
        match self.namespace {
            CloseRequestNamespace::Cascade => {
                if let Some((_, state @ CloseCascadeState::InFlight)) =
                    st.ops.close_cascade_requests.requests.get_mut(&self.request_id)
                {
                    *state = CloseCascadeState::Uncertain("request cancelled".into());
                }
            }
            CloseRequestNamespace::RoomDelete(ref room_id) => {
                st.ops.in_flight_room_deletes.remove(room_id);
                self.host.observe_first_tab_changes(&mut st);
                self.host.auto_repo_notify.notify_one();
                if matches!(st.ops.room_delete_requests.get(&self.request_id), Some((_, RoomDeleteState::InFlight))) {
                    st.ops.finish_room_delete_request(&self.request_id, RoomDeleteState::Uncertain);
                }
            }
        }
        for (_, tab) in self.remaining.drain() {
            if let Some(exit) = st
                .ops
                .deferred_exits
                .remove(&(tab.id.clone(), tab.run_generation))
            {
                let host = self.host.clone();
                let term = self.term.clone();
                tokio::spawn(async move {
                    let _guard = Guard(&host, Reservation::Close(tab.id.clone()));
                    let _ = host.finish_exit(&term, &tab, exit, false).await;
                });
            } else {
                st.ops.in_flight_closes.remove(&tab.id);
            }
        }
    }
}

struct PluginSub {
    topics: Vec<PluginEventTopic>,
    outbox: Arc<PluginOutbox>,
}

#[derive(Default)]
struct PluginState {
    seq: u64,
    topology: VisibleTopology,
    instances: BTreeMap<u64, PluginSub>,
    badges: Vec<(u64, PluginBadge)>,
    inventory: BTreeMap<String, (Option<u64>, PluginInfo)>,
    stream: watch::Sender<Option<Arc<PluginStreamEvent>>>,
    rev: u64,
}

#[derive(Default)]
struct VisibleTopology {
    rooms: BTreeMap<RoomId, (Option<String>, String)>,
    tabs: BTreeMap<TabId, VisibleTab>,
    nonvisible_tabs: HashSet<TabId>,
}

struct VisibleTab {
    room_id: RoomId,
    generation: u64,
    name: Option<String>,
    title: String,
}

struct HostState {
    catalog: Catalog,
    catalog_save_pending: bool,
    persisted_icon_refs: HashSet<String>,
    activities: HashMap<TabId, TabActivity>,
    seq: u64,
    reset_notice: Option<ResetNotice>,
    subs: Vec<CatalogSub>,
    clients: Vec<ClientNoticeSink>,
    view_control: view_control::ViewControlState,
    tokens: TokenStore,
    resume: crate::resume_store::ResumeStore,
    recovery: crate::resume_policy::RecoveryState,
    ops: Operations,
    auto_repo_first_tabs: HashMap<RoomId, Option<TabId>>,
    auto_repo_dirty: VecDeque<RoomId>,
    auto_repo_dirty_set: HashSet<RoomId>,
    auto_repo_in_flight: usize,
    term: Arc<TermConn>,
}

#[path = "attachments.rs"]
pub(crate) mod attachments;
pub(crate) mod attachment_lifecycle;

pub struct HostService {
    pub paths: Paths,
    pub host_id: String,
    pub plugins: Arc<PluginHost>,
    pub relay: Relay,
    state: Mutex<HostState>,
    resume_adapters: crate::resume_store::ResumeAdapterRegistry,
    recovery_slots: Semaphore,
    recovery_batch: Arc<Semaphore>,
    audit: Mutex<File>,
    next_conn_id: AtomicU64,
    pub stop: Arc<Notify>,
    auto_repo_notify: Arc<Notify>,
    auto_repo_idle: Notify,
    pub reload_gate: Arc<RwLock<()>>,
    worktrees: tokio::sync::Mutex<()>,
    pub(crate) attachments: attachments::Attachments,
    pub icon_ops: Arc<Semaphore>,
    pub icon_writes: Arc<Semaphore>,
    pub icon_blob_stage: Arc<tokio::sync::Mutex<()>>,
    browser_live: browser_live::BrowserLiveRuntime,
}

pub(crate) struct RoomUpdatePlan {
    seq: u64,
    catalog: Catalog,
    notice: Option<ResetNotice>,
    room: usize,
}

pub(crate) struct StagedRoomUpdate {
    plan: RoomUpdatePlan,
    catalog_file: StagedCatalog,
    blob: Option<StagedBlob>,
}

struct PluginLaunch {
    root: String,
    program: Option<String>,
}

enum CreateTarget {
    Existing(String),
    Split {
        room_id: RoomId,
        anchor: TabId,
        axis: SplitAxis,
        ratio_bp: u16,
    },
    Standard {
        id: String,
        name: Option<String>,
    },
    Background(String),
}

impl CreateTarget {
    fn id(&self) -> &str {
        match self {
            Self::Existing(id) | Self::Standard { id, .. } | Self::Background(id) => id,
            Self::Split { room_id, .. } => room_id,
        }
    }

    fn split_layout(
        &self,
        room: &RoomRecord,
        new_id: &str,
    ) -> Result<Option<RoomLayout>, RpcError> {
        let Self::Split {
            anchor,
            axis,
            ratio_bp,
            ..
        } = self
        else {
            return Ok(None);
        };
        let mut layout = room
            .layout
            .clone()
            .unwrap_or_else(|| RoomLayout::default_for_tabs(&room.tabs));
        if !layout
            .split_leaf(anchor, *axis, new_id.to_owned(), *ratio_bp)
            .map_err(RpcError::invalid_params)?
        {
            return Err(RpcError::session_not_found("split anchor not found"));
        }
        Ok(Some(layout))
    }

    fn new_room(self, cwd: Option<&str>) -> Result<RoomRecord, RpcError> {
        match self {
            Self::Existing(_) | Self::Split { .. } => Err(room_not_found()),
            Self::Standard { id, name } => Ok(standard_room(id, name, cwd)),
            Self::Background(id) => Ok(RoomRecord {
                repo: None,
                id,
                kind: RoomKind::Background,
                visibility: RoomVisibility::Hidden,
                name: None,
                auto_name: "Background".into(),
                tabs: Vec::new(),
                layout: None,
                icon: None,
            }),
        }
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        self.auto_repo_notify.notify_one();
    }
}

impl HostService {
    pub async fn start(
        paths: Paths,
        relay: Relay,
        restored: Option<TokenStore>,
    ) -> io::Result<Arc<Self>> {
        let snapshot = classify_for_startup(&paths.catalog_file)?;
        paths.create_dirs()?;
        let audit = open_audit(&paths.state_dir.join("host.log"))?;
        let restoring = restored.is_some();
        let (term, ptys, ch, rx) = Self::connect_terminal(&paths, !restoring).await?;
        let host_id = term.hello.server_id.clone();
        let (mut catalog, reset_notice) = load_snapshot(&paths.catalog_file, &host_id, snapshot)?;
        let verified_roots = service_registry::verified_pty_roots(&term, &paths.run_dir, &ptys).await;
        if !restoring {
            Self::kill_legacy_ptys(&term, &ptys).await?;
        }
        let persisted_icon_refs = room_icons::refs(&catalog);
        // A cold start has no overlay owner. Never reap a promoted tab or an
        // unrelated PTY, even if the terminal reused a numeric PTY ID.
        let mut ptys = ptys;
        if !restoring {
            for room in &mut catalog.rooms {
                for tab in room.tabs.iter().filter(|tab| is_overlay(tab)) {
                    if let Some(i) = ptys.iter().position(|p| {
                        p.session_id == tab.id && p.run_generation == tab.run_generation
                    }) {
                        Self::kill(&term, ptys[i].pty_id).await.map_err(|e| io::Error::other(e.message))?;
                        ptys.swap_remove(i);
                    }
                }
                room.tabs.retain(|tab| !is_overlay(tab));
            }
        }
        let before = catalog.clone();
        reconcile_with_live_ptys(&mut catalog, &ptys);
        let ops = Operations {
            services: service_registry::SessionServices::from_startup_roots(&before, &catalog, verified_roots),
            ..Operations::default()
        };
        let resume_adapters = crate::resume_store::ResumeAdapterRegistry::with_builtin_adapters();
        let mut resume = crate::resume_store::ResumeStore::load(&paths.resume_file(), &host_id)?;
        if resume.prune(&catalog) {
            resume.save(&paths.resume_file())?;
        }
        resume.project(&mut catalog, &resume_adapters);
        let policy_path = paths.resume_policy_file();
        let mut recovery = crate::resume_policy::RecoveryState::load(&policy_path, &host_id)?;
        if recovery.observe_boot(crate::resume_policy::boot_id()) {
            for room in &catalog.rooms {
                for tab in &room.tabs {
                    if resume::visible_standard(room) && resume::stopped(tab) {
                        recovery.record_stopped(tab);
                    }
                }
            }
        }
        recovery.save(&policy_path)?;
        let mut tokens = restored.unwrap_or_default();
        tokens.reconcile_with_live_ptys(&ptys);

        let service = Arc::new(Self {
            paths,
            attachments: Default::default(),
            host_id,
            plugins: PluginHost::empty(),
            relay,
            resume_adapters,
            recovery_slots: Semaphore::new(2),
            recovery_batch: Arc::new(Semaphore::new(1)),
            state: Mutex::new(HostState {
                auto_repo_first_tabs: worktrees::first_tabs(&catalog),
                auto_repo_dirty: VecDeque::new(),
                auto_repo_dirty_set: HashSet::new(),
                auto_repo_in_flight: 0,
                catalog,
                persisted_icon_refs,
                catalog_save_pending: false,
                activities: HashMap::new(),
                seq: 0,
                reset_notice,
                subs: Vec::new(),
                clients: Vec::new(),
                view_control: view_control::ViewControlState::default(),
                tokens,
                resume,
                recovery,
                ops,
                term: term.clone(),
            }),
            audit: Mutex::new(audit),
            next_conn_id: AtomicU64::new(1),
            stop: Arc::new(Notify::new()),
            auto_repo_notify: Arc::new(Notify::new()),
            auto_repo_idle: Notify::new(),
            reload_gate: Arc::new(RwLock::new(())),
            worktrees: tokio::sync::Mutex::new(()),
            icon_ops: Arc::new(Semaphore::new(8)),
            icon_writes: Arc::new(Semaphore::new(2)),
            icon_blob_stage: Arc::new(tokio::sync::Mutex::new(())),
            browser_live: Default::default(),
        });
        Self::restore_activities(&mut service.lock(), &ptys);
        if !restoring {
            service.flush_startup_catalog()?;
        }
        service.watch_terminal(term, ch, rx);
        service.enqueue_startup_auto_repos(&mut service.lock());
        service.watch_auto_repos();
        Ok(service)
    }

    async fn connect_terminal(
        paths: &Paths,
        start: bool,
    ) -> io::Result<(
        Arc<TermConn>,
        Vec<PtyInfo>,
        u32,
        mpsc::UnboundedReceiver<Frame>,
    )> {
        let term = if start {
            TermConn::connect(paths, "ddg-host-control").await?
        } else {
            TermConn::connect_existing(paths, "ddg-host-control").await?
        };
        // Subscribe before using the snapshot so exits between snapshot and restore are not lost.
        let (tx, rx) = mpsc::unbounded_channel();
        let sub: PtySubscribeResult = term
            .call_into_stream("pty.subscribe", json!({}), tx)
            .await
            .map_err(|e| io::Error::other(e.message))?;
        let ch = sub
            .channel
            .ok_or_else(|| io::Error::other("terminal omitted event channel"))?;
        Ok((term, sub.ptys, ch, rx))
    }

    async fn kill_legacy_ptys(term: &TermConn, ptys: &[PtyInfo]) -> io::Result<()> {
        for pty in ptys.iter().filter(|pty| pty.session_id.is_empty()) {
            Self::kill(term, pty.pty_id)
                .await
                .map_err(|e| io::Error::other(e.message))?;
        }
        Ok(())
    }

    fn watch_terminal(
        self: &Arc<Self>,
        mut term: Arc<TermConn>,
        mut ch: u32,
        mut rx: mpsc::UnboundedReceiver<Frame>,
    ) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let mut line_buf = Vec::new();
                while let Some(frame) = rx.recv().await {
                    match frame.kind {
                        FrameKind::Close => break,
                        FrameKind::Data => {}
                        _ => continue,
                    }
                    let Some(host) = weak.upgrade() else { return };
                    let _watch = host.reload_gate.read().await;
                    line_buf.extend_from_slice(&frame.payload);
                    while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
                        let line: Vec<_> = line_buf.drain(..=pos).collect();
                        host.handle_pty_event_line(&term, &line).await;
                    }
                    let _ = term.send_frame(
                        ch,
                        FrameKind::Credit,
                        &(frame.payload.len() as u32).to_le_bytes(),
                    );
                }
                term.close();
                if let Some(host) = weak.upgrade() {
                    let st = host.lock();
                    if Arc::ptr_eq(&st.term, &term) {
                        st.ops.services.clear_bindings();
                    }
                }
                loop {
                    let Some(host) = weak.upgrade() else { return };
                    let watch = host.reload_gate.read().await;
                    if let Ok((next, ptys, channel, frames)) =
                        Self::connect_terminal(&host.paths, true).await
                        && next.hello.server_id == host.host_id
                        && Self::kill_legacy_ptys(&next, &ptys).await.is_ok()
                    {
                        let verified_roots =
                            service_registry::verified_pty_roots(&next, &host.paths.run_dir, &ptys).await;
                        let mut st = host.lock();
                        let core_changed = st.term.hello.boot_generation != next.hello.boot_generation;
                        let before = st.catalog.clone();
                        host.reconcile(&mut st, &ptys);
                        let HostState { catalog, ops, .. } = &mut *st;
                        ops.services.revalidate_roots(&before, catalog, verified_roots, core_changed);
                        if core_changed {
                            for client in &mut st.clients {
                                client.term_conn_id = None;
                            }
                        }
                        st.term = next.clone();
                        host.attachments.lease_changed.notify_one();
                        term = next;
                        ch = channel;
                        rx = frames;
                        break;
                    }
                    drop(watch);
                    drop(host);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        });
    }

    fn lock(&self) -> MutexGuard<'_, HostState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture_enable_attachments(&self) {
        Arc::get_mut(&mut self.lock().term).expect("fixture owns link").hello.features
            .push(ddg_agents_proto::terminal::FEATURE_LEASE_FENCE_V1.into());
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture_set_plugin_spawn_feature(&self, enabled: bool) {
        let mut state = self.lock();
        let features = &mut Arc::get_mut(&mut state.term).expect("fixture has no other links").hello.features;
        features.retain(|f| f != FEATURE_NO_SESSION_BRIDGE_V1);
        if enabled {
            features.push(FEATURE_NO_SESSION_BRIDGE_V1.into());
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture_plugin_badges(&self) -> Vec<PluginBadge> {
        self.lock()
            .ops
            .plugin
            .badges
            .iter()
            .map(|(_, badge)| badge.clone())
            .collect()
    }

    pub fn term(&self) -> Result<Arc<TermConn>, RpcError> {
        let term = self.lock().term.clone();
        if term.is_alive() {
            Ok(term)
        } else {
            Err(terminal_unavailable())
        }
    }

    pub async fn detect_agent_presets(&self) -> HostAgentPresetsDetectResult {
        let probed = match self.term() {
            Ok(term) => term.probe_bins().await,
            Err(_) => None,
        };
        HostAgentPresetsDetectResult {
            items: BUILTIN_AGENT_PRESETS
                .iter()
                .map(|preset| AgentPresetDetection {
                    id: preset.id.into(),
                    status: probed
                        .as_ref()
                        .and_then(|result| {
                            result
                                .items
                                .iter()
                                .find(|item| item.bin == preset.detect_bin)
                        })
                        .map_or(PresetDetectStatus::Unknown, |item| item.status),
                })
                .collect(),
        }
    }

    pub fn flush_catalog(&self) -> io::Result<()> {
        self.save_observed(&mut self.lock())
    }

    pub fn flush_startup_catalog(&self) -> io::Result<()> {
        let mut st = self.lock();
        self.save_observed(&mut st)?;
        room_icons::sweep(&self.paths.state_dir, &st.persisted_icon_refs, true);
        Ok(())
    }

    pub fn token_snapshot(&self) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
        self.lock().tokens.snapshot()
    }

    pub fn clear_tokens(&self) {
        self.lock().tokens = TokenStore::default();
    }

    pub fn boot_generation(&self) -> u64 {
        self.lock().term.hello.boot_generation
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    fn commit(&self, st: &mut HostState, mut catalog: Catalog) -> Result<(), RpcError> {
        // Restart and resume can publish a cloned tab after repo reconciliation or inventory cleanup.
        // The worktree scope belongs to the current catalog, not to the new PTY run.
        for id in &st.ops.in_flight_restarts {
            if let (Ok((_, current)), Ok((r, t))) =
                (find_tab(&st.catalog, id), tab_position(&catalog, id))
            {
                let next = &mut catalog.rooms[r].tabs[t];
                if next.run_generation != current.run_generation {
                    next.worktree_scope.clone_from(&current.worktree_scope);
                }
            }
        }
        catalog.validate().map_err(internal)?;
        save_catalog(&self.paths.catalog_file, &catalog, st.reset_notice.as_ref())
            .map_err(internal)?;
        self.finish_commit(st, catalog);
        Ok(())
    }

    fn finish_commit(&self, st: &mut HostState, catalog: Catalog) {
        st.catalog = catalog;
        st.catalog_save_pending = false;
        self.record_persisted_icons(st);
        self.catalog_changed(st);
    }

    fn record_persisted_icons(&self, st: &mut HostState) {
        st.persisted_icon_refs = room_icons::refs(&st.catalog);
        room_icons::sweep(&self.paths.state_dir, &st.persisted_icon_refs, false);
    }

    fn save_observed(&self, st: &mut HostState) -> io::Result<()> {
        let result = save_catalog(
            &self.paths.catalog_file,
            &st.catalog,
            st.reset_notice.as_ref(),
        );
        st.catalog_save_pending = result.is_err();
        if st.catalog_save_pending {
            self.audit("catalog_save_failed", "");
        } else {
            self.record_persisted_icons(st);
        }
        result
    }

    // Exit/recovery is irreversible even if disk I/O fails; keep the live snapshot truthful.
    fn publish_observed(&self, st: &mut HostState) -> Result<(), RpcError> {
        let result = self.save_observed(st).map_err(internal);
        self.catalog_changed(st);
        result
    }

    fn publish_observed_if_changed(&self, st: &mut HostState, changed: bool) {
        if changed {
            let _ = self.publish_observed(st);
        } else if st.catalog_save_pending {
            // The live change was already broadcast; only durability needs a retry.
            let _ = self.save_observed(st);
        }
    }

    fn catalog_changed(&self, st: &mut HostState) {
        st.prune_browser_children();
        st.prune_browser_pointer();
        st.prune_services();
        self.observe_first_tab_changes(st);
        if has_visible_room(&st.catalog) {
            st.reset_notice = None;
        }
        st.seq += 1;
        Self::plugin_catalog_changed(st);
        Self::notify_catalog(
            st,
            "host.catalog_changed",
            json!({
                "seq": st.seq, "catalog": st.catalog, "reset_notice": st.reset_notice,
            }),
        );
    }

    fn notify_catalog(st: &mut HostState, method: &str, params: Value) {
        let note = Notification::new(method, params);
        let line =
            format!("{}\n", serde_json::to_string(&note).expect("serializable")).into_bytes();
        st.subs.retain(|sub| sub.tx.send(line.clone()).is_ok());
    }

    fn notify(st: &mut HostState, method: &str, params: Value) {
        let bytes = serde_json::to_vec(&Notification::new(method, params)).expect("serializable");
        if let Ok(frame) = encode_frame(CONTROL_CHANNEL, FrameKind::Data, &bytes) {
            st.clients
                .retain(|client| client.tx.send(frame.clone()).is_ok());
        }
    }

    pub fn catalog_subscribe(
        &self,
        conn_id: u64,
        channel: u32,
        tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> CatalogSubscribeResult {
        let mut st = self.lock();
        st.subs.push(CatalogSub {
            conn_id,
            channel,
            tx,
        });
        let mut catalog = st.catalog.clone();
        st.resume.project(&mut catalog, &self.resume_adapters);
        CatalogSubscribeResult {
            seq: st.seq,
            catalog,
            activities: st.activities.values().cloned().collect(),
            channel: Some(channel),
            reset_notice: st.reset_notice.clone(),
        }
    }

    fn activity_changed(st: &mut HostState, room_id: &str, tab_id: &str) {
        Self::plugin_activity_changed(st, tab_id);
        if st.subs.is_empty() {
            return;
        }
        let activity = &st.activities[tab_id];
        Self::notify_catalog(
            st,
            "host.tab_activity_changed",
            json!(HostEvent::TabActivityChanged {
                tab_id: activity.tab_id.clone(),
                room_id: room_id.to_owned(),
                run_generation: activity.run_generation,
                agent_status: activity.agent_status.clone(),
                foreground: activity.foreground.clone(),
                activity_seq: activity.activity_seq,
                seen_seq: activity.seen_seq,
            }),
        );
    }

    pub fn tab_mark_seen(&self, params: TabMarkSeenParams) -> Result<TabMarkSeenResult, RpcError> {
        let mut st = self.lock();
        let (_, tab) = find_tab(&st.catalog, &params.tab_id)?;
        if tab.run_generation != params.run_generation {
            return Err(RpcError::generation_mismatch("tab run generation changed"));
        }
        let activity = st
            .activities
            .get_mut(&params.tab_id)
            .ok_or_else(|| RpcError::session_not_found("tab activity ended"))?;
        let activity_seq = activity.activity_seq;
        let seen_seq = activity.seen_seq.max(params.seen_seq.min(activity_seq));
        if seen_seq != activity.seen_seq {
            activity.seen_seq = seen_seq;
            Self::plugin_activity_changed(&mut st, &params.tab_id);
            Self::notify_catalog(
                &mut st,
                "host.tab_seen_changed",
                json!(HostEvent::TabSeenChanged {
                    tab_id: params.tab_id.clone(),
                    run_generation: params.run_generation,
                    activity_seq,
                    seen_seq,
                }),
            );
        }
        Ok(TabMarkSeenResult {
            tab_id: params.tab_id,
            run_generation: params.run_generation,
            activity_seq,
            seen_seq,
        })
    }

    pub fn register_client(&self, conn_id: u64, tx: mpsc::UnboundedSender<Vec<u8>>) {
        self.lock().clients.push(ClientNoticeSink {
            conn_id,
            term_conn_id: None,
            tx,
        });
    }

    pub fn register_client_term_link(&self, conn_id: u64, term_conn_id: u64) {
        if let Some(client) = self
            .lock()
            .clients
            .iter_mut()
            .find(|c| c.conn_id == conn_id)
        {
            client.term_conn_id = Some(term_conn_id);
        }
    }

    pub fn disconnect_conn(&self, conn_id: u64) {
        let mut st = self.lock();
        st.subs.retain(|s| s.conn_id != conn_id);
        st.clients.retain(|s| s.conn_id != conn_id);
        st.view_control.revoke_connection(conn_id);
    }

    pub fn detach_sub_channel(&self, conn_id: u64, channel: u32) {
        self.lock()
            .subs
            .retain(|s| !(s.conn_id == conn_id && s.channel == channel));
    }

    fn reconcile(&self, st: &mut HostState, ptys: &[PtyInfo]) {
        let mut catalog = st.catalog.clone();
        reconcile_with_live_ptys(&mut catalog, ptys);
        st.tokens.reconcile_with_live_ptys(ptys);
        let _ = self.prune_resume(st, &mut catalog);
        let changed = catalog != st.catalog;
        if changed {
            st.catalog = catalog;
        }
        self.publish_observed_if_changed(st, changed);
        if !changed {
            st.prune_services();
        }
        Self::restore_activities(st, ptys);
    }

    fn restore_activities(st: &mut HostState, ptys: &[PtyInfo]) {
        let live: HashMap<_, _> = ptys
            .iter()
            .map(|pty| ((pty.session_id.as_str(), pty.run_generation), pty))
            .collect();
        let mut previous = std::mem::take(&mut st.activities);
        let mut changed = Vec::new();
        for room in &st.catalog.rooms {
            for tab in &room.tabs {
                if room.kind == RoomKind::Background
                    && !matches!(tab.runtime, TabRuntimeState::Running { .. })
                {
                    continue;
                }
                let old = previous
                    .remove(&tab.id)
                    .filter(|a| a.run_generation == tab.run_generation);
                let mut activity = old.clone().unwrap_or_else(|| blank_activity(tab));
                if let Some(pty) = live.get(&(tab.id.as_str(), tab.run_generation)) {
                    update_status(&mut activity, pty.agent_status.clone());
                    activity.foreground.clone_from(&pty.foreground);
                } else if matches!(tab.runtime, TabRuntimeState::StoppedAfterReboot) {
                    update_status(&mut activity, None);
                    activity.foreground = None;
                }
                if old.as_ref() != Some(&activity) {
                    let foreground_changed = old.as_ref().and_then(|a| a.foreground.as_ref())
                        != activity.foreground.as_ref();
                    changed.push((room.id.clone(), tab.id.clone(), tab.run_generation, foreground_changed));
                }
                st.activities.insert(tab.id.clone(), activity);
            }
        }
        st.ops.browser_live_runs.retain(|(id, generation), _| {
            live.contains_key(&(id.as_str(), *generation))
        });
        for (room, tab, generation, foreground_changed) in changed {
            if foreground_changed {
                st.revoke_browser_foreground(&tab, generation);
            }
            Self::activity_changed(st, &room, &tab);
        }
    }

    async fn handle_pty_event_line(&self, term: &TermConn, line: &[u8]) {
        let Ok(note) = serde_json::from_slice::<Notification>(line) else {
            return;
        };
        if note.method == "pty.missed" {
            let seq = self.lock().seq;
            if let Ok::<PtyListResult, _>(live) = term.call("pty.list", json!({})).await {
                let mut st = self.lock();
                // A listing taken during mutations could predate their catalog commits.
                if std::ptr::eq(st.term.as_ref(), term)
                    && st.term.is_alive()
                    && st.seq == seq
                    && st.ops.spawning.is_empty()
                    && st.ops.in_flight_restarts.is_empty()
                    && st.ops.in_flight_closes.is_empty()
                    && st.ops.in_flight_attachment_commits == 0
                {
                    self.reconcile(&mut st, &live.ptys);
                }
            }
            return;
        }
        if note.method != "pty.event" || !std::ptr::eq(self.lock().term.as_ref(), term) {
            return;
        }
        let Ok(event) = serde_json::from_value::<PtyEvent>(note.params["event"].clone()) else {
            return;
        };
        let (session_id, generation, pty_id) = match &event {
            PtyEvent::Exited {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::CwdChanged {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::TitleChanged {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::ControlChanged {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::AgentStatusChanged {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::ForegroundChanged {
                session_id,
                run_generation,
                pty_id,
                ..
            }
            | PtyEvent::ExternalInput {
                session_id,
                run_generation,
                pty_id,
                ..
            } => (session_id, *run_generation, *pty_id),
            _ => return,
        };
        // A short-lived child can emit events before pty.spawn returns to the host.
        let waiting = self
            .lock()
            .ops
            .spawning
            .get(&(session_id.clone(), generation))
            .map(watch::Sender::subscribe);
        if let Some(mut waiting) = waiting {
            let _ = waiting.changed().await;
        }
        if let PtyEvent::Exited {
            exit_code, signal, ..
        } = event
        {
            let (guard, tab) = {
                let mut st = self.lock();
                let Ok((_, tab)) = find_tab(&st.catalog, session_id) else {
                    return;
                };
                if tab.pty_id != Some(pty_id) || tab.run_generation != generation {
                    return;
                }
                let tab = tab.clone();
                st.revoke_browser_foreground(&tab.id, generation);
                st.revoke_browser_children(&tab.id, generation);
                st.ops.services.revoke_run(&tab.id, generation);
                st.prune_services();
                if st.ops.in_flight_restarts.contains(session_id) {
                    return;
                }
                if st.ops.in_flight_closes.contains(session_id) {
                    st.ops.deferred_exits.insert(
                        (session_id.clone(), generation),
                        PtyKillResult { exit_code, signal },
                    );
                    return;
                }
                st.ops.in_flight_closes.insert(session_id.clone());
                (Guard(self, Reservation::Close(session_id.clone())), tab)
            };
            let result = PtyKillResult { exit_code, signal };
            // Explicit close handles its own event (and restart ignores the old generation's exit).
            let _ = self.finish_exit(term, &tab, result, false).await;
            drop(guard);
            return;
        }
        let mut st = self.lock();
        let Ok((r, t)) = tab_position(&st.catalog, session_id) else {
            return;
        };
        let room = &mut st.catalog.rooms[r];
        let tab = &mut room.tabs[t];
        if tab.pty_id != Some(pty_id) || tab.run_generation != generation {
            return;
        }
        match event {
            PtyEvent::AgentStatusChanged {
                session_id, status, ..
            } => {
                let room_id = room.id.clone();
                let Some(activity) = st.activities.get_mut(&session_id) else {
                    return;
                };
                update_status(activity, status);
                Self::activity_changed(&mut st, &room_id, &session_id);
            }
            PtyEvent::ForegroundChanged {
                session_id,
                foreground,
                ..
            } => {
                let room_id = room.id.clone();
                if st.set_browser_foreground(&session_id, foreground) {
                    Self::activity_changed(&mut st, &room_id, &session_id);
                }
            }
            PtyEvent::CwdChanged { cwd, .. } => {
                // The decoded path is used for spawning, not just display. Only sanitize its label.
                let path_changed = tab.last_cwd.as_deref() != Some(cwd.as_str());
                let mut name_changed = false;
                if t == 0
                    && let Some(base) = folder_basename(&cwd)
                    && room.auto_name != base
                {
                    room.auto_name = base;
                    name_changed = true;
                }
                if path_changed {
                    tab.last_cwd = Some(cwd);
                }
                self.publish_observed_if_changed(&mut st, path_changed || name_changed);
            }
            PtyEvent::TitleChanged { title, .. } => {
                let title = sanitize_display_text(&title, 160);
                let changed = tab.title != title;
                if changed {
                    tab.title = title;
                }
                self.publish_observed_if_changed(&mut st, changed);
            }
            PtyEvent::ControlChanged { controller, .. } => {
                if let Some(controller) = controller {
                    // A newer epoch is conclusive even if this notice arrived late.
                    if let Some(store) = self.attachments.lock().as_mut() {
                        store.invalidate_epoch(term, session_id, generation, pty_id, controller.epoch);
                    }
                } else {
                    // A release has no epoch; query the current lease rather than
                    // invalidating an upload opened since a delayed notice.
                    self.attachments.lease_changed.notify_one();
                }
                st.clients.retain(|client| {
                    let mode = if controller.is_some_and(|c| Some(c.conn_id) == client.term_conn_id)
                    {
                        "control"
                    } else {
                        "readonly"
                    };
                    let note = Notification::new(
                        "host.tab_control_changed",
                        json!({
                            "tab_id": session_id, "pty_id": pty_id, "mode": mode,
                            "control_epoch": controller.map_or(0, |c| c.epoch),
                        }),
                    );
                    let bytes = serde_json::to_vec(&note).expect("serializable");
                    encode_frame(CONTROL_CHANNEL, FrameKind::Data, &bytes)
                        .is_ok_and(|frame| client.tx.send(frame).is_ok())
                });
            }
            PtyEvent::ExternalInput {
                session_id,
                byte_len,
                from_session_id,
                from_host_id,
                is_remote,
                ..
            } => {
                let room_id = room.id.clone();
                let Some(activity) = st.activities.get_mut(&session_id) else {
                    return;
                };
                activity.activity_seq += 1;
                Self::activity_changed(&mut st, &room_id, &session_id);
                Self::notify(
                    &mut st,
                    "host.external_input",
                    json!(HostEvent::ExternalInput {
                        session_id: session_id.clone(),
                        pty_id,
                        run_generation: generation,
                        byte_len,
                        from_session_id,
                        from_host_id,
                        is_remote,
                    }),
                );
                self.audit("external_input", &session_id);
            }
            _ => {}
        }
    }

    async fn finish_exit(
        &self,
        term: &TermConn,
        tab: &TabRecord,
        result: PtyKillResult,
        close: bool,
    ) -> Result<TabCloseResult, RpcError> {
        {
            let mut st = self.lock();
            st.revoke_browser_children(&tab.id, tab.run_generation);
            st.ops.services.revoke_run(&tab.id, tab.run_generation);
            st.prune_services();
            let (room, _) = find_tab(&st.catalog, &tab.id)?;
            let room_id = room.id.clone();
            let background = room.kind == RoomKind::Background;
            if background {
                st.activities.remove(&tab.id);
                Self::notify(
                    &mut st,
                    "host.session_exited",
                    json!(HostEvent::SessionExited {
                        session_id: tab.id.clone(),
                        room_id,
                        run_generation: tab.run_generation,
                        exit_code: result.exit_code,
                    }),
                );
            }
        }
        let mut browser_live = self.browser_live.lock().await;
        let (saved, removed_room, room_id, clean_browser) = {
            let mut st = self.lock();
            let (r, t) = tab_position(&st.catalog, &tab.id)?;
            let deleting_room = st.ops.in_flight_room_deletes.contains(&st.catalog.rooms[r].id);
            let room = &mut st.catalog.rooms[r];
            let background = room.kind == RoomKind::Background;
            let room_id = room.id.clone();
            let mut removed_room = false;
            if close || background {
                remove_room_tab(room, t);
                if !deleting_room && room.tabs.is_empty() && !background && room.name.is_none() && room.icon.is_none() {
                    st.catalog.rooms.remove(r);
                    removed_room = true;
                }
            } else {
                let tab = &mut room.tabs[t];
                tab.pty_id = None;
                tab.runtime = TabRuntimeState::Exited {
                    status: exit_status(&result),
                };
            }
            if close || background {
                st.activities.remove(&tab.id);
            } else {
                record_exit_activity(&mut st, &tab.id, result.exit_code);
            }
            let mut catalog = st.catalog.clone();
            let private_saved = self.prune_resume(&mut st, &mut catalog);
            st.catalog = catalog;
            let saved = self.publish_observed(&mut st);
            let clean_browser = removed_room && saved.is_ok();
            if clean_browser {
                self.remove_browser_tabs(&room_id);
            }
            if !close && !background {
                Self::activity_changed(&mut st, &room_id, &tab.id);
            }
            st.tokens.revoke(&tab.id, tab.run_generation);
            self.supersede_live_agent();
            self.audit(
                if close {
                    "session_close"
                } else {
                    "session_exit"
                },
                &tab.id,
            );
            let saved = saved.and(private_saved);
            if !close || saved.is_ok() {
                self.reap_attachments(&st, term, tab);
            }
            (saved, removed_room, room_id, clean_browser)
        };
        if clean_browser { browser_live.remove_room(self, &room_id).await; }
        saved.map(|()| TabCloseResult { removed_room })
    }

    fn begin_request<T: DeserializeOwned>(
        &self,
        method: &'static str,
        scope: &str,
        key: Option<String>,
    ) -> Result<(Option<Guard<'_>>, Option<T>), RpcError> {
        let Some(key) = key else {
            return Ok((None, None));
        };
        let key = (method, scope.to_owned(), key);
        let mut st = self.lock();
        match st.ops.idempotency.get(&key) {
            Some(Some(result)) => Ok((
                None,
                Some(serde_json::from_value(result.clone()).map_err(internal)?),
            )),
            Some(None) => Err(conflict("idempotent request is already in flight")),
            None => {
                st.ops.idempotency.insert(key.clone(), None);
                Ok((Some(Guard(self, Reservation::Request(key))), None))
            }
        }
    }

    fn reserve_create(
        &self,
        target: &CreateTarget,
        new_tab_id: &str,
        visible_only: bool,
    ) -> Result<Guard<'_>, RpcError> {
        let mut st = self.lock();
        let id = target.id();
        st.ops.check_room_delete(id)?;
        let room = st.catalog.rooms.iter().find(|r| r.id == id);
        if matches!(
            target,
            CreateTarget::Existing(_) | CreateTarget::Split { .. }
        ) && room.is_none()
        {
            return Err(room_not_found());
        }
        if visible_only && room.is_some_and(|room| !plugin_room_visible(room)) {
            return Err(room_not_found());
        }
        let count = st.ops.in_flight_creates.get(id).copied().unwrap_or(0);
        let limit = if room.is_some_and(|r| r.kind == RoomKind::Background)
            || matches!(target, CreateTarget::Background(_))
        {
            MAX_BACKGROUND_TABS
        } else {
            MAX_TABS_PER_ROOM
        };
        if room.map_or(0, |r| r.tabs.len()) + count >= limit {
            return Err(tab_limit());
        }
        if let Some(room) = room {
            target.split_layout(room, new_tab_id)?;
        }
        *st.ops.in_flight_creates.entry(id.to_owned()).or_default() += 1;
        Ok(Guard(self, Reservation::Create(id.to_owned())))
    }

    fn reserve_lifecycle(
        &self,
        id: &str,
        visible_only: bool,
        restart: bool,
    ) -> Result<(Guard<'_>, RoomId, TabRecord), RpcError> {
        self.reserve_checked_lifecycle(id, visible_only, restart, None)
    }

    fn reserve_checked_lifecycle(
        &self,
        id: &str,
        visible_only: bool,
        restart: bool,
        overlay_generation: Option<u64>,
    ) -> Result<(Guard<'_>, RoomId, TabRecord), RpcError> {
        let mut st = self.lock();
        let (room, tab) = if visible_only {
            plugin_visible_tab(&st.catalog, id)
                .ok_or_else(|| RpcError::session_not_found("session not found"))?
        } else {
            find_tab(&st.catalog, id)?
        };
        if busy(&st.ops, id) || (is_overlay(tab) && st.ops.spawning.contains_key(&(tab.id.clone(), tab.run_generation))) {
            return Err(conflict("session lifecycle operation in flight"));
        }
        if let Some(generation) = overlay_generation {
            check_overlay(tab, generation)?;
        } else if is_overlay(tab) {
            return Err(conflict(if restart {
                "an overlay cannot be restarted"
            } else {
                "use plugin_overlay_close to terminate an overlay"
            }));
        }
        let (room_id, tab) = (room.id.clone(), tab.clone());
        let reservation = if restart {
            st.ops.in_flight_restarts.insert(id.to_owned());
            Reservation::Restart(id.to_owned())
        } else {
            st.ops.in_flight_closes.insert(id.to_owned());
            Reservation::Close(id.to_owned())
        };
        st.prune_services();
        st.revoke_browser_foreground(&tab.id, tab.run_generation);
        self.supersede_live_agent();
        Ok((Guard(self, reservation), room_id, tab))
    }

    async fn kill(term: &TermConn, pty_id: u32) -> Result<PtyKillResult, RpcError> {
        match term.call("pty.kill", json!(PtyKillParams { pty_id })).await {
            Err(e) if e.data.kind == ErrorKind::NotFound => Ok(PtyKillResult {
                exit_code: None,
                signal: None,
            }),
            result => result,
        }
    }

    async fn compensate_spawn(&self, term: &TermConn, tab: &TabRecord) {
        self.lock().tokens.revoke(&tab.id, tab.run_generation);
        if Self::kill_spawn(term, tab, tab.pty_id).await.is_ok() {
            self.clear_overlay_intent(tab);
            return;
        }
        // A disconnected Core may have handed the new PTY to its replacement.
        // Resolve by session/generation there; numeric PTY IDs may be reused.
        if let Ok(next) = TermConn::connect(&self.paths, "host-compensation").await
            && next.hello.server_id == self.host_id
            && Self::kill_spawn(&next, tab, None).await.is_ok()
        {
            self.clear_overlay_intent(tab);
            return;
        }
        self.audit("spawn_compensation_failed", &tab.id);
    }

    fn clear_overlay_intent(&self, tab: &TabRecord) {
        if !is_overlay(tab) {
            return;
        }
        let mut st = self.lock();
        if let Ok((r, t)) = tab_position(&st.catalog, &tab.id) {
            remove_room_tab(&mut st.catalog.rooms[r], t);
            let _ = self.publish_observed(&mut st);
        }
    }

    async fn kill_spawn(
        term: &TermConn,
        tab: &TabRecord,
        pty_id: Option<u32>,
    ) -> Result<PtyKillResult, RpcError> {
        let pty_id = match pty_id {
            Some(id) => Some(id),
            None => {
                let live: PtyListResult = term.call("pty.list", json!({})).await?;
                live.ptys
                    .into_iter()
                    .find(|p| p.session_id == tab.id && p.run_generation == tab.run_generation)
                    .map(|p| p.pty_id)
            }
        };
        match pty_id {
            Some(pty_id) => Self::kill(term, pty_id).await,
            None => Ok(PtyKillResult { exit_code: None, signal: None }),
        }
    }

    async fn spawn(
        &self,
        term: &TermConn,
        room_id: &str,
        tab: &mut TabRecord,
        cwd: Option<String>,
        plugin: Option<PluginLaunch>,
        ((cols, rows), default_size): ((u16, u16), bool),
    ) -> Result<(), RpcError> {
        if plugin.is_none()
            && let Some(dir) = &cwd
            && (!Path::new(dir).is_absolute() || !Path::new(dir).is_dir())
        {
            return Err(RpcError::invalid_params(
                "cwd must be an existing absolute directory on this host",
            ));
        }
        let (mut argv, mut env) = match &tab.executor {
            ExecutorSpec::DefaultShell => (None, Default::default()),
            ExecutorSpec::Command { argv, env } => {
                if argv.is_empty() {
                    return Err(RpcError::invalid_params("executor command argv is empty"));
                }
                (Some(argv.clone()), env.clone())
            }
        };
        let (cwd, auth_policy) = if let Some(plugin) = plugin {
            if let Some(program) = plugin.program {
                argv.as_mut().expect("validated plugin command")[0] = program;
            }
            if let Some(context) = cwd {
                env.insert("DDG_PLUGIN_CONTEXT_CWD".into(), context);
            }
            (Some(plugin.root), SpawnAuthPolicy::NoSessionBridge)
        } else {
            env.extend(self.spawn_session_env(&mut self.lock(), tab, room_id)?);
            (cwd, SpawnAuthPolicy::default())
        };
        let result: Result<PtySpawnResult, RpcError> = term
            .call(
                "pty.spawn",
                json!(PtySpawnParams {
                    session_id: tab.id.clone(),
                    run_generation: tab.run_generation,
                    cols,
                    rows,
                    default_size: default_size
                        && term.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1),
                    cwd,
                    argv,
                    env: Some(env),
                    auth_policy,
                }),
            )
            .await;
        match result {
            Ok(spawned) => {
                tab.pty_id = Some(spawned.pty_id);
                tab.runtime = TabRuntimeState::Running {
                    pty_id: spawned.pty_id,
                    pid: spawned.pid,
                };
                Ok(())
            }
            Err(e) => {
                self.compensate_spawn(term, tab).await;
                Err(e)
            }
        }
    }

    fn spawn_session_env(
        &self, st: &mut HostState, tab: &TabRecord, room_id: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, RpcError> {
        let token = st.tokens.issue(&tab.id, tab.run_generation)?;
        Ok(SESSION_ENV_KEYS.into_iter().map(str::to_owned).zip([
            tab.id.clone(), room_id.to_owned(), self.host_id.clone(),
            self.paths.host_sock.to_string_lossy().into_owned(),
            self.paths.terminal_sock.to_string_lossy().into_owned(), token,
        ]).collect())
    }

    async fn plugin_launch(
        &self, term: &TermConn, tab: &TabRecord, cwd: Option<&str>,
    ) -> Result<Option<PluginLaunch>, RpcError> {
        let Some(origin) = tab.plugin_origin.clone() else { return Ok(None) };
        let plugins = self.plugins.clone();
        let root = tokio::task::spawn_blocking(move || plugins.execution_root(&origin))
            .await.map_err(internal)?
            .map_err(|e| RpcError::with_code(ErrorKind::PermissionDenied, "plugin_revoked", e, None))?;
        let root = root.canonicalize().map_err(internal)?
            .into_os_string().into_string().map_err(|_| RpcError::invalid_params("non-UTF-8 plugin directory"))?;
        if cwd.is_some_and(|dir| !Path::new(dir).is_absolute() || !Path::new(dir).is_dir()) {
            return Err(RpcError::invalid_params("plugin context must be an existing absolute directory"));
        }
        validate_launch(&tab.executor, tab.agent_profile.as_deref())?;
        let mut resolved_program = None;
        if let ExecutorSpec::Command { argv, .. } = &tab.executor {
            if argv.iter().any(|arg| arg.contains('\0')) {
                return Err(RpcError::invalid_params("executor argv contains NUL"));
            }
            let program = argv.first().filter(|s| !s.is_empty() && !s.contains('\0'))
                .ok_or_else(|| RpcError::invalid_params("executor command argv is empty or invalid"))?;
            // Path-qualified commands must resolve inside the approved root.
            if program.starts_with(['/', '\\']) || program.as_bytes().get(1) == Some(&b':')
                || program.split(['/', '\\']).any(|part| part == "..")
            {
                return Err(RpcError::invalid_params("plugin entry point must be package-relative or a PATH command"));
            }
            if program.contains(['/', '\\']) {
                let resolved = Path::new(&root).join(program).canonicalize().map_err(internal)?;
                if !resolved.is_file() || !resolved.starts_with(&root) {
                    return Err(RpcError::invalid_params("plugin command is outside the approved package"));
                }
                resolved_program = Some(resolved.into_os_string().into_string()
                    .map_err(|_| RpcError::invalid_params("non-UTF-8 plugin entry point"))?);
            }
        }
        // Core only advertises this feature when its connected Holder supports it.
        if !term.supports_feature(FEATURE_NO_SESSION_BRIDGE_V1) {
            return Err(RpcError::with_code(ErrorKind::Unavailable, "terminal_server_upgrade_required",
                "Core and Holder must support no_session_bridge_v1", None));
        }
        Ok(Some(PluginLaunch { root, program: resolved_program }))
    }

    fn spawning(&self, tab: &TabRecord) -> Guard<'_> {
        let (tx, _) = watch::channel(());
        self.lock()
            .ops
            .spawning
            .insert((tab.id.clone(), tab.run_generation), tx);
        Guard(self, Reservation::Spawn(tab.id.clone(), tab.run_generation))
    }

    async fn create(
        &self,
        target: CreateTarget,
        tab: TabRecord,
        size: (u16, u16),
        default_size: bool,
        visible_only: bool,
    ) -> Result<RoomRecord, RpcError> {
        self.create_checked(target, tab, size, default_size, visible_only, None, |_| Ok(())).await
    }

    async fn create_checked(
        &self,
        target: CreateTarget,
        mut tab: TabRecord,
        size: (u16, u16),
        default_size: bool,
        visible_only: bool,
        service_parent: Option<TabRecord>,
        before_spawn: impl FnOnce(&HostState) -> Result<(), RpcError>,
    ) -> Result<RoomRecord, RpcError> {
        let _create = self.reserve_create(&target, &tab.id, visible_only)?;
        let event = if matches!(target, CreateTarget::Split { .. }) {
            "tab_split"
        } else {
            "session_create"
        };
        let term = self.term()?;
        let _spawning = self.spawning(&tab);
        let cwd = tab.space_cwd.clone();
        let root = self.plugin_launch(&term, &tab, cwd.as_deref()).await?;
        {
            let mut st = self.lock();
            before_spawn(&st)?;
            if let CreateTarget::Background(id) = &target
                && is_overlay(&tab)
            {
                // Persist ownership before the Holder can accept the spawn.
                ensure_current_term(&st, &term)?;
                let mut catalog = st.catalog.clone();
                if let Some(room) = catalog.rooms.iter_mut().find(|room| &room.id == id) {
                    append_room_tab(room, tab.clone());
                } else {
                    let mut room = CreateTarget::Background(id.clone()).new_room(None)?;
                    room.tabs.push(tab.clone());
                    catalog.rooms.push(room);
                }
                self.commit(&mut st, catalog)?;
            }
        }
        self.spawn(&term, target.id(), &mut tab, cwd, root, (size, default_size))
            .await?;
        let result = (|| {
            let mut st = self.lock();
            ensure_current_term(&st, &term)?;
            let mut catalog = st.catalog.clone();
            let room = if let Some(room) = catalog.rooms.iter_mut().find(|r| r.id == target.id()) {
                // The anchor or its depth may have changed while spawning.
                if is_overlay(&tab) {
                    let pending = room.tabs.iter_mut().find(|t| t.id == tab.id)
                        .ok_or_else(|| conflict("overlay reservation lost"))?;
                    *pending = tab.clone();
                } else if let Some(layout) = target.split_layout(room, &tab.id)? {
                    let CreateTarget::Split { anchor, .. } = &target else {
                        unreachable!("only splits produce a layout");
                    };
                    tab.worktree_scope = room.tabs.iter().find(|t| t.id == *anchor)
                        .expect("validated split anchor").worktree_scope.clone();
                    room.layout = Some(layout);
                    room.tabs.push(tab.clone());
                } else {
                    append_room_tab(room, tab.clone());
                }
                room.clone()
            } else {
                if is_overlay(&tab) {
                    return Err(conflict("overlay reservation lost"));
                }
                let mut room = target.new_room(tab.space_cwd.as_deref())?;
                room.tabs.push(tab.clone());
                catalog.rooms.push(room.clone());
                room
            };
            self.commit(&mut st, catalog)?;
            st.ops.services.capture_root(&tab);
            if let Some(parent) = &service_parent {
                st.record_service_child(&tab, parent);
            }
            st.activities.insert(tab.id.clone(), blank_activity(&tab));
            Self::activity_changed(&mut st, &room.id, &tab.id);
            Ok(room)
        })();
        if result.is_err() {
            self.compensate_spawn(&term, &tab).await;
        } else {
            self.audit(event, &tab.id);
        }
        result
    }

    pub async fn room_create(
        &self,
        params: RoomCreateParams,
    ) -> Result<RoomCreateResult, RpcError> {
        self.room_create_from_plugin(params, None).await
    }

    pub async fn room_create_from_plugin(
        &self,
        params: RoomCreateParams,
        origin: Option<PluginTabOrigin>,
    ) -> Result<RoomCreateResult, RpcError> {
        validate_launch(&params.executor, params.agent_profile.as_deref())?;
        let scope = plugin_request_scope(origin.as_ref());
        let (request, cached) = self.begin_request("room_create", &scope, params.request_id)?;
        if let Some(result) = cached {
            return Ok(result);
        }
        let target = CreateTarget::Standard {
            id: generate_room_id().map_err(internal)?,
            name: params.name,
        };
        let cwd = with_home_default(params.space_cwd, params.default_home_cwd)?;
        let mut tab = new_tab(
            cwd,
            params.executor,
            None,
            params.agent_profile,
            None,
        )?;
        tab.plugin_origin = origin;
        let room = self
            .create(
                target,
                tab,
                (params.cols, params.rows),
                params.default_size,
                true,
            )
            .await?;
        let result = RoomCreateResult { room };
        if let Some(request) = request {
            request.cache(json!(&result));
        }
        Ok(result)
    }

    pub(crate) fn plan_room_update(&self, room_id: &str) -> Result<RoomUpdatePlan, RpcError> {
        let st = self.lock();
        st.ops.check_room_delete(room_id)?;
        let room = icon_room(&st.catalog, room_id)?;
        Ok(RoomUpdatePlan {
            seq: st.seq,
            catalog: st.catalog.clone(),
            notice: st.reset_notice.clone(),
            room,
        })
    }

    pub(crate) fn stage_room_update(
        &self,
        mut plan: RoomUpdatePlan,
        params: &RoomUpdateParams,
    ) -> Result<StagedRoomUpdate, RpcError> {
        let room = &mut plan.catalog.rooms[plan.room];
        if let Some(RoomNamePatch::Set { name }) = &params.name {
            room.name = display_name(name.clone());
        }
        let upload = match &params.icon {
            Some(RoomIconPatch::Set { mime, data_b64 }) => {
                let (meta, bytes) = room_icons::decode(mime, data_b64)?;
                room.icon = Some(meta.clone());
                Some((meta, bytes))
            }
            Some(RoomIconPatch::Clear) => {
                room.icon = None;
                None
            }
            _ => None,
        };
        room_icons::check_quota(&plan.catalog)?;
        plan.catalog
            .validate()
            .map_err(|_| RpcError::invalid_params("invalid updated room"))?;
        let blob = upload
            .map(|(meta, bytes)| {
                PrivateDir::open(&self.paths.state_dir, true)
                    .map_err(storage_error)?
                    .stage(&meta, &bytes)
            })
            .transpose()?;
        let bytes = catalog_bytes(&plan.catalog, plan.notice.as_ref()).map_err(storage_error)?;
        let catalog_file =
            StagedCatalog::new(&self.paths.catalog_file, &bytes).map_err(storage_error)?;
        Ok(StagedRoomUpdate { plan, catalog_file, blob })
    }

    /// The slow preparation is cancellable. Only this final, synchronous
    /// commit can publish the staged catalog, after checking its live revision.
    pub(crate) fn finish_room_update(
        &self,
        mut staged: StagedRoomUpdate,
        check_operator: impl Fn() -> Result<(), RpcError>,
    ) -> Result<Option<RoomUpdateResult>, RpcError> {
        let mut st = self.lock();
        check_operator()?;
        st.ops.check_room_delete(&staged.plan.catalog.rooms[staged.plan.room].id)?;
        if st.seq != staged.plan.seq {
            return Ok(None);
        }
        let room = staged.plan.catalog.rooms[staged.plan.room].clone();
        let mut rollback = None;
        if let Some(blob) = &mut staged.blob {
            let mut keep = room_icons::refs(&st.catalog);
            keep.extend(st.persisted_icon_refs.iter().cloned());
            let installed = blob.install(&self.paths.state_dir)?;
            if installed && !keep.contains(&room.icon.as_ref().expect("upload metadata").sha256) {
                rollback = Some(blob);
            }
        }
        let commit = staged.catalog_file.install(&self.paths.state_dir, check_operator);
        if let Err(error) = commit {
            if let Some(blob) = rollback {
                blob.rollback();
            }
            return Err(error);
        }
        self.finish_commit(&mut st, staged.plan.catalog);
        self.audit("room_update", &room.id);
        Ok(Some(RoomUpdateResult { room, catalog_seq: st.seq }))
    }

    pub(crate) fn room_icon_meta(&self, params: &RoomIconGetParams) -> Result<RoomIconMeta, RpcError> {
        let st = self.lock();
        let room = &st.catalog.rooms[icon_room(&st.catalog, &params.room_id)?];
        if !is_room_icon_sha256(&params.sha256) {
            return Err(RpcError::invalid_params("invalid room icon digest"));
        }
        room.icon
            .as_ref()
            .filter(|icon| icon.sha256 == params.sha256)
            .cloned()
            .ok_or_else(room_icons::missing)
    }

    pub(crate) fn room_icon_read(&self, icon: RoomIconMeta) -> Result<RoomIconGetResult, RpcError> {
        let bytes = PrivateDir::get(&self.paths.state_dir, &icon)?;
        Ok(RoomIconGetResult {
            icon,
            data_b64: encode_base64(&bytes),
        })
    }

    pub fn room_rename(&self, params: RoomRenameParams) -> Result<RoomRenameResult, RpcError> {
        self.room_rename_with_visibility(params, false)
    }

    pub(crate) fn room_rename_with_visibility(
        &self,
        params: RoomRenameParams,
        visible_only: bool,
    ) -> Result<RoomRenameResult, RpcError> {
        let mut st = self.lock();
        st.ops.check_room_delete(&params.room_id)?;
        let mut catalog = st.catalog.clone();
        let room = catalog
            .rooms
            .iter_mut()
            .find(|r| r.id == params.room_id && (!visible_only || plugin_room_visible(r)))
            .ok_or_else(room_not_found)?;
        ensure_visible(room)?;
        room.name = display_name(params.name);
        let room = room.clone();
        self.commit(&mut st, catalog)?;
        self.audit("room_rename", &room.id);
        Ok(RoomRenameResult { room })
    }

    pub fn tab_rename(&self, params: TabRenameParams) -> Result<TabRenameResult, RpcError> {
        let mut st = self.lock();
        let mut catalog = st.catalog.clone();
        let (r, index) = tab_position(&catalog, &params.tab_id)?;
        let room = &mut catalog.rooms[r];
        ensure_visible(room)?;
        room.tabs[index].name = display_name(params.name);
        let tab = room.tabs[index].clone();
        self.commit(&mut st, catalog)?;
        self.audit("tab_rename", &tab.id);
        Ok(TabRenameResult { tab })
    }

    pub fn room_set_layout(
        &self,
        params: RoomSetLayoutParams,
    ) -> Result<RoomSetLayoutResult, RpcError> {
        let mut st = self.lock();
        st.ops.check_room_delete(&params.room_id)?;
        let mut catalog = st.catalog.clone();
        let room = catalog
            .rooms
            .iter_mut()
            .find(|r| r.id == params.room_id)
            .ok_or_else(room_not_found)?;
        ensure_visible(room)?;
        if let Some(layout) = &params.layout {
            layout
                .validate_for_tabs(&room.tabs)
                .map_err(|err| {
                    if err == ddg_agents_proto::rpc::error_code::INVALID_LAYOUT_SCOPE {
                        RpcError::invalid_layout_scope("split group mixes worktree scopes")
                    } else {
                        RpcError::invalid_params(err)
                    }
                })?;
        }
        room.layout = params.layout;
        normalize_layout(room);
        let room = room.clone();
        self.commit(&mut st, catalog)?;
        self.audit("room_set_layout", &room.id);
        Ok(RoomSetLayoutResult { room })
    }

    fn create_target(&self, room_id: Option<RoomId>) -> Result<CreateTarget, RpcError> {
        Ok(match room_id {
            Some(id) => CreateTarget::Existing(id),
            None => CreateTarget::Background(
                background_room_id(self.host_id.get(..12).unwrap_or(&self.host_id))
                    .map_err(internal)?,
            ),
        })
    }

    pub async fn tab_create(&self, params: TabCreateParams) -> Result<TabCreateResult, RpcError> {
        self.tab_create_from_plugin(params, None).await
    }

    pub async fn tab_create_from_plugin(
        &self,
        params: TabCreateParams,
        origin: Option<PluginTabOrigin>,
    ) -> Result<TabCreateResult, RpcError> {
        if params.source_tab_id.is_some() && (params.background || params.room_id.is_none()) {
            return Err(RpcError::invalid_params("source_tab_id requires a visible room_id"));
        }
        let visible_only = origin.is_some();
        if visible_only && params.name.is_some() {
            return Err(RpcError::permission_denied("plugins cannot set tab name"));
        }
        if visible_only && params.worktree_scope.is_some() {
            return Err(RpcError::permission_denied("plugins cannot create scoped tabs"));
        }
        if visible_only && (params.background || params.room_id.is_none()) {
            return Err(RpcError::permission_denied(
                "plugins cannot create background tabs",
            ));
        }
        if params.background && params.room_id.is_some() {
            return Err(RpcError::invalid_params(
                "background cannot be combined with room_id",
            ));
        }
        if visible_only
            && !self
                .lock()
                .catalog
                .rooms
                .iter()
                .any(|room| Some(&room.id) == params.room_id.as_ref() && plugin_room_visible(room))
        {
            return Err(room_not_found());
        }
        validate_launch(&params.executor, params.agent_profile.as_deref())?;
        let scope = plugin_request_scope(origin.as_ref());
        let (request, cached) = self.begin_request("tab_create", &scope, params.request_id)?;
        if let Some(result) = cached {
            return Ok(result);
        }
        let source = if let Some(source_id) = &params.source_tab_id {
            let st = self.lock();
            let (room, tab) = if visible_only {
                plugin_visible_tab(&st.catalog, source_id)
                    .ok_or_else(|| RpcError::session_not_found("session not found"))?
            } else {
                let (room, tab) = find_tab(&st.catalog, source_id)?;
                ensure_visible(room)?;
                (room, tab)
            };
            if params.room_id.as_ref() != Some(&room.id) {
                return Err(RpcError::invalid_params("source_tab_id must belong to target room"));
            }
            let launch_cwd = tab.space_cwd.clone();
            if tab.plugin_origin.is_some() {
                // The plugin process runs in its package, not the user's launch context.
                Some((None, None, None, launch_cwd))
            } else {
                let pid = match tab.runtime {
                    TabRuntimeState::Running { pid, .. } => Some(pid),
                    _ => None,
                };
                let foreground = st
                    .activities
                    .get(source_id)
                    .filter(|activity| activity.run_generation == tab.run_generation)
                    .and_then(|activity| activity.foreground.as_ref())
                    .map(|hint| hint.pid);
                Some((pid, foreground, tab.last_cwd.clone(), launch_cwd))
            }
        } else {
            None
        };
        let scoped = params.worktree_scope.is_some();
        let cwd = params.space_cwd.or_else(|| {
            if scoped {
                return None;
            }
            let (pid, foreground, last, launch) = source?;
            let live = pid.and_then(|pid| query_live_process_cwd(pid, foreground));
            reconcile_tab_cwd(live, last, launch)
        });
        let cwd = with_home_default(cwd, params.default_home_cwd && !scoped)?;
        let explicit_room = params.room_id.is_some();
        let target = self.create_target(params.room_id)?;
        let mut tab = new_tab(
            cwd,
            params.executor,
            params.title,
            params.agent_profile,
            params.name,
        )?;
        tab.plugin_origin = origin;
        let _gate = self.prepare_worktree_tab(&target, &mut tab, params.worktree_scope).await?;
        let mut room = self
            .create(
                target,
                tab,
                (params.cols, params.rows),
                params.default_size,
                explicit_room,
            )
            .await?;
        let result = TabCreateResult {
            tab: room.tabs.pop().expect("created tab"),
        };
        if let Some(request) = request {
            request.cache(json!(&result));
        }
        Ok(result)
    }

    pub async fn tab_split(&self, params: TabSplitParams) -> Result<TabSplitResult, RpcError> {
        let ratio_bp = params.ratio_bp.unwrap_or(DEFAULT_SPLIT_RATIO_BP);
        if !(MIN_SPLIT_RATIO_BP..=MAX_SPLIT_RATIO_BP).contains(&ratio_bp) {
            return Err(RpcError::invalid_params(format!(
                "ratio_bp must be in {MIN_SPLIT_RATIO_BP}..={MAX_SPLIT_RATIO_BP}"
            )));
        }
        validate_launch(&params.executor, params.agent_profile.as_deref())?;
        let (request, cached) = self.begin_request("tab_split", "operator", params.request_id)?;
        if let Some(result) = cached {
            return Ok(result);
        }
        let (room_id, cwd) = {
            let st = self.lock();
            let (room, anchor) = find_tab(&st.catalog, &params.anchor_tab_id)?;
            ensure_visible(room)?;
            let cwd = params
                .space_cwd
                .or_else(|| anchor.last_cwd.clone().or_else(|| anchor.space_cwd.clone()));
            (room.id.clone(), cwd)
        };
        let mut tab = new_tab(cwd, params.executor, params.title, params.agent_profile, None)?;
        if params.as_child {
            tab.parent_session_id = Some(params.anchor_tab_id.clone());
        }
        let target = CreateTarget::Split {
            room_id,
            anchor: params.anchor_tab_id,
            axis: params.axis,
            ratio_bp,
        };
        let room = self
            .create(
                target,
                tab,
                (params.cols, params.rows),
                params.default_size,
                true,
            )
            .await?;
        let tab = room.tabs.last().expect("created tab").clone();
        let result = TabSplitResult { room, tab };
        if let Some(request) = request {
            request.cache(json!(&result));
        }
        Ok(result)
    }

    pub async fn tab_screen(
        &self,
        params: TabScreenParams,
    ) -> Result<SessionScreenResult, RpcError> {
        self.read_screen(SessionReadScreenParams {
            session_id: params.tab_id,
            lines: params.lines,
            max_bytes: params.max_bytes,
        })
        .await
    }

    pub async fn tab_write(&self, params: TabWriteParams) -> Result<SessionWriteResult, RpcError> {
        let input = SessionWriteInputParams {
                session_id: params.tab_id,
                data_b64: params.data_b64,
                expect_run_generation: params.expect_run_generation,
                from_session_id: "operator".into(),
                from_host_id: self.host_id.clone(),
                is_remote: false,
        };
        let Some(pid) = params.expect_agent_pid else {
            return self.write_input(input, "tab_write").await;
        };
        let term;
        let pending = {
            let st = self.lock();
            let wire = guarded_agent_params(&st, input)?;
            if wire["guarded_agent"]["foreground_pid"] != pid {
                return Err(conflict("target agent changed"));
            }
            self.audit("tab_write", "operator");
            term = st.term.clone();
            term.begin_call::<SessionWriteResult>("session.write_input", wire)?
        };
        pending.await
    }

    pub fn tab_move(&self, params: TabMoveParams) -> Result<SessionMoveResult, RpcError> {
        let result = self.move_tab(&params.tab_id, params.target)?;
        self.audit("tab_move", &params.tab_id);
        Ok(result)
    }

    pub fn lookup_tab_any(&self, tab_id: &str) -> Result<TabRecord, RpcError> {
        let st = self.lock();
        let (_, tab) = find_tab(&st.catalog, tab_id)?;
        Ok(tab.clone())
    }

    pub async fn tab_close_with_visibility(
        &self,
        params: TabCloseParams,
        visible_only: bool,
    ) -> Result<TabCloseResult, RpcError> {
        let scope = if visible_only { "plugin" } else { "operator" };
        self.tab_close_scoped(params, scope, visible_only).await
    }

    pub(crate) async fn tab_close_from_plugin(
        &self,
        params: TabCloseParams,
        instance_gen: u64,
    ) -> Result<TabCloseResult, RpcError> {
        let scope = format!("plugin:{instance_gen}:{}", params.tab_id);
        self.tab_close_scoped(params, &scope, true).await
    }

    async fn tab_close_scoped(
        &self,
        params: TabCloseParams,
        scope: &str,
        visible_only: bool,
    ) -> Result<TabCloseResult, RpcError> {
        let (request, cached) = self.begin_request("tab_close", scope, params.request_id)?;
        if let Some(result) = cached {
            return Ok(result);
        }
        let result = self.close(&params.tab_id, visible_only).await?;
        if let Some(request) = request {
            request.cache(json!(&result));
        }
        Ok(result)
    }

    async fn close(&self, id: &str, visible_only: bool) -> Result<TabCloseResult, RpcError> {
        let (_close, _, tab) = self.reserve_lifecycle(id, visible_only, false)?;
        self.close_reserved(&tab).await
    }

    pub async fn tab_close_cascade(
        self: &Arc<Self>,
        params: TabCloseCascadeParams,
    ) -> Result<TabCloseCascadeResult, RpcError> {
        if params.request_id.trim().is_empty() || params.request_id.len() > 256 {
            return Err(RpcError::invalid_params(
                "request_id must be non-empty and at most 256 bytes",
            ));
        }
        if params.host_id != self.host_id {
            return Err(conflict("host identity mismatch"));
        }
        if params.parent.run_generation == 0 {
            return Err(RpcError::invalid_params("parent run_generation must be >= 1"));
        }

        let request_id = params.request_id.clone();
        let (mut batch, parent, mut outcomes, descendants) = {
            let mut st = self.lock();
            if let Some(result) = st.ops.close_cascade_requests.replay(&params) {
                return result;
            }
            let (_, parent) = find_tab(&st.catalog, &params.parent.tab_id)?;
            if parent.plugin_origin.is_some() {
                return Err(conflict("cascade close requires a non-plugin parent"));
            }
            if close_batch_busy(&st.ops, parent) {
                return Err(conflict("session lifecycle operation in flight"));
            }
            if parent.run_generation != params.parent.run_generation {
                return Err(RpcError::generation_mismatch("parent run generation changed"));
            }
            if !running_close_target(parent) {
                return Err(conflict("parent session is no longer running"));
            }
            let parent = parent.clone();
            let (outcomes, descendants) = cascade_descendants(&st, [parent.id.as_str()], &self.host_id)?;
            let HostState { catalog, ops, .. } = &mut *st;
            ops.close_cascade_requests.admit(catalog, &params.parent)?;
            let remaining: HashMap<_, _> = descendants
                .iter()
                .map(|(_, _, tab)| tab)
                .chain(std::iter::once(&parent))
                .map(|tab| (tab.id.clone(), tab.clone()))
                .collect();
            ops.in_flight_closes.extend(remaining.keys().cloned());
            ops.close_cascade_requests.requests.insert(
                request_id.clone(), (params, CloseCascadeState::InFlight),
            );
            st.prune_services();
            let batch = CloseBatchGuard {
                host: self.clone(),
                term: st.term.clone(),
                request_id: request_id.clone(),
                namespace: CloseRequestNamespace::Cascade,
                remaining,
            };
            (batch, parent, outcomes, descendants)
        };

        let removed_room = match self.close_reserved_on(&batch.term, &parent).await {
            Ok(result) => {
                batch.release(&parent);
                result.removed_room
            }
            Err(mut error) => {
                let _ = batch.drain_exit(&parent).await;
                for (_, _, child) in &descendants {
                    let _ = batch.drain_exit(child).await;
                }
                self.lock().ops.close_cascade_requests.requests.get_mut(&request_id).unwrap().1 =
                    CloseCascadeState::Uncertain(bounded_cascade_error(error.message.clone()));
                error.message = format!(
                    "parent close outcome uncertain; no descendant close requests sent: {}",
                    error.message,
                );
                return Err(error);
            }
        };
        self.close_cascade_descendants(&mut batch, &mut outcomes, descendants, HashSet::new()).await;
        let result = TabCloseCascadeResult { removed_room, descendants: outcomes };
        self.lock().ops.close_cascade_requests.complete(request_id, result.clone());
        Ok(result)
    }

    async fn close_cascade_descendants(
        &self,
        batch: &mut CloseBatchGuard,
        outcomes: &mut [CascadeCloseOutcome],
        descendants: Vec<ReservedDescendant>,
        mut blocked_ancestors: HashSet<TabId>,
    ) {
        for (index, parent_id, child) in descendants {
            let blocked = blocked_ancestors.contains(&parent_id);
            let outcome = &mut outcomes[index];
            let result = if blocked {
                blocked_ancestors.insert(child.id.clone());
                match batch.drain_exit(&child).await {
                    Some(result) => result.map(|_| Some(CascadeSkipReason::AlreadyEnded)),
                    None => Ok(Some(CascadeSkipReason::AncestorFailed)),
                }
            } else if let Some(result) = batch.reconcile_deferred_exit(&child).await {
                result.map(|_| Some(CascadeSkipReason::AlreadyEnded))
            } else {
                match self.close_reserved_on(&batch.term, &child).await {
                    Ok(_) => {
                        batch.release(&child);
                        Ok(None)
                    }
                    Err(error) => {
                        let _ = batch.drain_exit(&child).await;
                        Err(error)
                    }
                }
            };
            match result {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    outcome.status = ChildCloseStatus::Skipped;
                    outcome.skip_reason = Some(reason);
                }
                Err(error) => {
                    blocked_ancestors.insert(child.id);
                    outcome.status = ChildCloseStatus::Failed;
                    outcome.error = Some(bounded_cascade_error(error.message));
                }
            }
        }
    }

    pub async fn room_delete(
        self: &Arc<Self>,
        params: RoomDeleteParams,
    ) -> Result<RoomDeleteResult, RpcError> {
        if params.request_id.trim().is_empty() || params.request_id.len() > 256 {
            return Err(RpcError::invalid_params("request_id must be non-empty and at most 256 bytes"));
        }
        if params.host_id != self.host_id {
            return Err(conflict("host identity mismatch"));
        }
        let room_id = params.room_id.clone();
        let request_id = params.request_id.clone();
        let (mut batch, roots, outcomes, descendants) = {
            let mut st = self.lock();
            if let Some((stored, state)) = st.ops.room_delete_requests.get(&request_id) {
                return if stored != &params {
                    Err(conflict("request_id already used with different parameters"))
                } else {
                    match state {
                        RoomDeleteState::InFlight => Err(conflict("idempotent request is already in flight")),
                        RoomDeleteState::Completed(result) => Ok(result.clone()),
                        RoomDeleteState::Uncertain => Err(conflict("previous room delete outcome uncertain")),
                    }
                };
            }
            st.ops.check_room_delete(&room_id)?;
            let room = st.catalog.rooms.iter().find(|room| room.id == room_id).ok_or_else(room_not_found)?;
            ensure_visible(room)?;
            let mut roots = room.tabs.clone();
            roots.sort_unstable_by(|a, b| a.id.cmp(&b.id));
            let mut expected: Vec<_> = params.expected_tab_ids.iter().collect();
            expected.sort_unstable();
            if !roots.iter().map(|tab| &tab.id).eq(expected) {
                return Err(RpcError::with_code(ErrorKind::Conflict, "room_membership_changed", "room membership changed", None));
            }
            if st.ops.in_flight_creates.contains_key(&room_id) || roots.iter().any(|tab| close_batch_busy(&st.ops, tab)) {
                return Err(conflict("session lifecycle operation in flight"));
            }
            let (outcomes, descendants) = cascade_descendants(&st, roots.iter()
                .filter(|tab| tab.plugin_origin.is_none() && running_close_target(tab))
                .map(|tab| tab.id.as_str()), &self.host_id)?;
            if st.ops.room_delete_requests.len() == CLOSE_CASCADE_CACHE_LIMIT {
                let evicted = st.ops.room_delete_finished.pop_front()
                    .ok_or_else(|| conflict("too many room deletes in flight"))?;
                st.ops.room_delete_requests.remove(&evicted);
            }
            let remaining: HashMap<_, _> = roots.iter().chain(descendants.iter().map(|(_, _, tab)| tab))
                .map(|tab| (tab.id.clone(), tab.clone())).collect();
            st.ops.in_flight_closes.extend(remaining.keys().cloned());
            st.ops.in_flight_room_deletes.insert(room_id.clone());
            st.ops.room_delete_requests.insert(request_id.clone(), (params, RoomDeleteState::InFlight));
            st.prune_services();
            let batch = CloseBatchGuard {
                host: self.clone(), term: st.term.clone(), request_id: request_id.clone(),
                namespace: CloseRequestNamespace::RoomDelete(room_id.clone()), remaining,
            };
            (batch, roots, outcomes, descendants)
        };
        let mut result = RoomDeleteResult {
            room_id: room_id.clone(), deleted: false, closed_tab_ids: Vec::new(),
            failed_tabs: Vec::new(), descendants: outcomes,
        };
        let mut blocked = HashSet::new();
        for tab in roots {
            match self.close_reserved_on(&batch.term, &tab).await {
                Ok(_) => {
                    batch.release(&tab);
                    result.closed_tab_ids.push(tab.id);
                }
                Err(error) => {
                    let _ = batch.drain_exit(&tab).await;
                    blocked.insert(tab.id.clone());
                    result.failed_tabs.push(RoomDeleteTabFailure { tab_id: tab.id, error: bounded_cascade_error(error.message) });
                }
            }
        }
        self.close_cascade_descendants(&mut batch, &mut result.descendants, descendants, blocked).await;
        let mut browser_live = self.browser_live.lock().await;
        {
            let mut st = self.lock();
            let room = st.catalog.rooms.iter().find(|room| room.id == room_id);
            if !result.failed_tabs.is_empty() || room.is_some_and(|room| !room.tabs.is_empty()) {
                let _ = self.publish_observed(&mut st);
            } else {
                if room.is_some() {
                    let mut catalog = st.catalog.clone();
                    catalog.rooms.retain(|room| room.id != room_id);
                    self.prune_resume(&mut st, &mut catalog)?;
                    self.commit(&mut st, catalog)?;
                }
                self.remove_browser_tabs(&room_id);
                self.audit("room_delete", &room_id);
                result.deleted = true;
            }
            st.ops.finish_room_delete_request(&request_id, RoomDeleteState::Completed(result.clone()));
        }
        if result.deleted { browser_live.remove_room(self, &room_id).await; }
        Ok(result)
    }

    async fn close_reserved(&self, tab: &TabRecord) -> Result<TabCloseResult, RpcError> {
        let term = self.lock().term.clone();
        self.close_reserved_on(&term, tab).await
    }

    async fn close_reserved_on(
        &self,
        term: &TermConn,
        tab: &TabRecord,
    ) -> Result<TabCloseResult, RpcError> {
        let result = if is_overlay(tab) {
            Self::kill_spawn(term, tab, None).await?
        } else if let Some(pty_id) = tab.pty_id {
            Self::kill(term, pty_id).await?
        } else {
            PtyKillResult {
                exit_code: None,
                signal: None,
            }
        };
        self.finish_exit(term, tab, result, true).await
    }

    pub async fn tab_restart_with_visibility(
        &self,
        params: TabRestartParams,
        visible_only: bool,
    ) -> Result<TabRestartResult, RpcError> {
        self.restart(
            &params.tab_id,
            visible_only,
            Some(((params.cols, params.rows), params.default_size)),
        )
        .await
        .map(|(_, tab)| TabRestartResult { tab })
    }

    async fn restart(
        &self,
        id: &str,
        visible_only: bool,
        size: Option<((u16, u16), bool)>,
    ) -> Result<(RoomRecord, TabRecord), RpcError> {
        let (_restart, room_id, old) = self.reserve_lifecycle(id, visible_only, true)?;
        let _plugin = if let Some(origin) = &old.plugin_origin {
            let lock = self.plugins.name_lock(origin_parts(origin).0);
            Some(if visible_only {
                // Reverse calls hold a generation read gate; management takes the name lock first.
                lock.try_lock_owned().map_err(|_| crate::admin::draining())?
            } else {
                lock.lock_owned().await
            })
        } else {
            None
        };
        let term = self.term()?;
        let mut tab = old.clone();
        tab.run_generation = tab
            .run_generation
            .checked_add(1)
            .ok_or_else(|| internal("run generation exhausted"))?;
        tab.pty_id = None;
        tab.resume = None;
        let cwd = if tab.plugin_origin.is_some() {
            tab.space_cwd.clone()
        } else {
            tab.space_cwd.clone().or(tab.last_cwd.clone())
        };
        let root = self.plugin_launch(&term, &tab, cwd.as_deref()).await?;
        let (size, default_size) = if let (None, Some(pty_id)) = (size, old.pty_id) {
            let live: PtyListResult = term.call("pty.list", json!({})).await?;
            live.ptys
                .iter()
                .find(|p| p.pty_id == pty_id)
                .map(|p| ((p.cols, p.rows), p.awaiting_initial_fit))
        } else {
            size
        }
        .unwrap_or(((80, 24), true));
        if let Some(pty_id) = old.pty_id {
            let result = Self::kill(&term, pty_id).await?;
            let mut st = self.lock();
            let (r, t) = tab_position(&st.catalog, id)?;
            let room = &mut st.catalog.rooms[r];
            let background = room.kind == RoomKind::Background;
            let old_tab = &mut room.tabs[t];
            old_tab.pty_id = None;
            old_tab.runtime = TabRuntimeState::Exited {
                status: exit_status(&result),
            };
            st.tokens.revoke(id, old.run_generation);
            if background {
                st.activities.remove(id);
            } else {
                record_exit_activity(&mut st, id, result.exit_code);
            }
            let _ = self.publish_observed(&mut st);
            if !background {
                Self::activity_changed(&mut st, &room_id, id);
            }
        }
        self.invalidate_binding(id)?;
        let _spawning = self.spawning(&tab);
        self.spawn(&term, &room_id, &mut tab, cwd, root, (size, default_size))
            .await?;
        let result = (|| {
            let mut st = self.lock();
            ensure_current_term(&st, &term)?;
            let mut catalog = st.catalog.clone();
            let (r, t) = tab_position(&catalog, id)?;
            // The alias and scope can change while spawning the replacement PTY.
            tab.name.clone_from(&catalog.rooms[r].tabs[t].name);
            tab.worktree_scope.clone_from(&catalog.rooms[r].tabs[t].worktree_scope);
            catalog.rooms[r].tabs[t] = tab.clone();
            let room = catalog.rooms[r].clone();
            self.commit(&mut st, catalog)?;
            self.reap_attachments(&st, &term, &old);
            st.ops.services.capture_root(&tab);
            st.activities.insert(tab.id.clone(), blank_activity(&tab));
            Self::activity_changed(&mut st, &room.id, id);
            Ok((room, tab.clone()))
        })();
        if result.is_err() {
            self.compensate_spawn(&term, &tab).await;
        } else {
            self.audit("session_restart", id);
        }
        result
    }

    pub fn authenticate_local(&self, params: &Value) -> Result<AuthenticatedCaller, RpcError> {
        let token = params["session_token"]
            .as_str()
            .ok_or_else(|| RpcError::token_invalid("session token required"))?;
        self.lock().tokens.verify(token)
    }

    pub fn is_plugin_pid(&self, pid: u32) -> bool {
        self.plugins.owns_pid(pid)
            || self.lock().catalog.rooms.iter().flat_map(|room| &room.tabs).any(|tab| {
                tab.plugin_origin.is_some()
                    && matches!(tab.runtime, TabRuntimeState::Running { pid: owner, .. } if owner == pid)
            })
    }

    pub async fn session_rpc(&self, method: &str, mut params: Value) -> Result<Value, RpcError> {
        let bridge = worktrees::bridge_method(method);
        let scoped_create = method == "host.session_create" && !params["worktree_scope"].is_null();
        let local = if bridge.is_some() || scoped_create {
            let st = self.lock();
            let token = params["session_token"].as_str()
                .ok_or_else(|| RpcError::token_invalid("session token required"))?;
            let local = st.tokens.verify(token)?;
            let (_, tab) = find_tab(&st.catalog, &local.session_id)
                .map_err(|_| RpcError::token_invalid("session token is not active"))?;
            if tab.run_generation != local.run_generation {
                return Err(RpcError::token_invalid("session token is not active"));
            }
            if tab.plugin_origin.is_some() {
                return Err(RpcError::permission_denied("plugin sessions cannot use worktree methods"));
            }
            local
        } else {
            self.authenticate_local(&params)?
        };
        if let Some(operator_method) = bridge {
            params.as_object_mut().expect("authenticated params").remove("session_token");
            return self.worktree_rpc(operator_method, params).await;
        }
        let sender_name = if method == "host.session_write" {
            let st = self.lock();
            let (_, tab) = find_tab(&st.catalog, &local.session_id)
                .map_err(|_| RpcError::token_revoked("sender is no longer running"))?;
            if tab.run_generation != local.run_generation || !running_close_target(tab) || busy(&st.ops, &tab.id) {
                return Err(RpcError::token_revoked("sender is no longer running"));
            }
            if is_overlay(tab) {
                return Err(RpcError::permission_denied("plugin sessions cannot write agent messages"));
            }
            tab.name.clone()
        } else {
            None
        };
        let caller = Caller {
            session_id: local.session_id,
            sender_name,
            host_id: self.host_id.clone(),
            is_remote: false,
        };
        if scoped_create {
            return self.session_local(method, params, &caller).await;
        }
        self.relay.route(self, method, params, caller).await
    }

    async fn prepare_worktree_tab<'a>(
        &'a self,
        target: &CreateTarget,
        tab: &mut TabRecord,
        scope: Option<WorktreeScope>,
    ) -> Result<Option<tokio::sync::MutexGuard<'a, ()>>, RpcError> {
        let Some(mut scope) = scope else { return Ok(None) };
        if !matches!(target, CreateTarget::Existing(_)) {
            return Err(RpcError::invalid_params("scoped creation requires a standard room ID"));
        }
        let gate = self.worktrees.lock().await;
        self.lock().ops.check_room_delete(target.id())?;
        self.validate_scope(target, &mut scope).await?;
        if tab.space_cwd.is_none() {
            tab.space_cwd = Some(scope.worktree_path.clone());
            tab.last_cwd.clone_from(&tab.space_cwd);
        }
        tab.worktree_scope = Some(scope);
        Ok(Some(gate))
    }

    async fn live_parent_pty(&self, session_id: &str) -> Result<Option<PtyInfo>, RpcError> {
        let parent = {
            let st = self.lock();
            find_tab(&st.catalog, session_id)
                .ok()
                .and_then(|(_, tab)| tab.pty_id.map(|id| (id, tab.run_generation)))
        };
        let Some((pty_id, generation)) = parent else {
            return Ok(None);
        };
        let live: PtyListResult = self.term()?.call("pty.list", json!({})).await?;
        Ok(live.ptys.into_iter().find(|pty| {
            pty.pty_id == pty_id && pty.session_id == session_id && pty.run_generation == generation
        }))
    }

    pub async fn session_local(
        &self,
        method: &str,
        mut params: Value,
        caller: &Caller,
    ) -> Result<Value, RpcError> {
        if caller.is_remote {
            // These public parameter types require the token field; relay auth is already out of band.
            params["session_token"] = json!("");
        }
        match method {
            "host.session_create" => {
                let params: SessionCreateParams = parse(params)?;
                if params.worktree_scope.is_some() &&
                    (caller.is_remote || params.host_id.as_deref().is_some_and(|id| id != "local" && id != self.host_id))
                {
                    return Err(RpcError::permission_denied("scoped session creation is same-host only"));
                }
                if caller.is_remote && params.name.is_some() {
                    return Err(RpcError::permission_denied(
                        "remote relay sessions cannot set tab name",
                    ));
                }
                let executor = params.executor.unwrap_or_default();
                validate_launch(&executor, params.agent_profile.as_deref())?;
                if caller.is_remote
                    && (caller.host_id.is_empty()
                        || caller.host_id.chars().count() > 128
                        || caller.host_id.chars().any(char::is_control))
                {
                    return Err(RpcError::invalid_params("invalid parent host ID"));
                }
                let (request, cached) = self.begin_request(
                    "session_create",
                    &format!("{}:{}", caller.host_id, caller.session_id),
                    params.idempotency_key,
                )?;
                if let Some(result) = cached {
                    return Ok(result);
                }
                let target = self.create_target(params.room_id)?;
                let mut tab = new_tab(
                    params.cwd,
                    executor,
                    params.title,
                    params.agent_profile,
                    params.name,
                )?;
                let _gate = self.prepare_worktree_tab(&target, &mut tab, params.worktree_scope).await?;
                tab.parent_session_id = Some(caller.session_id.clone());
                tab.parent_host_id = caller.is_remote.then(|| caller.host_id.clone());
                let parent = if !caller.is_remote && (params.cols.is_none() || params.rows.is_none()) {
                    self.live_parent_pty(&caller.session_id).await?
                } else {
                    None
                };
                let (parent_cols, parent_rows) =
                    parent.as_ref().map_or((80, 24), |pty| (pty.cols, pty.rows));
                let size = (
                    params.cols.unwrap_or(parent_cols),
                    params.rows.unwrap_or(parent_rows),
                );
                let default_size = params.cols.is_none()
                    && params.rows.is_none()
                    && parent.is_none_or(|pty| pty.awaiting_initial_fit);
                let service_parent = params.session_token.as_deref()
                    .and_then(|token| self.lock().session_service_parent(caller, token));
                let room = self.create_checked(target, tab, size, default_size, false, service_parent, |_| Ok(())).await?;
                let result = json!(SessionCreateResult {
                    session: self.summary(&room, room.tabs.last().expect("created session"))
                });
                if let Some(request) = request {
                    request.cache(result.clone());
                }
                Ok(result)
            }
            "host.session_list" => {
                let p: SessionListParams = parse(params)?;
                let st = self.lock();
                let sessions = st
                    .catalog
                    .rooms
                    .iter()
                    .filter(|room| {
                        p.include_hidden.unwrap_or(false)
                            || room.visibility == RoomVisibility::Visible
                    })
                    .filter(|room| p.room_id.as_ref().is_none_or(|id| id == &room.id))
                    .flat_map(|room| room.tabs.iter().map(|tab| self.summary(room, tab)))
                    .collect();
                Ok(json!(SessionListResult {
                    sessions,
                    errors: Vec::new()
                }))
            }
            "host.session_move" => {
                let p: SessionMoveParams = parse(params)?;
                self.session_move(&p.session_id, p.target).map(|r| json!(r))
            }
            "host.session_close" => {
                let p: SessionCloseParams = parse(params)?;
                self.close(&p.session_id, false).await.map(|r| json!(r))
            }
            "host.session_restart" => {
                let p: SessionRestartParams = parse(params)?;
                let (room, tab) = self.restart(&p.session_id, false, None).await?;
                Ok(json!(SessionRestartResult {
                    session: self.summary(&room, &tab)
                }))
            }
            "host.session_screen" => {
                let p: SessionScreenParams = parse(params)?;
                self.read_screen(SessionReadScreenParams {
                    session_id: p.session_id,
                    lines: p.lines,
                    max_bytes: p.max_bytes,
                })
                .await
                .map(|r| json!(r))
            }
            "host.session_write" => {
                let p: SessionWriteParams = parse(params)?;
                let header = agent_input_header(caller);
                let data_b64 = labeled_pty_input(&p.data_b64, &header, true)?;
                let term;
                let pending = {
                    let st = self.lock();
                    let wire = guarded_agent_params(&st, SessionWriteInputParams {
                        session_id: p.session_id,
                        data_b64,
                        expect_run_generation: p.expect_run_generation,
                        from_session_id: caller.session_id.clone(),
                        from_host_id: caller.host_id.clone(),
                        is_remote: caller.is_remote,
                    })?;
                    self.audit("session_write", &caller.session_id);
                    term = st.term.clone();
                    term.begin_call::<SessionWriteResult>("session.write_input", wire)?
                };
                pending.await.map(|r| json!(r))
            }
            "host.list_hosts" => Ok(json!(self.relay.summaries(&self.host_id))),
            _ => Err(RpcError::not_found("unknown session method")),
        }
    }

    async fn read_screen(
        &self,
        params: SessionReadScreenParams,
    ) -> Result<SessionScreenResult, RpcError> {
        if !(1..=2000).contains(&params.lines) || !(1..=262144).contains(&params.max_bytes) {
            return Err(RpcError::invalid_params(
                "screen bounds: lines 1..=2000, max_bytes 1..=262144",
            ));
        }
        self.term()?
            .call("session.read_screen", json!(params))
            .await
    }

    async fn write_input(
        &self,
        params: SessionWriteInputParams,
        audit_event: &'static str,
    ) -> Result<SessionWriteResult, RpcError> {
        if decode_base64_bounded(&params.data_b64, 65536)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?
            .is_empty()
        {
            return Err(RpcError::invalid_params("input must not be empty"));
        }
        self.audit(audit_event, &params.from_session_id);
        self.term()?
            .call("session.write_input", json!(params))
            .await
    }

    fn summary(&self, room: &RoomRecord, tab: &TabRecord) -> SessionSummary {
        SessionSummary {
            session_id: tab.id.clone(),
            room_id: room.id.clone(),
            room_kind: room.kind,
            visibility: room.visibility,
            parent_session_id: tab.parent_session_id.clone(),
            host_id: self.host_id.clone(),
            name: tab.name.clone(),
            title: tab.title.clone(),
            run_generation: tab.run_generation,
            runtime: tab.runtime.clone(),
            resume: tab.resume.clone(),
        }
    }

    fn session_move(
        &self,
        id: &str,
        target: SessionMoveTarget,
    ) -> Result<SessionMoveResult, RpcError> {
        if matches!(
            target,
            SessionMoveTarget::ParentSplit { .. } | SessionMoveTarget::BackgroundChild { .. }
        ) {
            return Err(RpcError::permission_denied(
                "child placement requires the operator",
            ));
        }
        let result = self.move_tab(id, target)?;
        self.audit("session_move", id);
        Ok(result)
    }

    fn move_tab(&self, id: &str, target: SessionMoveTarget) -> Result<SessionMoveResult, RpcError> {
        self.move_tab_checked(id, target, None)
            .map(|(result, _)| result)
    }

    fn move_tab_checked(
        &self,
        id: &str,
        target: SessionMoveTarget,
        overlay_generation: Option<u64>,
    ) -> Result<(SessionMoveResult, TabRecord), RpcError> {
        self.move_tab_locked(&mut self.lock(), id, target, overlay_generation)
    }

    fn move_tab_locked(
        &self,
        st: &mut HostState,
        id: &str,
        target: SessionMoveTarget,
        overlay_generation: Option<u64>,
    ) -> Result<(SessionMoveResult, TabRecord), RpcError> {
        if busy(&st.ops, id) {
            return Err(conflict("session lifecycle operation in flight"));
        }
        let mut catalog = st.catalog.clone();
        let (src, tab_idx) = tab_position(&catalog, id)?;
        let source = &catalog.rooms[src].tabs[tab_idx];
        if let Some(generation) = overlay_generation {
            check_overlay(source, generation)?;
            if source.pty_id.is_none() {
                return Err(conflict("overlay is not running"));
            }
        } else if is_overlay(source) {
            return Err(conflict("use plugin_overlay_promote to move an overlay"));
        }
        if !matches!(target, SessionMoveTarget::BackgroundChild { .. })
            && catalog.rooms[src].kind != RoomKind::Background
        {
            return Err(RpcError::permission_denied(
                "only background sessions can be promoted",
            ));
        }
        let mut split_layout = None;
        let dst = match target {
            SessionMoveTarget::BackgroundChild {
                ref parent_id,
                expected_run_generation,
            }
            | SessionMoveTarget::ParentSplit {
                ref parent_id,
                expected_run_generation,
                ..
            } => {
                if source.run_generation != expected_run_generation
                    || !running_close_target(source)
                    || source.parent_session_id.as_ref() != Some(parent_id)
                    || source
                        .parent_host_id
                        .as_ref()
                        .is_some_and(|h| h != &catalog.host_id)
                    || source.worktree_scope.is_some()
                {
                    return Err(conflict("child or parent changed"));
                }
                let (idx, parent_idx) = tab_position(&catalog, parent_id)?;
                let room = &catalog.rooms[idx];
                ensure_visible(room)?;
                st.ops.check_room_delete(&room.id)?;
                let anchor = &room.tabs[parent_idx];
                if busy(&st.ops, parent_id)
                    || !running_close_target(anchor)
                    || anchor.worktree_scope.is_some()
                {
                    return Err(conflict("parent is not available for this split"));
                }
                if let SessionMoveTarget::ParentSplit { axis, .. } = target {
                    split_layout = CreateTarget::Split {
                        room_id: room.id.clone(),
                        anchor: parent_id.clone(),
                        axis,
                        ratio_bp: DEFAULT_SPLIT_RATIO_BP,
                    }
                    .split_layout(room, id)?;
                    idx
                } else {
                    if idx != src
                        || !room.layout.as_ref().is_some_and(|layout| {
                            layout
                                .groups
                                .iter()
                                .any(|group| group.contains(id) && group.contains(parent_id))
                        })
                    {
                        return Err(conflict("child is no longer split with its parent"));
                    }
                    if let Some(idx) = catalog
                        .rooms
                        .iter()
                        .position(|r| r.kind == RoomKind::Background)
                    {
                        idx
                    } else {
                        catalog
                            .rooms
                            .push(self.create_target(None)?.new_room(None)?);
                        catalog.rooms.len() - 1
                    }
                }
            }
            SessionMoveTarget::ExistingRoom { room_id } => {
                let idx = catalog
                    .rooms
                    .iter()
                    .position(|r| r.id == room_id)
                    .ok_or_else(room_not_found)?;
                ensure_visible(&catalog.rooms[idx])?;
                idx
            }
            SessionMoveTarget::NewRoom { name } => {
                let cwd = catalog.rooms[src].tabs[tab_idx].space_cwd.as_deref();
                catalog.rooms.push(standard_room(
                    generate_room_id().map_err(internal)?,
                    name,
                    cwd,
                ));
                catalog.rooms.len() - 1
            }
        };
        let room = &catalog.rooms[dst];
        st.ops.check_room_delete(&room.id)?;
        let limit = if room.kind == RoomKind::Background {
            MAX_BACKGROUND_TABS
        } else {
            MAX_TABS_PER_ROOM
        };
        if room.tabs.len() + st.ops.in_flight_creates.get(&room.id).copied().unwrap_or(0) >= limit {
            return Err(tab_limit());
        }
        // Room membership is the live catalog metadata; an existing process's environment is immutable.
        let mut tab = remove_room_tab(&mut catalog.rooms[src], tab_idx);
        if overlay_generation.is_some()
            && let Some(PluginTabOrigin::ActionTui { mode, .. }) = &mut tab.plugin_origin
        {
            *mode = PluginTuiMode::Tab;
        }
        append_room_tab(&mut catalog.rooms[dst], tab.clone());
        if let Some(layout) = split_layout {
            catalog.rooms[dst].layout = Some(layout);
        }
        let session = self.summary(&catalog.rooms[dst], &tab);
        self.commit(st, catalog)?;
        st.activities
            .entry(tab.id.clone())
            .or_insert_with(|| blank_activity(&tab));
        Self::activity_changed(st, &session.room_id, id);
        Ok((SessionMoveResult { session }, tab))
    }

    pub(crate) async fn plugin_overlay_close(
        &self,
        p: PluginOverlayCloseParams,
    ) -> Result<PluginOverlayCloseResult, RpcError> {
        let (_close, _, tab) = self.reserve_checked_lifecycle(
            &p.tab_id,
            false,
            false,
            Some(p.expected_run_generation),
        )?;
        self.close_reserved(&tab).await
    }

    pub(crate) fn plugin_overlay_promote(
        &self,
        p: PluginOverlayPromoteParams,
    ) -> Result<PluginOverlayPromoteResult, RpcError> {
        let (moved, tab) = self.move_tab_checked(
            &p.tab_id,
            SessionMoveTarget::ExistingRoom { room_id: p.target_room_id },
            Some(p.expected_run_generation),
        )?;
        self.audit("plugin_overlay_promote", &tab.id);
        Ok(PluginOverlayPromoteResult { room_id: moved.session.room_id, tab })
    }

    pub(crate) fn plugin_action_scope(
        &self,
        p: &PluginActionRunParams,
        scope: PluginActionScope,
    ) -> Result<Option<String>, RpcError> {
        Self::plugin_action_scope_locked(&self.lock(), p, scope)
    }

    fn plugin_action_scope_locked(
        st: &HostState,
        p: &PluginActionRunParams,
        scope: PluginActionScope,
    ) -> Result<Option<String>, RpcError> {
        match (scope, p.scope_room_id.as_deref(), p.scope_tab_id.as_deref(), p.expected_tab_gen) {
            (PluginActionScope::Host, None, None, None) => Ok(None),
            (PluginActionScope::Room, Some(id), None, None) => {
                let room = st.catalog.rooms.iter().find(|room| room.id == id && plugin_room_visible(room))
                    .ok_or_else(room_not_found)?;
                Ok(room.tabs.first().and_then(plugin_context_cwd))
            }
            (PluginActionScope::Tab, Some(room_id), Some(id), Some(generation)) => {
                let (_, tab) = plugin_visible_tab(&st.catalog, id)
                    .filter(|(room, _)| room.id == room_id)
                    .ok_or_else(|| RpcError::session_not_found("session not found in scope room"))?;
                if tab.run_generation != generation || busy(&st.ops, id) {
                    return Err(conflict("action scope tab generation or lifecycle changed"));
                }
                Ok(plugin_context_cwd(tab))
            }
            _ => Err(RpcError::invalid_params("invalid target IDs or generation for action scope")),
        }
    }

    // The caller holds the plugin's name lock through validation and creation.
    pub(crate) async fn plugin_action_tui(
        &self,
        p: PluginActionRunParams,
        source_digest: String,
        label: String,
        argv: Vec<String>,
        (mode, scope): (PluginTuiMode, PluginActionScope),
        eligible: impl Fn() -> bool,
    ) -> Result<PluginActionRunResult, RpcError> {
        let require_active = || {
            if eligible() {
                Ok(())
            } else {
                Err(RpcError::new(ErrorKind::PluginUnavailable, "plugin action no longer active", None))
            }
        };
        let cwd = {
            let st = self.lock();
            require_active()?;
            let cwd = Self::plugin_action_scope_locked(&st, &p, scope)?;
            if mode == PluginTuiMode::Overlay {
                for room in &st.catalog.rooms {
                    if let Some(tab) = room.tabs.iter().find(|tab| {
                        matches!(&tab.plugin_origin, Some(PluginTabOrigin::ActionTui {
                            mode: PluginTuiMode::Overlay, plugin_name, action_id,
                            scope_room_id, scope_tab_id, ..
                        }) if plugin_name == &p.plugin && action_id == &p.action_id
                            && scope_room_id == &p.scope_room_id && scope_tab_id == &p.scope_tab_id)
                    }) {
                        if busy(&st.ops, &tab.id) || tab.pty_id.is_none() {
                            return Err(conflict("overlay lifecycle operation in flight"));
                        }
                        if tab.plugin_origin.as_ref().is_some_and(|o| origin_parts(o).1 != source_digest) {
                            return Err(conflict("close or promote the overlay from the previous approval first"));
                        }
                        return Ok(PluginActionRunResult::Tui {
                            room_id: room.id.clone(),
                            tab: Box::new(tab.clone()),
                            mode,
                        });
                    }
                }
            }
            cwd
        };
        let target = match (mode, &p.scope_room_id) {
            (PluginTuiMode::Overlay, _) => self.create_target(None)?,
            (PluginTuiMode::Tab, Some(room_id)) => self.create_target(Some(room_id.clone()))?,
            (PluginTuiMode::Tab, None) => CreateTarget::Standard {
                id: generate_room_id().map_err(internal)?,
                name: Some(label.clone()),
            },
        };
        let mut tab = new_tab(
            cwd,
            ExecutorSpec::Command { argv, env: Default::default() },
            Some(label),
            None,
            None,
        )?;
        tab.plugin_origin = Some(PluginTabOrigin::ActionTui {
            plugin_name: p.plugin.clone(),
            source_digest,
            action_id: p.action_id.clone(),
            mode,
            scope_room_id: p.scope_room_id.clone(),
            scope_tab_id: p.scope_tab_id.clone(),
        });
        let mut room = self.create_checked(
            target,
            tab,
            (p.cols.unwrap_or(80), p.rows.unwrap_or(24)),
            false,
            mode == PluginTuiMode::Tab,
            None,
            |st| {
                require_active()?;
                Self::plugin_action_scope_locked(st, &p, scope).map(|_| ())
            },
        ).await?;
        Ok(PluginActionRunResult::Tui {
            room_id: room.id,
            tab: Box::new(room.tabs.pop().expect("created tab")),
            mode,
        })
    }

    pub(crate) fn plugin_inventory_start(&self, plugins: impl IntoIterator<Item = PluginInfo>) {
        let mut st = self.lock();
        st.ops.plugin.inventory.extend(plugins.into_iter().map(|p| (p.name.clone(), (None, p))));
        st.ops.plugin.publish();
    }

    pub(crate) fn plugin_subscribe(
        &self,
        channel: u32,
    ) -> (PluginSubscribeResult, watch::Receiver<Option<Arc<PluginStreamEvent>>>) {
        let st = self.lock();
        let plugin = &st.ops.plugin;
        (
            PluginSubscribeResult {
                plugins_rev: plugin.rev,
                plugins: plugin.inventory.values().map(|(_, p)| p.clone()).collect(),
                badges: plugin.badges.iter().map(|(_, b)| b.clone()).collect(),
                channel,
            },
            plugin.stream.subscribe(),
        )
    }

    pub(crate) fn plugin_badges_get(&self) -> PluginBadgesGetResult {
        let st = self.lock();
        PluginBadgesGetResult {
            plugins_rev: st.ops.plugin.rev,
            badges: st.ops.plugin.badges.iter().map(|(_, b)| b.clone()).collect(),
        }
    }

    pub(crate) fn plugin_transition(
        &self,
        retired: Option<u64>,
        candidate: Option<(u64, &[PluginEventTopic], &Arc<PluginOutbox>, &AtomicBool)>,
        publish: impl FnOnce(),
    ) {
        self.plugin_transition_with_inventory(retired, candidate, None, publish);
    }

    pub(crate) fn plugin_transition_with_inventory(
        &self,
        retired: Option<u64>,
        candidate: Option<(u64, &[PluginEventTopic], &Arc<PluginOutbox>, &AtomicBool)>,
        inventory: Option<(String, Option<PluginInfo>)>,
        publish: impl FnOnce(),
    ) {
        let mut st = self.lock();
        let badge_count = st.ops.plugin.badges.len();
        if let Some(generation) = retired {
            st.ops.plugin.instances.remove(&generation);
            st.ops
                .plugin
                .badges
                .retain(|(owner, _)| *owner != generation);
        }
        let mut initial = None;
        if let Some((generation, topics, outbox, alive)) = candidate
            && alive.load(Ordering::Acquire)
        {
            if !topics.is_empty() {
                st.ops.plugin.topology = visible_topology(&st.catalog);
                initial = Some((outbox, generation));
            }
            st.ops.plugin.instances.insert(
                generation,
                PluginSub {
                    topics: topics.to_vec(),
                    outbox: outbox.clone(),
                },
            );
        }
        publish();
        let mut changed = badge_count != st.ops.plugin.badges.len();
        if let Some((name, update)) = inventory {
            if let Some(mut info) = update {
                let generation = candidate.map(|(generation, _, _, alive)| {
                    if !alive.load(Ordering::Acquire) {
                        info.status = PluginStatus::Failed;
                        info.methods.clear();
                    }
                    generation
                });
                st.ops.plugin.inventory.insert(name, (generation, info));
            } else {
                st.ops.plugin.inventory.remove(&name);
            }
            changed = true;
        } else if let Some(generation) = retired {
            for (owner, p) in st.ops.plugin.inventory.values_mut() {
                if *owner == Some(generation) {
                    *owner = None;
                    p.status = PluginStatus::Failed;
                    p.methods.clear();
                    changed = true;
                }
            }
        }
        if changed {
            st.ops.plugin.publish();
        }
        if let Some((outbox, generation)) = initial {
            outbox.initial(generation, st.ops.plugin.seq);
        }
    }

    fn plugin_catalog_changed(st: &mut HostState) {
        let catalog = &st.catalog;
        let plugin = &mut st.ops.plugin;
        let badge_count = plugin.badges.len();
        plugin.badges.retain(|(_, badge)| {
            plugin_target_visible(catalog, &badge.room_id, badge.tab_id.as_deref())
        });
        if plugin.badges.len() != badge_count {
            plugin.publish();
        }
        if !plugin.instances.values().any(|s| !s.topics.is_empty()) {
            return;
        }
        let next = visible_topology(catalog);
        let previous = std::mem::replace(&mut plugin.topology, next);
        let next = &plugin.topology;
        let mut room_changes = Vec::new();
        let mut tab_changes = Vec::new();
        for (id, name) in &next.rooms {
            match previous.rooms.get(id) {
                None => room_changes.push((id.clone(), PluginRoomChange::Created)),
                Some(old) if old != name => {
                    room_changes.push((id.clone(), PluginRoomChange::Renamed))
                }
                _ => {}
            }
        }
        for (id, tab) in &next.tabs {
            let kind = match previous.tabs.get(id) {
                None if previous.nonvisible_tabs.contains(id) => PluginTabChange::Moved,
                None => PluginTabChange::Created,
                Some(old) if old.room_id != tab.room_id => PluginTabChange::Moved,
                Some(old) if old.generation != tab.generation => PluginTabChange::Restarted,
                Some(old) if old.name != tab.name || old.title != tab.title => {
                    PluginTabChange::Renamed
                }
                _ => continue,
            };
            tab_changes.push((id.clone(), tab.room_id.clone(), tab.generation, kind));
        }
        for (id, old) in &previous.tabs {
            if !next.tabs.contains_key(id) {
                let kind = if next.nonvisible_tabs.contains(id) {
                    PluginTabChange::Hidden
                } else {
                    PluginTabChange::Closed
                };
                tab_changes.push((id.clone(), old.room_id.clone(), old.generation, kind));
            }
        }
        let removed: Vec<_> = previous
            .rooms
            .into_keys()
            .filter(|id| !next.rooms.contains_key(id))
            .collect();
        let host_id = &catalog.host_id;
        for (id, kind) in room_changes {
            plugin.room_event(host_id, id, kind);
        }
        for (tab_id, room_id, run_generation, kind) in tab_changes {
            plugin.event(PluginEventTopic::Tab, |instance_gen, event_seq| {
                PluginEvent::TabChanged {
                    instance_gen,
                    event_seq,
                    host_id: host_id.clone(),
                    room_id: room_id.clone(),
                    tab_id: tab_id.clone(),
                    run_generation,
                    kind: kind.clone(),
                }
            });
        }
        for id in removed {
            plugin.room_event(host_id, id, PluginRoomChange::Removed);
        }
    }

    fn plugin_activity_changed(st: &mut HostState, tab_id: &str) {
        if !st
            .ops
            .plugin
            .instances
            .values()
            .any(|s| s.topics.contains(&PluginEventTopic::AgentStatus))
        {
            return;
        }
        let Some(activity) = projected_activity(&st.catalog, &st.activities[tab_id]) else {
            return;
        };
        st.ops
            .plugin
            .event(PluginEventTopic::AgentStatus, |instance_gen, event_seq| {
                PluginEvent::AgentStatusChanged {
                    instance_gen,
                    event_seq,
                    host_id: st.catalog.host_id.clone(),
                    room_id: activity.room_id.clone(),
                    tab_id: activity.tab_id.clone(),
                    run_generation: activity.run_generation,
                    state: activity.state,
                    activity_seq: activity.activity_seq,
                    seen_seq: activity.seen_seq,
                }
            });
    }

    pub(crate) fn plugin_catalog(&self) -> Catalog {
        project_catalog(&self.lock().catalog)
    }

    pub(crate) fn plugin_snapshot<F, T>(&self, instance_gen: u64, respond: F) -> T
    where
        F: FnOnce(PluginVisibleStateGetResult) -> T,
    {
        let st = self.lock();
        // Keep snapshot publication ahead of subsequent event cookies.
        respond(PluginVisibleStateGetResult {
            instance_gen,
            event_seq: st.ops.plugin.seq,
            catalog: project_catalog(&st.catalog),
            activities: st
                .activities
                .values()
                .filter_map(|activity| projected_activity(&st.catalog, activity))
                .collect(),
        })
    }

    pub(crate) fn project_plugin_room(&self, room: &mut RoomRecord) -> Result<(), RpcError> {
        let st = self.lock();
        if !plugin_target_visible(&st.catalog, &room.id, None) {
            return Err(room_not_found());
        }
        let mut i = room.tabs.len();
        while i > 0 {
            i -= 1;
            if plugin_target_visible(&st.catalog, &room.id, Some(&room.tabs[i].id)) {
                project_plugin_tab(&st.catalog, &mut room.tabs[i]);
            } else {
                remove_room_tab(room, i);
            }
        }
        Ok(())
    }

    pub(crate) fn project_plugin_tab(&self, tab: &mut TabRecord) -> Result<(), RpcError> {
        let st = self.lock();
        plugin_visible_tab(&st.catalog, &tab.id)
            .ok_or_else(|| RpcError::session_not_found("session not found"))?;
        project_plugin_tab(&st.catalog, tab);
        Ok(())
    }

    pub(crate) fn project_plugin_ptys(
        &self,
        term: &Arc<TermConn>,
        list: &mut PtyListResult,
    ) -> Result<(), RpcError> {
        let st = self.lock();
        ensure_current_term(&st, term)?;
        list.ptys.retain_mut(|pty| {
            if !plugin_pty_visible(&st.catalog, pty) {
                return false;
            }
            if let Some(status) = &mut pty.agent_status {
                status.app = None;
                status.title = None;
                status.msg = None;
                status.records.clear();
            }
            if let Some(foreground) = &mut pty.foreground {
                foreground.script_hint = None;
            }
            true
        });
        Ok(())
    }

    pub(crate) fn check_plugin_pty(
        &self,
        term: &Arc<TermConn>,
        pty: &PtyInfo,
    ) -> Result<(), RpcError> {
        let st = self.lock();
        ensure_current_term(&st, term)?;
        if !plugin_pty_visible(&st.catalog, pty) {
            return Err(RpcError::not_found("PTY not found"));
        }
        Ok(())
    }

    pub(crate) fn plugin_badge_set(
        &self,
        instance_gen: u64,
        plugin_name: &str,
        params: PluginBadgeSetParams,
    ) -> Result<(), RpcError> {
        let mut st = self.lock();
        Self::check_badge_target(&st, instance_gen, &params.room_id, params.tab_id.as_deref())?;
        let badges = &mut st.ops.plugin.badges;
        let target =
            |badge: &PluginBadge| badge.room_id == params.room_id && badge.tab_id == params.tab_id;
        let existing = badges.iter().position(|(generation, badge)| {
            *generation == instance_gen && target(badge) && badge.key == params.key
        });
        if existing.is_none()
            && (badges.len() >= 32 || badges.iter().filter(|(_, b)| target(b)).count() >= 4)
        {
            return Err(RpcError::with_code(
                ErrorKind::Unavailable,
                "plugin_badge_limit",
                "plugin badge limit reached",
                None,
            ));
        }
        let new = (
            instance_gen,
            PluginBadge {
                plugin_name: plugin_name.into(),
                room_id: params.room_id,
                tab_id: params.tab_id,
                key: params.key,
                icon: badge_text(&params.icon, usize::MAX),
                label: badge_text(&params.label, 24),
                detail: params.detail.as_deref().map(|value| badge_text(value, 120)),
            },
        );
        if let Some(i) = existing {
            if badges[i] == new {
                return Ok(());
            }
            badges[i] = new;
        } else {
            badges.push(new);
        }
        st.ops.plugin.publish();
        Ok(())
    }

    pub(crate) fn plugin_badge_clear(
        &self,
        instance_gen: u64,
        params: PluginBadgeClearParams,
    ) -> Result<(), RpcError> {
        let mut st = self.lock();
        Self::check_badge_target(&st, instance_gen, &params.room_id, params.tab_id.as_deref())?;
        let badge_count = st.ops.plugin.badges.len();
        st.ops.plugin.badges.retain(|(generation, badge)| {
            *generation != instance_gen
                || badge.room_id != params.room_id
                || badge.tab_id != params.tab_id
                || badge.key != params.key
        });
        if st.ops.plugin.badges.len() != badge_count {
            st.ops.plugin.publish();
        }
        Ok(())
    }

    fn check_badge_target(
        st: &HostState,
        generation: u64,
        room_id: &str,
        tab_id: Option<&str>,
    ) -> Result<(), RpcError> {
        if !st.ops.plugin.instances.contains_key(&generation) {
            return Err(crate::admin::draining());
        }
        if !plugin_target_visible(&st.catalog, room_id, tab_id) {
            return Err(RpcError::not_found("badge target not found"));
        }
        Ok(())
    }

    pub fn audit(&self, event: &'static str, id: &str) {
        let mut file = self.audit.lock().unwrap_or_else(|p| p.into_inner());
        let _ = writeln!(
            file,
            "{} {event} {}",
            paths::unix_secs(),
            sanitize_display_text(id, 80)
        );
    }
}

impl PluginState {
    fn publish(&mut self) {
        self.rev += 1;
        self.stream.send_replace(Some(Arc::new(PluginStreamEvent::Snapshot {
            plugins_rev: self.rev,
            plugins: self.inventory.values().map(|(_, p)| p.clone()).collect(),
            badges: self.badges.iter().map(|(_, b)| b.clone()).collect(),
        })));
    }

    fn event(&mut self, topic: PluginEventTopic, make: impl Fn(u64, u64) -> PluginEvent) {
        self.seq += 1;
        for (&generation, sub) in &self.instances {
            if sub.topics.contains(&topic) {
                sub.outbox
                    .event(generation, self.seq, make(generation, self.seq));
            }
        }
    }

    fn room_event(&mut self, host_id: &str, room_id: RoomId, kind: PluginRoomChange) {
        self.event(PluginEventTopic::Room, |instance_gen, event_seq| {
            PluginEvent::RoomChanged {
                instance_gen,
                event_seq,
                host_id: host_id.to_owned(),
                room_id: room_id.clone(),
                kind: kind.clone(),
            }
        });
    }
}

fn is_overlay(tab: &TabRecord) -> bool {
    matches!(tab.plugin_origin, Some(PluginTabOrigin::ActionTui { mode: PluginTuiMode::Overlay, .. }))
}

fn check_overlay(tab: &TabRecord, generation: u64) -> Result<(), RpcError> {
    if !is_overlay(tab) || tab.run_generation != generation {
        return Err(conflict("overlay ownership or run generation changed"));
    }
    Ok(())
}

fn plugin_context_cwd(tab: &TabRecord) -> Option<String> {
    if tab.plugin_origin.is_some() {
        tab.space_cwd.clone()
    } else {
        tab.last_cwd.clone().or_else(|| tab.space_cwd.clone())
    }
}

fn plugin_room_visible(room: &RoomRecord) -> bool {
    room.visibility == RoomVisibility::Visible && room.kind != RoomKind::Background
}

fn plugin_visible_tab<'a>(
    catalog: &'a Catalog,
    tab_id: &str,
) -> Option<(&'a RoomRecord, &'a TabRecord)> {
    find_tab(catalog, tab_id)
        .ok()
        .filter(|(room, _)| plugin_room_visible(room))
}

fn plugin_target_visible(catalog: &Catalog, room_id: &str, tab_id: Option<&str>) -> bool {
    match tab_id {
        Some(tab_id) => {
            plugin_visible_tab(catalog, tab_id).is_some_and(|(room, _)| room.id == room_id)
        }
        None => catalog
            .rooms
            .iter()
            .any(|r| r.id == room_id && plugin_room_visible(r)),
    }
}

fn plugin_pty_visible(catalog: &Catalog, pty: &PtyInfo) -> bool {
    plugin_visible_tab(catalog, &pty.session_id).is_some_and(|(_, tab)| {
        tab.pty_id == Some(pty.pty_id) && tab.run_generation == pty.run_generation
    })
}

fn project_plugin_tab(catalog: &Catalog, tab: &mut TabRecord) {
    if let ExecutorSpec::Command { env, .. } = &mut tab.executor {
        env.clear();
    }
    if !tab
        .parent_session_id
        .as_ref()
        .is_some_and(|id| plugin_visible_tab(catalog, id).is_some())
        || tab
            .parent_host_id
            .as_ref()
            .is_some_and(|host| host != &catalog.host_id)
    {
        tab.parent_session_id = None;
        tab.parent_host_id = None;
    }
    if let Some(PluginTabOrigin::ActionTui {
        scope_room_id,
        scope_tab_id,
        ..
    }) = &mut tab.plugin_origin
    {
        if scope_room_id
            .as_deref()
            .is_some_and(|id| !plugin_target_visible(catalog, id, None))
        {
            *scope_room_id = None;
        }
        if scope_tab_id
            .as_deref()
            .is_some_and(|id| plugin_visible_tab(catalog, id).is_none())
        {
            *scope_tab_id = None;
        }
    }
}

fn project_catalog(catalog: &Catalog) -> Catalog {
    Catalog {
        schema_version: catalog.schema_version,
        host_id: catalog.host_id.clone(),
        rooms: catalog
            .rooms
            .iter()
            .filter(|r| plugin_room_visible(r))
            .map(|r| {
                let mut room = r.clone();
                for tab in &mut room.tabs {
                    project_plugin_tab(catalog, tab);
                }
                room
            })
            .collect(),
    }
}

fn projected_activity(catalog: &Catalog, activity: &TabActivity) -> Option<PluginActivity> {
    let (room, tab) = plugin_visible_tab(catalog, &activity.tab_id)?;
    (tab.run_generation == activity.run_generation).then(|| PluginActivity {
        tab_id: activity.tab_id.clone(),
        room_id: room.id.clone(),
        run_generation: activity.run_generation,
        state: activity.agent_status.as_ref().map(|status| status.state),
        activity_seq: activity.activity_seq, seen_seq: activity.seen_seq,
    })
}

fn visible_topology(catalog: &Catalog) -> VisibleTopology {
    let mut visible = VisibleTopology::default();
    for room in &catalog.rooms {
        if !plugin_room_visible(room) {
            visible.nonvisible_tabs.extend(room.tabs.iter().map(|tab| tab.id.clone()));
            continue;
        }
        visible
            .rooms
            .insert(room.id.clone(), (room.name.clone(), room.auto_name.clone()));
        for tab in &room.tabs {
            visible.tabs.insert(
                tab.id.clone(),
                VisibleTab {
                    room_id: room.id.clone(),
                    generation: tab.run_generation,
                    name: tab.name.clone(),
                    title: tab.title.clone(),
                },
            );
        }
    }
    visible
}

fn badge_text(value: &str, max_chars: usize) -> String {
    let mut plain = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        let command = match c {
            '\x1b' => chars.next().unwrap_or_default(),
            '\u{009b}' => '[',
            '\u{0090}' | '\u{0098}' | '\u{009d}'..='\u{009f}' => ']',
            _ => {
                plain.push(c);
                continue;
            }
        };
        match command {
            '[' => {
                chars.by_ref().find(|&c| ('\x40'..='\x7e').contains(&c));
            }
            'P' | 'X' | ']' | '^' | '_' => {
                let mut escape = false;
                for c in chars.by_ref() {
                    if matches!(c, '\x07' | '\u{009c}') || (escape && c == '\\') {
                        break;
                    }
                    escape = c == '\x1b';
                }
            }
            '\x20'..='\x2f' => {
                chars.by_ref().find(|&c| ('\x30'..='\x7e').contains(&c));
            }
            _ => {}
        }
    }
    sanitize_display_text(&plain, max_chars)
}

#[cfg(unix)]
fn open_audit(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(windows)]
fn open_audit(path: &Path) -> io::Result<File> {
    match ddg_agents_os::fs::create_private_file(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::OpenOptions::new().append(true).open(path)
        }
        Err(e) => Err(e),
    }
}

fn blank_activity(tab: &TabRecord) -> TabActivity {
    TabActivity {
        tab_id: tab.id.clone(),
        run_generation: tab.run_generation,
        agent_status: None,
        foreground: None,
        activity_seq: 0,
        seen_seq: 0,
    }
}

fn update_status(activity: &mut TabActivity, status: Option<AgentStatus>) {
    let state = |value: Option<&AgentStatus>| value.map_or(AgentState::Idle, |s| s.state);
    if state(activity.agent_status.as_ref()) != state(status.as_ref()) {
        activity.activity_seq += 1;
    }
    activity.agent_status = status;
}

fn record_exit_activity(st: &mut HostState, id: &str, exit_code: Option<i32>) {
    let activity = st.activities.get_mut(id).expect("running tab activity");
    activity.activity_seq += 1;
    activity.foreground = None;
    activity.agent_status = Some(AgentStatus {
        state: if exit_code == Some(0) {
            AgentState::Done
        } else {
            AgentState::Error
        },
        kind: None,
        progress: None,
        app: None,
        title: None,
        msg: None,
        records: Vec::new(),
        status_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
    });
}

fn plugin_request_scope(origin: Option<&PluginTabOrigin>) -> String {
    origin.map(|o| {
        let (name, digest) = origin_parts(o);
        format!("{name}:{digest}")
    }).unwrap_or_default()
}

fn validate_launch(executor: &ExecutorSpec, profile: Option<&str>) -> Result<(), RpcError> {
    if let ExecutorSpec::Command { env, .. } = executor
        && env.iter().any(|(key, value)| {
            key.is_empty()
                || key.contains(['=', '\0'])
                || is_reserved_env(key)
                || value.contains('\0')
        })
    {
        return Err(RpcError::invalid_params(
            "invalid or reserved executor environment variable",
        ));
    }
    if let Some(profile) = profile {
        validate_agent_profile_slug(profile).map_err(RpcError::invalid_params)?;
    }
    Ok(())
}

fn with_home_default(cwd: Option<String>, default_home: bool) -> Result<Option<String>, RpcError> {
    match cwd {
        None if default_home => resolve_host_home_dir().map(Some),
        cwd => Ok(cwd),
    }
}

fn resolve_host_home_dir() -> Result<String, RpcError> {
    let env = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    #[cfg(unix)]
    let home = env("HOME").or_else(account_home);
    #[cfg(windows)]
    let home = env("USERPROFILE").or_else(|| {
        let mut drive = env("HOMEDRIVE")?;
        drive.push(env("HOMEPATH")?);
        Some(drive)
    });
    #[cfg(not(any(unix, windows)))]
    let home = env("HOME");

    home.and_then(|dir| dir.into_string().ok())
        .filter(|dir| valid_cwd(dir))
        .ok_or_else(|| RpcError::invalid_params("cannot resolve home directory on this host"))
}

#[cfg(unix)]
fn account_home() -> Option<std::ffi::OsString> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    const MAX_PASSWD_BUF: usize = 1 << 20;
    let mut buffer = vec![0u8; 1024];
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                entry.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE {
            let size = buffer.len().checked_mul(2)?;
            if size > MAX_PASSWD_BUF {
                return None;
            }
            buffer.try_reserve_exact(size - buffer.len()).ok()?;
            buffer.resize(size, 0);
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        let dir = unsafe { entry.assume_init().pw_dir };
        return (!dir.is_null())
            .then(|| OsStr::from_bytes(unsafe { CStr::from_ptr(dir) }.to_bytes()).to_owned());
    }
}

fn valid_cwd(dir: &str) -> bool {
    let path = Path::new(dir);
    path.is_absolute() && path.is_dir()
}

fn same_canonical_dir(a: &str, b: &str) -> bool {
    std::fs::canonicalize(a)
        .ok()
        .zip(std::fs::canonicalize(b).ok())
        .is_some_and(|(a, b)| a == b)
}

fn reconcile_tab_cwd(
    live: Option<String>,
    last: Option<String>,
    launch: Option<String>,
) -> Option<String> {
    let Some(live) = live else {
        return last.or(launch);
    };
    if last
        .as_deref()
        .is_some_and(|last| same_canonical_dir(last, &live))
        || (last != launch
            && launch
                .as_deref()
                .is_some_and(|launch| same_canonical_dir(launch, &live))
            && last.as_deref().is_some_and(valid_cwd))
    {
        last
    } else {
        Some(live)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn query_live_process_cwd(pty_pid: u32, fg_pid: Option<u32>) -> Option<String> {
    fg_pid
        .filter(|&pid| pid != pty_pid)
        .and_then(|pid| process_cwd(pid, pty_pid))
        .or_else(|| process_cwd(pty_pid, pty_pid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn query_live_process_cwd(_: u32, _: Option<u32>) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: u32, pty_pid: u32) -> Option<String> {
    fn proc_info<T>(pid: u32, flavor: libc::c_int) -> Option<T> {
        let mut data = std::mem::MaybeUninit::<T>::uninit();
        let size = std::mem::size_of::<T>() as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(
                pid.try_into().ok()?,
                flavor,
                0,
                data.as_mut_ptr().cast(),
                size,
            )
        };
        (n == size).then(|| unsafe { data.assume_init() })
    }
    let info = proc_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)?;
    if info.pbi_uid != unsafe { libc::geteuid() }
        || (pid == pty_pid && info.pbi_pid != pid)
        || (pid != pty_pid && info.pbi_pgid != pid)
    {
        return None;
    }
    let vnode = proc_info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO)?;
    let chars = vnode.pvi_cdir.vip_path.as_flattened();
    // The C array has the same layout as a byte slice.
    let bytes = unsafe { std::slice::from_raw_parts(chars.as_ptr().cast(), chars.len()) };
    let path = std::ffi::CStr::from_bytes_until_nul(bytes)
        .ok()?
        .to_str()
        .ok()?;
    Path::new(path).is_absolute().then(|| path.to_owned())
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: u32, pty_pid: u32) -> Option<String> {
    use std::ffi::CStr;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};

    // Keep metadata and cwd bound to the same proc entry even if the PID is reused.
    let proc = File::open(format!("/proc/{pid}")).ok()?;
    let read = |name: &CStr| -> Option<String> {
        let fd = unsafe {
            libc::openat(
                proc.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        let mut bytes = Vec::new();
        unsafe { File::from_raw_fd(fd) }
            .take(4096)
            .read_to_end(&mut bytes)
            .ok()?;
        String::from_utf8(bytes).ok()
    };
    let stat = read(c"stat")?;
    let mut ids = stat.rsplit_once(')')?.1.split_ascii_whitespace();
    let pgrp = ids.nth(2)?.parse::<u32>().ok()?;
    let sid = ids.next()?.parse::<u32>().ok()?;
    let status = read(c"status")?;
    let euid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_ascii_whitespace()
        .nth(1)?
        .parse::<u32>()
        .ok()?;
    if euid != unsafe { libc::geteuid() } || sid != pty_pid || (pid != pty_pid && pgrp != pid) {
        return None;
    }
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    let n = unsafe {
        libc::readlinkat(
            proc.as_raw_fd(),
            c"cwd".as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    let n = usize::try_from(n).ok()?;
    if n == buffer.len() {
        return None;
    }
    let path = std::str::from_utf8(&buffer[..n]).ok()?;
    Path::new(path).is_absolute().then(|| path.to_owned())
}

fn new_tab(
    cwd: Option<String>,
    executor: ExecutorSpec,
    title: Option<String>,
    agent_profile: Option<String>,
    name: Option<String>,
) -> Result<TabRecord, RpcError> {
    Ok(TabRecord {
        resume: None,
        worktree_scope: None,
        id: generate_session_id().map_err(internal)?,
        run_generation: 1,
        agent_profile,
        parent_session_id: None,
        parent_host_id: None,
        plugin_origin: None,
        space_cwd: cwd.clone(),
        last_cwd: cwd,
        name: display_name(name),
        title: sanitize_display_text(title.as_deref().unwrap_or_default(), 160),
        executor,
        pty_id: None,
        runtime: TabRuntimeState::StoppedAfterReboot,
    })
}

fn standard_room(id: String, name: Option<String>, cwd: Option<&str>) -> RoomRecord {
    RoomRecord {
        repo: None,
        id,
        kind: RoomKind::Standard,
        visibility: RoomVisibility::Visible,
        name: display_name(name),
        auto_name: cwd
            .and_then(folder_basename)
            .unwrap_or_else(|| "Terminal".into()),
        tabs: Vec::new(),
        layout: None,
        icon: None,
    }
}

fn append_room_tab(room: &mut RoomRecord, tab: TabRecord) {
    if let Some(layout) = &mut room.layout {
        layout.append_tab(tab.id.clone());
    }
    room.tabs.push(tab);
}

fn remove_room_tab(room: &mut RoomRecord, index: usize) -> TabRecord {
    let tab = room.tabs.remove(index);
    if let Some(layout) = &mut room.layout {
        layout.remove_tab(&tab.id);
        normalize_layout(room);
    }
    tab
}

fn normalize_layout(room: &mut RoomRecord) {
    if room.layout.as_ref().is_some_and(|layout| {
        layout.groups.len() == room.tabs.len()
            && layout
                .groups
                .iter()
                .zip(&room.tabs)
                .all(|(group, tab)| matches!(group, PaneNode::Leaf { tab_id } if tab_id == &tab.id))
    }) {
        room.layout = None;
    }
}

fn find_tab<'a>(
    catalog: &'a Catalog,
    id: &str,
) -> Result<(&'a RoomRecord, &'a TabRecord), RpcError> {
    let (r, t) = tab_position(catalog, id)?;
    Ok((&catalog.rooms[r], &catalog.rooms[r].tabs[t]))
}

fn tab_position(catalog: &Catalog, id: &str) -> Result<(usize, usize), RpcError> {
    catalog
        .rooms
        .iter()
        .enumerate()
        .find_map(|(r, room)| room.tabs.iter().position(|t| t.id == id).map(|t| (r, t)))
        .ok_or_else(|| RpcError::session_not_found("session not found"))
}

fn busy(ops: &Operations, id: &str) -> bool {
    ops.in_flight_restarts.contains(id) || ops.in_flight_closes.contains(id)
}

fn close_batch_busy(ops: &Operations, tab: &TabRecord) -> bool {
    busy(ops, &tab.id)
        || ops
            .spawning
            .contains_key(&(tab.id.clone(), tab.run_generation))
}

fn running_close_target(tab: &TabRecord) -> bool {
    tab.pty_id.is_some() && matches!(tab.runtime, TabRuntimeState::Running { .. })
}

// Snapshot only published catalog entries. Barriers are never enqueued.
type ReservedDescendant = (usize, TabId, TabRecord);

fn cascade_descendants<'a>(
    st: &HostState,
    roots: impl IntoIterator<Item = &'a str>,
    host_id: &str,
) -> Result<(Vec<CascadeCloseOutcome>, Vec<ReservedDescendant>), RpcError> {
    let mut by_parent: HashMap<TabId, Vec<TabRecord>> = HashMap::new();
    for room in st.catalog.rooms.iter().filter(|room| room.kind == RoomKind::Background) {
        for tab in &room.tabs {
            if let Some(parent_id) = &tab.parent_session_id
                && tab.plugin_origin.is_none()
                && tab.parent_host_id.as_deref().is_none_or(|host| host == host_id)
            {
                by_parent.entry(parent_id.clone()).or_default().push(tab.clone());
            }
        }
    }
    let mut queue: VecDeque<_> = roots.into_iter().map(str::to_owned).collect();
    let mut visited: HashSet<_> = queue.iter().cloned().collect();
    let mut outcomes = Vec::new();
    let mut reserved = Vec::new();
    while let Some(parent_id) = queue.pop_front() {
        for tab in by_parent.remove(&parent_id).into_iter().flatten() {
            if !visited.insert(tab.id.clone()) || !running_close_target(&tab) {
                continue;
            }
            if outcomes.len() == MAX_BACKGROUND_TABS {
                return Err(RpcError::invalid_params("too many cascade descendants"));
            }
            let busy = close_batch_busy(&st.ops, &tab);
            outcomes.push(CascadeCloseOutcome {
                tab_id: tab.id.clone(),
                run_generation: tab.run_generation,
                status: if busy { ChildCloseStatus::Skipped } else { ChildCloseStatus::Ended },
                skip_reason: busy.then_some(CascadeSkipReason::Busy),
                error: None,
            });
            if !busy {
                queue.push_back(tab.id.clone());
                reserved.push((outcomes.len() - 1, parent_id.clone(), tab));
            }
        }
    }
    Ok((outcomes, reserved))
}

fn icon_room(catalog: &Catalog, id: &str) -> Result<usize, RpcError> {
    validate_room_id(id).map_err(|_| RpcError::invalid_params("invalid room ID"))?;
    let index = catalog
        .rooms
        .iter()
        .position(|r| r.id == id)
        .ok_or_else(room_not_found)?;
    if catalog.rooms[index].visibility != RoomVisibility::Visible {
        return Err(RpcError::invalid_params(
            "background room unavailable to this method",
        ));
    }
    Ok(index)
}

fn ensure_visible(room: &RoomRecord) -> Result<(), RpcError> {
    if room.visibility == RoomVisibility::Visible {
        Ok(())
    } else {
        Err(RpcError::permission_denied(
            "background room unavailable to this method",
        ))
    }
}

fn ensure_current_term(st: &HostState, term: &Arc<TermConn>) -> Result<(), RpcError> {
    if Arc::ptr_eq(term, &st.term) && term.is_alive() {
        Ok(())
    } else {
        Err(terminal_unavailable())
    }
}

fn exit_status(result: &PtyKillResult) -> String {
    match (result.exit_code, result.signal) {
        (Some(0), None) => "Exited cleanly".into(),
        (Some(code), _) => format!("Exit code {code}"),
        (None, Some(sig)) => format!("Terminated by signal {sig}"),
        (None, None) => "Exited".into(),
    }
}

#[test]
fn restored_exit_status_describes_code_signal_or_unknown_result() {
    for (exit_code, signal, expected) in [
        (Some(0), None, "Exited cleanly"),
        (Some(7), None, "Exit code 7"),
        (None, Some(15), "Terminated by signal 15"),
        (None, None, "Exited"),
    ] {
        assert_eq!(exit_status(&PtyKillResult { exit_code, signal }), expected);
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorKind::Internal, error.to_string(), None)
}

fn agent_input_header(caller: &Caller) -> String {
    let label = |value: &str, limit| {
        sanitize_display_text(value, limit).replace(['[', ']', '|', '\u{2028}', '\u{2029}'], " ")
    };
    let name = caller.sender_name.as_deref().map(|s| label(s, 80));
    let name = name.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Agent");
    if caller.is_remote {
        format!("[DDG Agent: {name} | {} | host: {}] ", caller.session_id, label(&caller.host_id, 128))
    } else {
        format!("[DDG Agent: {name} | {}] ", caller.session_id)
    }
}

fn labeled_pty_input(data_b64: &str, header: &str, allow_enter: bool) -> Result<String, RpcError> {
    let data = decode_base64_bounded(data_b64, MAX_PTY_INPUT)
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let text = std::str::from_utf8(&data).map_err(|_| RpcError::invalid_params("input must be UTF-8"))?;
    let body = if allow_enter { text.strip_suffix('\r').unwrap_or(text) } else { text };
    if body.trim().is_empty() || body.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        return Err(RpcError::invalid_params("input must be nonempty single-line text"));
    }
    if header.len() + text.len() > MAX_PTY_INPUT {
        return Err(RpcError::invalid_params("input and sender header exceed 65536 bytes"));
    }
    Ok(encode_base64(format!("{header}{text}").as_bytes()))
}

fn guarded_agent_params(st: &HostState, mut params: SessionWriteInputParams) -> Result<Value, RpcError> {
    let (_, tab) = find_tab(&st.catalog, &params.session_id)?;
    if params.expect_run_generation.is_some_and(|generation| generation != tab.run_generation) {
        return Err(RpcError::generation_mismatch("target run changed"));
    }
    let activity = st.activities.get(&tab.id);
    let Some(pty_id) = tab.pty_id.filter(|_| {
        running_close_target(tab) && !busy(&st.ops, &tab.id) && !is_overlay(tab)
    }) else {
        return Err(conflict("target is not an active agent run"));
    };
    let foreground = activity.filter(|a| a.run_generation == tab.run_generation)
        .and_then(|a| a.foreground.as_ref());
    let direct_pi = matches!(&tab.executor, ExecutorSpec::Command { argv, .. }
        if argv.first().and_then(|arg| Path::new(arg).file_name()).is_some_and(|name| name == "pi" || name == "pi-coding-agent"));
    let foreground_pid = foreground.filter(|fg| {
        direct_pi && matches!(tab.runtime, TabRuntimeState::Running { pid, .. } if pid == fg.pid)
            && (runtime_agent(&tab.id, tab.run_generation, activity) == Some("pi")
                || matches!(fg.comm.as_str(), "node" | "nodejs" | "bun"))
    }).map(|fg| fg.pid).filter(|pid| *pid != 0)
        .ok_or_else(|| RpcError::permission_denied("cannot verify a supported interactive Pi target"))?;
    if !st.term.supports_feature(GUARDED_AGENT_WRITE) {
        return Err(RpcError::new(ErrorKind::Unavailable, "Terminal does not support guarded agent input", None));
    }
    params.expect_run_generation = Some(tab.run_generation);
    let mut wire = json!(params);
    wire["guarded_agent"] = json!({"pty_id":pty_id, "foreground_pid":foreground_pid});
    Ok(wire)
}

fn conflict(message: &str) -> RpcError {
    RpcError::new(ErrorKind::Conflict, message, None)
}

fn terminal_unavailable() -> RpcError {
    RpcError::new(
        ErrorKind::Unavailable,
        "terminal connection unavailable",
        None,
    )
}

fn room_not_found() -> RpcError {
    RpcError::room_not_found("room not found")
}
fn tab_limit() -> RpcError {
    RpcError::room_tab_limit("room tab limit reached")
}

#[cfg(all(test, unix))]
pub(crate) mod tests;

#[cfg(all(test, unix))]
mod plugin_tests {
    use super::*;
    use tests::{Fixture, fixture_catalog};

    fn register(
        host: &HostService,
        generation: u64,
        topics: &[PluginEventTopic],
    ) -> Arc<PluginOutbox> {
        let out = Arc::new(PluginOutbox::default());
        host.plugin_transition(
            None,
            Some((generation, topics, &out, &AtomicBool::new(true))),
            || {},
        );
        out
    }

    fn receive(out: &PluginOutbox) -> Option<Value> {
        out.next(&mut 0)
            .map(|line| serde_json::from_slice(&line).unwrap())
    }

    fn snapshot(
        host: &HostService,
        generation: u64,
        out: &PluginOutbox,
    ) -> PluginVisibleStateGetResult {
        let snap = host.plugin_snapshot(generation, |snapshot| {
            assert!(out.priority(&json!(snapshot), true));
            snapshot
        });
        assert_eq!(receive(out).unwrap(), json!(snap));
        snap
    }

    fn status(state: AgentState) -> AgentStatus {
        AgentStatus {
            state,
            kind: None,
            progress: None,
            records: Vec::new(),
            status_ms: 0,
            app: Some("raw-app".into()),
            msg: Some("raw-msg".into()),
            title: Some("raw-title".into()),
        }
    }

    #[tokio::test]
    async fn ut05_plugin_only_activity_is_fifo_and_requery_converges_from_10_12_11() {
        let f = Fixture::new(fixture_catalog()).await;
        let host = &f.host;
        let first = host.lock().catalog.rooms[0].tabs[0].id.clone();
        let room = host.lock().catalog.rooms[0].id.clone();
        let second = host
            .move_tab(
                tests::CHILD,
                SessionMoveTarget::ExistingRoom { room_id: room },
            )
            .unwrap()
            .session
            .session_id;
        let write = |id: &str, state| {
            let mut st = host.lock();
            assert!(st.subs.is_empty());
            update_status(st.activities.get_mut(id).unwrap(), Some(status(state)));
            HostService::activity_changed(&mut st, "", id);
        };
        let out = register(host, 7, &[PluginEventTopic::AgentStatus]);
        assert_eq!(receive(&out).unwrap()["params"]["reason"], "initial");
        for i in 0..10 {
            write(
                &first,
                if i % 2 == 0 {
                    AgentState::Blocked
                } else {
                    AgentState::Working
                },
            );
        }
        assert!(
            receive(&out).is_none(),
            "events are held before the first snapshot"
        );
        let initial = snapshot(host, 7, &out);
        assert_eq!(initial.event_seq, 10);
        assert_eq!(initial.activities.len(), 2);
        write(&first, AgentState::Blocked);
        write(&first, AgentState::Working);
        write(&second, AgentState::Blocked);
        let earlier = receive(&out).unwrap()["params"].clone();
        let latest = receive(&out).unwrap()["params"].clone();
        let missed = receive(&out).unwrap()["params"].clone();
        assert_eq!(
            (earlier["event_seq"].as_u64(), latest["event_seq"].as_u64()),
            (Some(11), Some(12))
        );
        assert_eq!(earlier["tab_id"], first);
        assert_eq!(latest["tab_id"], first);
        assert_eq!(missed["tab_id"], second);
        assert_eq!(latest["instance_gen"], 7);
        for event in [&earlier, &latest, &missed] {
            assert!(!event.to_string().contains("raw-"));
        }
        let mut applied = initial.event_seq;
        let mut requery = false;
        for delta in [&latest, &earlier] {
            let seq = delta["event_seq"].as_u64().unwrap();
            if seq > applied {
                applied = seq;
            } else {
                requery = true;
            }
        }
        assert_eq!(applied, 12);
        assert!(requery, "12→11 must lead to a fresh snapshot");
        let refreshed = snapshot(host, 7, &out);
        assert_eq!(refreshed.event_seq, 13);
        for activity in refreshed.activities {
            assert_eq!(
                activity.state,
                Some(if activity.tab_id == first {
                    AgentState::Working
                } else {
                    AgentState::Blocked
                })
            );
        }

        {
            let mut st = host.lock();
            let tab = &mut st.catalog.rooms[0].tabs[0];
            tab.run_generation += 1;
            let blank = blank_activity(tab);
            st.activities.insert(first.clone(), blank);
            HostService::activity_changed(&mut st, "", &first);
        }
        let restarted = receive(&out).unwrap()["params"].clone();
        assert_eq!(restarted["tab_id"], first);
        assert_eq!(restarted["run_generation"], 2);
        assert_eq!(restarted["activity_seq"], 0);
        assert!(restarted["state"].is_null());

        write(&first, AgentState::Working);
        let new_run = receive(&out).unwrap()["params"].clone();
        assert_eq!(new_run["activity_seq"], missed["activity_seq"]);
        assert_ne!(new_run["tab_id"], missed["tab_id"]);
        assert_ne!(new_run["run_generation"], missed["run_generation"]);
    }

    #[tokio::test]
    async fn ut04_visible_projection_and_hide_use_only_previous_visible_identity() {
        let mut catalog = fixture_catalog();
        let hidden_id = catalog.rooms[1].id.clone();
        let hidden_tab = catalog.rooms[1].tabs[0].id.clone();
        let room = catalog.rooms[0].id.clone();
        let visible = &mut catalog.rooms[0].tabs[0];
        let tab_id = visible.id.clone();
        visible.parent_session_id = Some(hidden_tab.clone());
        visible.parent_host_id = Some(catalog.host_id.clone());
        visible.plugin_origin = Some(PluginTabOrigin::ActionTui {
            plugin_name: "test".into(),
            source_digest: "digest".into(),
            action_id: "test".into(),
            mode: ddg_agents_proto::plugin::PluginTuiMode::Tab,
            scope_room_id: Some(hidden_id.clone()),
            scope_tab_id: Some(hidden_tab.clone()),
        });
        visible.executor = ExecutorSpec::Command {
            argv: vec!["cat".into()],
            env: BTreeMap::from([("TEST_PRIVATE".into(), "secret".into())]),
        };
        let f = Fixture::new(catalog).await;
        let host = &f.host;
        let out = register(
            host,
            7,
            &[PluginEventTopic::Tab, PluginEventTopic::AgentStatus],
        );
        assert_eq!(receive(&out).unwrap()["params"]["reason"], "initial");
        {
            let mut st = host.lock();
            let activity = st.activities.get_mut(&tab_id).unwrap();
            update_status(activity, Some(status(AgentState::Working)));
            activity.foreground = Some(ForegroundHint {
                pid: 123,
                comm: "test".into(),
                script_hint: Some("script-secret".into()),
            });
            update_status(
                st.activities.get_mut(&hidden_tab).unwrap(),
                Some(status(AgentState::Blocked)),
            );
        }
        let snap = snapshot(host, 7, &out);
        assert_eq!(snap.catalog, host.plugin_catalog());
        assert_eq!(snap.activities.len(), 1);
        let text = json!(snap).to_string();
        for secret in [
            &hidden_id[..],
            &hidden_tab,
            "parent_host_id",
            "scope_room_id",
            "scope_tab_id",
            "TEST_PRIVATE",
            "raw-app",
            "raw-msg",
            "raw-title",
            "script-secret",
        ] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        host.plugin_badge_set(7, "test", badge(&room, Some(&tab_id), "x"))
            .unwrap();
        {
            let mut st = host.lock();
            let (room_pos, tab_pos) = tab_position(&st.catalog, &tab_id).unwrap();
            let tab = remove_room_tab(&mut st.catalog.rooms[room_pos], tab_pos);
            let destination = st
                .catalog
                .rooms
                .iter_mut()
                .find(|room| room.id == hidden_id)
                .unwrap();
            append_room_tab(destination, tab);
            host.catalog_changed(&mut st);
            HostService::activity_changed(&mut st, &hidden_id, &tab_id);
            assert!(st.ops.plugin.badges.is_empty());
        }
        let event = receive(&out).unwrap()["params"].clone();
        assert_eq!(
            event,
            json!({
                "type":"tab_changed","instance_gen":7,"event_seq":1,"host_id":"test",
                "room_id":room,"tab_id":tab_id,"run_generation":1,"kind":"hidden"
            })
        );
        assert!(receive(&out).is_none());
        {
            let mut st = host.lock();
            let (r, t) = tab_position(&st.catalog, &tab_id).unwrap();
            let tab = remove_room_tab(&mut st.catalog.rooms[r], t);
            let destination = st.catalog.rooms.iter_mut().find(|candidate| candidate.id == room).unwrap();
            append_room_tab(destination, tab);
            host.catalog_changed(&mut st);
        }
        let moved = receive(&out).unwrap()["params"].clone();
        assert_eq!(moved["kind"], "moved");
        assert_eq!(moved["room_id"], room);
        assert!(!moved.to_string().contains(&hidden_id));
    }

    fn badge(room: &str, tab: Option<&str>, key: &str) -> PluginBadgeSetParams {
        PluginBadgeSetParams {
            room_id: room.into(),
            tab_id: tab.map(str::to_owned),
            key: key.into(),
            icon: "icon".into(),
            label: format!("\x1b[31m\u{202e}{}", "a".repeat(30)),
            detail: Some(format!("\x1b]0;private\x07{}", "b".repeat(125))),
        }
    }

    #[tokio::test]
    async fn ut04_badge_caps_owner_cleanup_and_old_generation_are_independent() {
        let f = Fixture::new(fixture_catalog()).await;
        let host = &f.host;
        let room = host.lock().catalog.rooms[0].id.clone();
        let tab = host.lock().catalog.rooms[0].tabs[0].id.clone();
        let targets = {
            let mut st = host.lock();
            let template = st.catalog.rooms[0].tabs[0].clone();
            (0..9)
                .map(|_| {
                    let mut other = template.clone();
                    other.id = generate_session_id().unwrap();
                    let id = other.id.clone();
                    st.catalog.rooms[0].tabs.push(other);
                    id
                })
                .collect::<Vec<_>>()
        };
        register(host, 1, &[]);
        register(host, 2, &[]);
        let clear = PluginBadgeClearParams {
            room_id: room.clone(),
            tab_id: Some(tab.clone()),
            key: "x".into(),
        };
        host.plugin_badge_set(1, "first", badge(&room, Some(&tab), "x"))
            .unwrap();
        host.plugin_badge_clear(2, clear.clone()).unwrap();
        assert_eq!(host.lock().ops.plugin.badges[0].1.plugin_name, "first");
        host.plugin_badge_set(2, "second", badge(&room, Some(&tab), "x"))
            .unwrap();
        for key in ["y", "z"] {
            host.plugin_badge_set(2, "second", badge(&room, Some(&tab), key))
                .unwrap();
        }
        let limit = host
            .plugin_badge_set(1, "first", badge(&room, Some(&tab), "q"))
            .unwrap_err();
        assert_eq!(limit.data.code.as_deref(), Some("plugin_badge_limit"));
        for target in &targets[..7] {
            for key in ["1", "2", "3", "4"] {
                host.plugin_badge_set(1, "first", badge(&room, Some(target), key))
                    .unwrap();
            }
        }
        assert_eq!(host.lock().ops.plugin.badges.len(), 32);
        let limit = host
            .plugin_badge_set(1, "first", badge(&room, Some(&targets[7]), "q"))
            .unwrap_err();
        assert_eq!(limit.data.code.as_deref(), Some("plugin_badge_limit"));
        host.plugin_badge_set(1, "first", badge(&room, Some(&tab), "x")).unwrap();
        let (hidden, hidden_tab) = {
            let st = host.lock();
            (
                st.catalog.rooms[1].id.clone(),
                st.catalog.rooms[1].tabs[0].id.clone(),
            )
        };
        let hidden_err = host
            .plugin_badge_set(1, "first", badge(&hidden, Some(&hidden_tab), "x"))
            .unwrap_err();
        let missing_err = host
            .plugin_badge_set(1, "first", badge("missing", Some("missing"), "x"))
            .unwrap_err();
        assert_eq!(hidden_err.data.kind, ErrorKind::NotFound);
        assert_eq!(json!(hidden_err), json!(missing_err));
        let _ = register(host, 3, &[]);
        host.plugin_transition(Some(1), None, || {});
        host.plugin_badge_set(3, "first", badge(&room, Some(&tab), "x"))
            .unwrap();
        assert!(host.plugin_badge_clear(1, clear).is_err());
        host.plugin_transition(Some(1), None, || {});
        {
            let mut st = host.lock();
            assert_eq!(st.ops.plugin.badges.len(), 4);
            let replacement = &st
                .ops
                .plugin
                .badges
                .iter()
                .find(|(generation, _)| *generation == 3)
                .unwrap()
                .1;
            assert_eq!(replacement.label, "a".repeat(24));
            assert_eq!(
                replacement.detail.as_deref(),
                Some("b".repeat(120).as_str())
            );
            let (r, t) = tab_position(&st.catalog, &tab).unwrap();
            remove_room_tab(&mut st.catalog.rooms[r], t);
            host.catalog_changed(&mut st);
            assert!(st.ops.plugin.badges.is_empty());
        }
    }
}
