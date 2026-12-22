//! Private service registry and revocable, OS-verified loopback TCP relay.

use super::{Catalog, HostService, HostState, TabRecord, TabRuntimeState, busy, find_tab, is_overlay};
use crate::quic_listener::OperatorGrant;
use ddg_agents_proto::terminal::{PtyInfo, PtyListResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    future::{Future, pending, poll_fn},
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::Path,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{DuplexStream, copy_bidirectional},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::spawn_blocking,
    time::{Instant, MissedTickBehavior, interval_at, sleep, sleep_until, timeout},
};
use uuid::Uuid;

pub(super) mod inspect;
#[cfg(all(test, unix))]
mod tests;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Protocol {
    Tcp,
    Udp,
    Datagram,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct ServiceId(String);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ListenerKey {
    owner: Process,
    proto: Protocol,
    bind_addr: Ipv4Addr,
    port: u16,
    socket_token: u64,
}

impl ListenerKey {
    fn eligible(self) -> bool {
        self.port != 0 && self.bind_addr == Ipv4Addr::LOCALHOST
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Process {
    pid: u32,
    start: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TcpPeerProof {
    client_addr: SocketAddrV4,
    server_addr: SocketAddrV4,
}

trait ProcessTreeInspector: Send + Sync {
    fn listeners(&self, root: Process) -> io::Result<Vec<ListenerKey>>;
    // False means the original listener is intact but the accepted FD has not been proven.
    fn verify_tcp_connection(&self, root: Process, expected: ListenerKey, proof: TcpPeerProof) -> io::Result<bool>;
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Run {
    session: String,
    generation: u64,
}

impl From<&TabRecord> for Run {
    fn from(tab: &TabRecord) -> Self {
        Self { session: tab.id.clone(), generation: tab.run_generation }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ParentScope {
    host: String,
    run: Run,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Service {
    #[serde(rename = "serviceId")]
    id: ServiceId,
    protocol: Protocol,
    port: u16,
}

struct Binding {
    scope: ParentScope,
    owner: Run,
    root: Process,
    endpoint: Endpoint,
    live: watch::Sender<()>,
    approvals: HashMap<(ParentScope, String, Uuid), watch::Sender<()>>,
}

enum Endpoint {
    Socket(ListenerKey),
    Adapter(Option<oneshot::Sender<AdapterPipe>>),
}

impl Binding {
    fn protocol(&self) -> Protocol {
        match self.endpoint {
            Endpoint::Socket(key) => key.proto,
            Endpoint::Adapter(_) => Protocol::Datagram,
        }
    }
}

// Approvals and opens can hold at most 48 of the QUIC listener's 64 slots.
// Adapters use local IPC and do not consume QUIC slots.
struct Slots(Arc<Semaphore>);

impl Slots {
    fn new(capacity: usize) -> Self {
        Self(Arc::new(Semaphore::new(capacity)))
    }

    fn take(&self) -> io::Result<OwnedSemaphorePermit> {
        self.0.clone().try_acquire_owned().map_err(|_| io::ErrorKind::WouldBlock.into())
    }
}

struct Registry {
    entries: Mutex<HashMap<ServiceId, Binding>>,
    approvals: Slots,
    opens: Slots,
    #[cfg(unix)]
    adapters: Slots,
    // Async ordering gate; neither the Host lock nor the entries lock spans a scan.
    refresh: tokio::sync::Mutex<HashMap<ParentScope, ScanStamp>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            approvals: Slots::new(16),
            opens: Slots::new(32),
            #[cfg(unix)]
            adapters: Slots::new(16),
            refresh: tokio::sync::Mutex::default(),
        }
    }
}

struct ScanStamp {
    scanned_at: Instant,
    roots: HashMap<Run, Process>,
    term: std::sync::Weak<super::TermConn>,
}

const PERIODIC_SCAN_WINDOW: Duration = Duration::from_millis(150);

impl Registry {
    fn reconcile(&self, scope: &ParentScope, mut listeners: HashMap<ListenerKey, (Run, Process)>) {
        let mut entries = self.entries.lock().expect("service registry lock");
        entries.retain(|_, binding| {
            let Endpoint::Socket(key) = binding.endpoint else { return true; };
            binding.scope != *scope || (listeners.get(&key)
                .is_some_and(|(run, root)| *run == binding.owner && *root == binding.root)
                && listeners.remove(&key).is_some())
        });
        for (key, (owner, root)) in listeners {
            if key.eligible() {
                // A UUID collision must not replace another binding.
                loop {
                    let id = ServiceId(format!("svc_{}", Uuid::new_v4()));
                    if let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(id) {
                        entry.insert(Binding { scope: scope.clone(), endpoint: Endpoint::Socket(key), owner, root, live: watch::channel(()).0, approvals: HashMap::new() });
                        break;
                    }
                }
            }
        }
    }

    fn retain(&self, mut keep: impl FnMut(&Binding) -> bool) {
        self.entries.lock().expect("service registry lock").retain(|_, binding| keep(binding));
    }

    fn revoke_parent(&self, session_id: &str, generation: u64) {
        let matches = |run: &Run| run.session == session_id && run.generation == generation;
        self.entries.lock().expect("service registry lock").retain(|_, b| {
            b.approvals.retain(|(scope, _, _), _| !matches(&scope.run));
            !matches(&b.scope.run) && !matches(&b.owner)
        });
    }

    fn revoke_service(&self, id: &ServiceId) {
        self.entries.lock().expect("service registry lock").remove(id);
    }

    #[cfg(test)]
    fn snapshot(&self, scope: &ParentScope) -> Vec<Service> {
        self.snapshot_with(scope, |_| false)
    }

    fn snapshot_with(&self, scope: &ParentScope, owns: impl Fn(&Run) -> bool) -> Vec<Service> {
        self.entries.lock().expect("service registry lock").iter()
            .filter(|(_, b)| match b.endpoint {
                Endpoint::Socket(_) => &b.scope == scope,
                Endpoint::Adapter(ref pending) => pending.is_some() && owns(&b.owner),
            })
            .map(|(id, b)| Service { id: id.clone(), protocol: b.protocol(), port: match b.endpoint {
                Endpoint::Socket(key) => key.port,
                Endpoint::Adapter(_) => 0, // No network destination.
            } })
            .collect()
    }

    fn open_tcp(&self, scope: &ParentScope, id: &ServiceId) -> io::Result<(Process, ListenerKey, watch::Receiver<()>)> {
        let entries = self.entries.lock().expect("service registry lock");
        let b = entries.get(id).filter(|b| &b.scope == scope).ok_or_else(denied)?;
        let Endpoint::Socket(key) = b.endpoint else { return Err(io::ErrorKind::Unsupported.into()); };
        if key.proto != Protocol::Tcp { return Err(io::ErrorKind::Unsupported.into()); }
        Ok((b.root, key, b.live.subscribe()))
    }

    async fn fenced<T>(&self, mut live: watch::Receiver<()>, approval: Option<&watch::Receiver<()>>, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let check = live.clone();
        let mut consent = approval.cloned();
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = live.changed() => Err(denied()),
            _ = async {
                match &mut consent {
                    Some(consent) => { let _ = consent.changed().await; }
                    None => pending::<()>().await,
                }
            } => Err(denied()),
            // Hold the lock for a single Tokio I/O poll to order it against revocation.
            result = poll_fn(|cx| {
                let _guard = self.entries.lock().expect("service registry lock");
                if check.has_changed().is_err() || approval.is_some_and(|a| a.has_changed().is_err()) {
                    return Poll::Ready(Err(denied()));
                }
                work.as_mut().poll(cx)
            }) => result,
        }
    }
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct PtyRoot {
    pty: u32,
    process: Process,
}

pub(super) async fn verified_pty_roots(term: &super::TermConn, run_dir: &Path, raw_live: &[PtyInfo]) -> RestorableRoots {
    if raw_live.is_empty() || !cfg!(any(target_os = "linux", target_os = "macos")) {
        return RestorableRoots::default();
    }
    // Root recovery is best-effort; don't delay startup for the normal Core RPC timeout.
    timeout(Duration::from_secs(1), async {
        let socket = run_dir.join("holder.sock");
        let initial = raw_live.to_vec();
        let probe = socket.clone();
        let candidates = spawn_blocking(move || {
            let pid = crate::daemon_swap::socket_pid(&probe).ok()??;
            RootCandidates::sample(&initial, pid)
        }).await.ok()??;
        let fresh: PtyListResult = term.call("pty.list", serde_json::json!({})).await.ok()?;
        let roots = spawn_blocking(move || {
            if crate::daemon_swap::socket_pid(&socket).ok().flatten() != Some(candidates.holder.pid) {
                return RestorableRoots::default();
            }
            candidates.confirm(&fresh.ptys)
        }).await.ok()?;
        term.is_alive().then_some(roots)
    }).await.ok().flatten().unwrap_or_default()
}

struct RootCandidates {
    holder: Process,
    roots: HashMap<Run, PtyRoot>,
}

#[derive(Default)]
pub(super) struct RestorableRoots(HashMap<Run, PtyRoot>);

impl RootCandidates {
    // Sample the raw subscription before any filtering; an excluded PTY can still cause a collision.
    fn sample(live: &[PtyInfo], holder_pid: u32) -> Option<Self> {
        let holder = inspect::identity(holder_pid)?;
        let roots: HashMap<_, _> = unique_live_ptys(live).filter_map(|info| {
            let process = inspect::holder_pty_root(holder, info.pid)?;
            let run = Run { session: info.session_id.clone(), generation: info.run_generation };
            Some((run, PtyRoot { pty: info.pty_id, process }))
        }).collect();
        (!roots.is_empty()).then_some(Self { holder, roots })
    }

    // The follow-up list must be from the same connection, after the first OS samples.
    fn confirm(self, live: &[PtyInfo]) -> RestorableRoots {
        RestorableRoots(unique_live_ptys(live).filter_map(|info| {
            let run = Run { session: info.session_id.clone(), generation: info.run_generation };
            let root = *self.roots.get(&run)?;
            (root.pty == info.pty_id && root.process.pid == info.pid
                && inspect::holder_pty_root(self.holder, info.pid) == Some(root.process))
                .then_some((run, root))
        }).collect())
    }
}

fn unique_live_ptys(ptys: &[PtyInfo]) -> impl Iterator<Item = &PtyInfo> {
    let mut sessions = HashMap::new();
    let mut ids = HashMap::new();
    let mut pids = HashMap::new();
    for info in ptys {
        *sessions.entry(info.session_id.as_str()).or_insert(0usize) += 1;
        *ids.entry(info.pty_id).or_insert(0usize) += 1;
        *pids.entry(info.pid).or_insert(0usize) += 1;
    }
    ptys.iter().filter(move |info| {
        !info.session_id.is_empty() && info.run_generation != 0 && info.pid != 0
            && sessions[info.session_id.as_str()] == 1 && ids[&info.pty_id] == 1 && pids[&info.pid] == 1
    })
}

fn unique_catalog_root(catalog: &Catalog, run: &Run, root: PtyRoot) -> bool {
    let mut tabs = catalog.rooms.iter().flat_map(|room| &room.tabs).filter(|tab| {
        tab.id == run.session || tab.pty_id == Some(root.pty)
            || matches!(tab.runtime, TabRuntimeState::Running { pty_id, pid }
                if pty_id == root.pty || pid == root.process.pid)
    });
    tabs.next().is_some_and(|tab| {
        tab.id == run.session && tab.run_generation == run.generation
            && pty_identity(tab) == Some((root.pty, root.process.pid))
    }) && tabs.next().is_none()
}

#[derive(Default)]
pub(super) struct SessionServices {
    registry: Arc<Registry>,
    roots: HashMap<Run, PtyRoot>,
    // Catalog lineage alone has no parent generation. Only authenticated, observed
    // local creates can supply the missing edge; never infer it after a restart.
    parents: HashMap<Run, Run>,
}

impl SessionServices {
    pub(super) fn capture_root(&mut self, tab: &TabRecord) {
        if let Some((pty, pid)) = pty_identity(tab)
            && let Some(process) = inspect::identity(pid)
        {
            self.roots.insert(Run::from(tab), PtyRoot { pty, process });
        }
    }

    pub(super) fn from_startup_roots(before: &Catalog, catalog: &Catalog, verified: RestorableRoots) -> Self {
        let roots = verified.0.into_iter().filter(|(run, root)| {
            unique_catalog_root(before, run, *root) && unique_catalog_root(catalog, run, *root)
        }).collect();
        Self { roots, ..Self::default() }
    }

    pub(super) fn revalidate_roots(&mut self, before: &Catalog, catalog: &Catalog, verified: RestorableRoots, core_changed: bool) {
        // Reconnect is only a filter: a dropped pin must never be relearned from a later snapshot.
        self.roots.retain(|run, root| {
            verified.0.get(run) == Some(root)
                && unique_catalog_root(before, run, *root) && unique_catalog_root(catalog, run, *root)
        });
        self.parents.retain(|child, parent| {
            !core_changed && self.roots.contains_key(child) && self.roots.contains_key(parent)
        });
    }

    pub(super) fn revoke_run(&mut self, session: &str, generation: u64) {
        let run = Run { session: session.into(), generation };
        self.roots.remove(&run);
        self.registry.revoke_parent(session, generation);
    }

    pub(super) fn clear_bindings(&self) {
        self.registry.retain(|_| false);
    }
}

fn pty_identity(tab: &TabRecord) -> Option<(u32, u32)> {
    let TabRuntimeState::Running { pty_id, pid } = tab.runtime else { return None };
    (Some(pty_id) == tab.pty_id && pid != 0 && !is_overlay(tab) && tab.plugin_origin.is_none())
        .then_some((pty_id, pid))
}

fn current<'a>(catalog: &'a Catalog, run: &Run) -> Option<&'a TabRecord> {
    let (_, tab) = find_tab(catalog, &run.session).ok()?;
    (tab.run_generation == run.generation).then_some(tab)
}

fn same_root(catalog: &Catalog, run: &Run, root: PtyRoot) -> bool {
    current(catalog, run).and_then(pty_identity) == Some((root.pty, root.process.pid))
}

fn valid_edge(catalog: &Catalog, child: &Run, parent: &Run) -> bool {
    current(catalog, child).is_some_and(|tab| {
        tab.parent_session_id.as_deref() == Some(&parent.session)
            && tab.parent_host_id.as_ref().is_none_or(|host| host == &catalog.host_id)
    }) && current(catalog, parent).is_some()
}

impl HostState {
    pub(super) fn prune_services(&mut self) {
        let services = &mut self.ops.services;
        services.roots.retain(|run, root| same_root(&self.catalog, run, *root));
        services.parents.retain(|child, parent| valid_edge(&self.catalog, child, parent));
        self.prune_service_bindings();
    }

    fn prune_service_bindings(&self) {
        self.ops.services.registry.entries.lock().expect("service registry lock").retain(|_, b| {
            b.approvals.retain(|(scope, _, _), _| self.owns(scope, &b.owner));
            self.owns(&b.scope, &b.owner) && self.service_root(&b.owner) == Some(b.root)
        });
    }

    pub(super) fn session_service_parent(&self, caller: &super::Caller, token: &str) -> Option<TabRecord> {
        if caller.is_remote || caller.host_id != self.catalog.host_id {
            return None;
        }
        let auth = self.tokens.verify(token).ok()?;
        if auth.session_id != caller.session_id { return None; }
        let run = Run { session: auth.session_id, generation: auth.run_generation };
        self.service_root(&run)?;
        current(&self.catalog, &run).cloned()
    }

    pub(super) fn record_service_child(&mut self, child: &TabRecord, parent: &TabRecord) {
        let parent = Run::from(parent);
        let child = Run::from(child);
        if self.service_root(&parent).is_some() && self.service_root(&child).is_some()
            && valid_edge(&self.catalog, &child, &parent)
        {
            self.ops.services.parents.insert(child, parent);
        }
    }

    fn service_root(&self, run: &Run) -> Option<Process> {
        let root = *self.ops.services.roots.get(run)?;
        (same_root(&self.catalog, run, root) && !busy(&self.ops, &run.session)).then_some(root.process)
    }

    fn can_access(&self, scope: &ParentScope, binding: &Binding) -> bool {
        match binding.endpoint {
            Endpoint::Socket(_) => &binding.scope == scope,
            Endpoint::Adapter(_) => self.owns(scope, &binding.owner),
        }
    }

    fn owns(&self, scope: &ParentScope, owner: &Run) -> bool {
        if scope.host != self.catalog.host_id || !self.term.is_alive() { return false; }
        let mut seen = HashSet::new();
        let mut run = owner;
        while seen.insert(run) && self.service_root(run).is_some() {
            if *run == scope.run { return true; }
            let Some(parent) = self.ops.services.parents.get(run) else { break };
            if !valid_edge(&self.catalog, run, parent) { break; }
            run = parent;
        }
        false
    }
}

const TCP_PROOF_DEADLINE: Duration = Duration::from_millis(500);
pub(crate) const TCP_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

pub(crate) struct Consent {
    registry: Arc<Registry>,
    service_id: ServiceId,
    consumer: (ParentScope, String, Uuid),
    _permit: OwnedSemaphorePermit,
    pub(crate) live: watch::Receiver<()>,
}

impl Consent {
    pub(crate) async fn fenced<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        self.registry.fenced(self.live.clone(), None, work).await
    }
}

impl Drop for Consent {
    fn drop(&mut self) {
        let mut entries = self.registry.entries.lock().expect("service registry lock");
        if let Some(binding) = entries.get_mut(&self.service_id)
            && binding.approvals.get(&self.consumer).is_some_and(|sender| sender.subscribe().same_channel(&self.live))
        {
            binding.approvals.remove(&self.consumer);
        }
    }
}

pub(crate) struct ApprovedService {
    registry: Arc<Registry>,
    service: watch::Receiver<()>,
    pub(crate) consent: watch::Receiver<()>,
    consumer: (ParentScope, String, Uuid),
    _permit: OwnedSemaphorePermit,
}

impl ApprovedService {
    pub(crate) async fn fenced<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        self.registry.fenced(self.service.clone(), Some(&self.consent), work).await
    }
}

#[cfg(unix)]
pub(crate) struct AdapterPeer(Process);

#[cfg(unix)]
impl AdapterPeer {
    pub(crate) fn from_pid(pid: u32) -> Option<Self> {
        inspect::identity(pid).map(Self)
    }
}

#[cfg(unix)]
pub(crate) struct AdapterRegistration {
    registry: Arc<Registry>,
    pub(crate) id: ServiceId,
    pub(crate) open: oneshot::Receiver<AdapterPipe>,
    pub(crate) live: watch::Receiver<()>,
    _permit: OwnedSemaphorePermit,
    root: Process,
    peer: Process,
}

type AdapterPipe = (DuplexStream, watch::Receiver<()>, watch::Receiver<()>, oneshot::Sender<()>);

#[cfg(unix)]
impl AdapterRegistration {
    pub(crate) fn observe_peer(&self) -> impl Future<Output = io::Result<()>> + use<> {
        let (root, peer) = (self.root, self.peer);
        async move {
            loop {
                timeout(TCP_PROOF_DEADLINE, spawn_blocking(move || verify_adapter_peer(root, peer)))
                    .await?.map_err(io::Error::other)??;
                sleep(TCP_REFRESH_INTERVAL).await;
            }
        }
    }

    pub(crate) async fn relay_fenced(&self, consent: &watch::Receiver<()>, work: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        self.registry.fenced(self.live.clone(), Some(consent), work).await
    }
}

#[cfg(unix)]
impl Drop for AdapterRegistration {
    fn drop(&mut self) { self.registry.revoke_service(&self.id); }
}

#[cfg(unix)]
fn verify_adapter_peer(root: Process, peer: Process) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    { inspect::lineage(root, peer).map(|_| ()) }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    { let _ = (root, peer); Err(io::ErrorKind::Unsupported.into()) }
}

impl HostService {
    #[cfg(unix)]
    pub(crate) async fn register_service_adapter(&self, token: &str, peer: AdapterPeer) -> io::Result<AdapterRegistration> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        { let _ = (token, peer); Err(io::ErrorKind::Unsupported.into()) }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let (owner, scope, root) = {
                let st = self.lock();
                let auth = st.tokens.verify(token).map_err(|_| denied())?;
                let owner = Run { session: auth.session_id, generation: auth.run_generation };
                let scope = ParentScope { host: st.catalog.host_id.clone(), run: owner.clone() };
                let root = st.service_root(&owner).ok_or_else(denied)?;
                (owner, scope, root)
            };
            // Bind the registration to this process identity, not merely its PID or FD.
            let AdapterPeer(peer) = peer;
            spawn_blocking(move || verify_adapter_peer(root, peer)).await.map_err(io::Error::other)??;
            let _op = self.reload_gate.try_read().map_err(|_| denied())?;
            let st = self.lock();
            let auth = st.tokens.verify(token).map_err(|_| denied())?;
            if auth.session_id != owner.session || auth.run_generation != owner.generation
                || !st.owns(&scope, &owner) || st.service_root(&owner) != Some(root) { return Err(denied()); }
            let registry = st.ops.services.registry.clone();
            let permit = registry.adapters.take()?;
            let (send, open) = oneshot::channel();
            let (notify, live) = watch::channel(());
            let id = {
                let mut entries = registry.entries.lock().expect("service registry lock");
                loop {
                    let id = ServiceId(format!("svc_{}", Uuid::new_v4()));
                    if let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(id.clone()) {
                        entry.insert(Binding { scope, owner, root, endpoint: Endpoint::Adapter(Some(send)), live: notify, approvals: HashMap::new() });
                        break id;
                    }
                }
            };
            Ok(AdapterRegistration { registry, id, open, live, _permit: permit, root, peer })
        }
    }

    pub(crate) fn claim_service_adapter(&self, id: &ServiceId, approval: &ApprovedService, pipe: DuplexStream, connected: watch::Receiver<()>, ready: oneshot::Sender<()>) -> io::Result<()> {
        let mut entries = approval.registry.entries.lock().expect("service registry lock");
        let binding = entries.get_mut(id).ok_or_else(denied)?;
        if !binding.approvals.get(&approval.consumer)
            .is_some_and(|send| send.subscribe().same_channel(&approval.consent)) { return Err(denied()); }
        let Endpoint::Adapter(pending) = &mut binding.endpoint else { return Err(io::ErrorKind::Unsupported.into()); };
        pending.take().ok_or_else(denied)?.send((pipe, approval.consent.clone(), connected, ready)).map_err(|_| denied())
    }

    pub(crate) fn service_scope(&self, parent: String, generation: u64) -> ParentScope {
        ParentScope { host: self.lock().catalog.host_id.clone(), run: Run { session: parent, generation } }
    }

    pub(crate) async fn scan_services(&self, scope: &ParentScope, force: bool) -> io::Result<()> {
        self.refresh_services(scope, Arc::new(inspect::OsInspector), force).await
    }

    pub(crate) fn list_services(&self, scope: &ParentScope, grant: &OperatorGrant) -> io::Result<Vec<Service>> {
        let st = self.lock();
        if !grant.is_live() || !st.owns(scope, &scope.run) { return Err(denied()); }
        st.prune_service_bindings();
        Ok(st.ops.services.registry.snapshot_with(scope, |owner| st.owns(scope, owner)))
    }

    pub(crate) fn is_service_adapter(&self, scope: &ParentScope, id: &ServiceId) -> bool {
        let st = self.lock();
        st.ops.services.registry.entries.lock().expect("service registry lock").get(id)
            .is_some_and(|b| st.can_access(scope, b) && b.protocol() == Protocol::Datagram)
    }

    pub(crate) fn reserve_service_approval(&self) -> io::Result<OwnedSemaphorePermit> {
        self.lock().ops.services.registry.approvals.take()
    }

    pub(crate) fn approve_service(&self, scope: &ParentScope, grant: &OperatorGrant, consumer: Uuid, id: ServiceId, permit: OwnedSemaphorePermit) -> io::Result<Consent> {
        let st = self.lock();
        if !grant.is_live() || !st.owns(scope, &scope.run) { return Err(denied()); }
        st.prune_service_bindings();
        let registry = st.ops.services.registry.clone();
        let consumer = (scope.clone(), grant.lease.operator_session_id.clone(), consumer);
        let (send, live) = watch::channel(());
        {
            let mut entries = registry.entries.lock().expect("service registry lock");
            let binding = entries.get_mut(&id).filter(|b| st.can_access(scope, b)).ok_or_else(denied)?;
            match binding.protocol() {
                Protocol::Udp => return Err(io::ErrorKind::Unsupported.into()),
                Protocol::Datagram if matches!(binding.endpoint, Endpoint::Adapter(None)) => return Err(denied()),
                _ => {},
            }
            binding.approvals.insert(consumer.clone(), send);
        }
        Ok(Consent { registry, service_id: id, consumer, live, _permit: permit })
    }

    pub(crate) fn revoke_approval(&self, scope: &ParentScope, grant: &OperatorGrant, consumer: Uuid, id: &ServiceId) -> io::Result<()> {
        let st = self.lock();
        if !grant.is_live() { return Err(denied()); }
        let mut entries = st.ops.services.registry.entries.lock().expect("service registry lock");
        if let Some(binding) = entries.get_mut(id).filter(|b| st.can_access(scope, b)) {
            binding.approvals.remove(&(scope.clone(), grant.lease.operator_session_id.clone(), consumer));
        }
        Ok(())
    }

    pub(crate) fn approved_service(&self, scope: &ParentScope, grant: &OperatorGrant, consumer: Uuid, id: &ServiceId, datagram: bool) -> io::Result<ApprovedService> {
        let st = self.lock();
        if !grant.is_live() || !st.owns(scope, &scope.run) { return Err(denied()); }
        st.prune_service_bindings();
        let registry = st.ops.services.registry.clone();
        let consumer = (scope.clone(), grant.lease.operator_session_id.clone(), consumer);
        let (service, consent) = {
            let entries = registry.entries.lock().expect("service registry lock");
            let binding = entries.get(id).filter(|b| st.can_access(scope, b)).ok_or_else(denied)?;
            if binding.protocol() != if datagram { Protocol::Datagram } else { Protocol::Tcp } {
                return Err(io::ErrorKind::Unsupported.into());
            }
            let sender = binding.approvals.get(&consumer).ok_or_else(denied)?;
            (binding.live.subscribe(), sender.subscribe())
        };
        let permit = registry.opens.take()?;
        Ok(ApprovedService { registry, service, consent, consumer, _permit: permit })
    }

    pub(crate) async fn relay_service(&self, scope: &ParentScope, id: &ServiceId, approval: &ApprovedService, client: DuplexStream, ready: oneshot::Sender<()>) -> io::Result<()> {
        self.relay_tcp(scope, id, Arc::new(inspect::OsInspector), client, Some((approval, ready))).await
    }

    async fn refresh_services(&self, scope: &ParentScope, inspector: Arc<dyn ProcessTreeInspector>, force: bool) -> io::Result<()> {
        let registry = self.lock().ops.services.registry.clone();
        let mut refresh = registry.refresh.lock().await;
        refresh.retain(|_, stamp| stamp.scanned_at.elapsed() < PERIODIC_SCAN_WINDOW);
        let (roots, term) = {
            let st = self.lock();
            if !st.owns(scope, &scope.run) {
                refresh.remove(scope);
                registry.reconcile(scope, HashMap::new());
                return Err(denied());
            }
            let roots: HashMap<_, _> = st.ops.services.roots.iter()
                .filter(|(run, _)| st.owns(scope, run))
                .map(|(run, root)| (run.clone(), root.process))
                .collect();
            (roots, st.term.clone())
        };
        if !force && refresh.get(scope).is_some_and(|stamp| stamp.roots == roots && stamp.term.ptr_eq(&Arc::downgrade(&term))) {
            return Ok(());
        }
        refresh.remove(scope);
        let scanned_roots = roots.clone();
        let scan = spawn_blocking(move || {
            let mut listeners = HashMap::new();
            let mut destinations = HashMap::new();
            for (run, root) in roots {
                for key in inspector.listeners(root)?.into_iter().collect::<HashSet<_>>() {
                    if key.eligible() {
                        *destinations.entry((key.proto, key.port)).or_insert(0usize) += 1;
                        listeners.insert(key, (run.clone(), root));
                    }
                }
            }
            // Two observations for one destination cannot be addressed by socket token.
            listeners.retain(|key, _| destinations[&(key.proto, key.port)] == 1);
            Ok::<_, io::Error>(listeners)
        }).await.map_err(io::Error::other).and_then(|result| result);
        let st = self.lock();
        if !Arc::ptr_eq(&st.term, &term) || !st.owns(scope, &scope.run) {
            registry.reconcile(scope, HashMap::new());
            return Err(denied());
        }
        match scan {
            Ok(mut verified) => {
                verified.retain(|_, (run, root)| st.owns(scope, run) && st.service_root(run) == Some(*root));
                registry.reconcile(scope, verified);
                if scanned_roots == st.ops.services.roots.iter()
                    .filter(|(run, _)| st.owns(scope, run))
                    .map(|(run, root)| (run.clone(), root.process)).collect()
                {
                    refresh.insert(scope.clone(), ScanStamp { scanned_at: Instant::now(), roots: scanned_roots, term: Arc::downgrade(&term) });
                }
                Ok(())
            }
            Err(error) => {
                registry.reconcile(scope, HashMap::new());
                Err(error)
            }
        }
    }

    async fn relay_tcp(
        &self,
        scope: &ParentScope,
        id: &ServiceId,
        inspector: Arc<dyn ProcessTreeInspector>,
        // Keep arbitrary caller code out of the registry lock used by fenced I/O.
        mut client: DuplexStream,
        approval: Option<(&ApprovedService, oneshot::Sender<()>)>,
    ) -> io::Result<()> {
        let consent = approval.as_ref().map(|(a, _)| &a.consent).cloned();
        let (registry, (root, expected, mut live)) = {
            let st = self.lock();
            if !st.owns(scope, &scope.run) { return Err(denied()); }
            // Recheck the binding's run and root at open, not just the parent scope.
            st.prune_service_bindings();
            let registry = st.ops.services.registry.clone();
            let binding = registry.open_tcp(scope, id)?;
            (registry, binding)
        };
        let server_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, expected.port);
        let deadline = Instant::now() + TCP_PROOF_DEADLINE;
        let mut stream = tokio::select! {
            biased;
            _ = sleep_until(deadline) => return Err(denied()),
            result = registry.fenced(live.clone(), consent.as_ref(), TcpStream::connect(server_addr)) => result?,
        };
        let SocketAddr::V4(client_addr) = stream.local_addr()? else { return Err(denied()) };
        if *client_addr.ip() != Ipv4Addr::LOCALHOST || client_addr.port() == 0 {
            return Err(denied());
        }
        let proof = TcpPeerProof { client_addr, server_addr };
        let check_peer = || {
            let inspector = inspector.clone();
            async {
                match spawn_blocking(move || inspector.verify_tcp_connection(root, expected, proof)).await {
                    Ok(Ok(proven)) => Ok(proven),
                    _ => {
                        registry.revoke_service(id);
                        Err(denied())
                    }
                }
            }
        };

        // Do not even poll the client until the exact stream has been proven.
        tokio::select! {
            biased;
            _ = live.changed() => return Err(denied()),
            _ = sleep_until(deadline) => return Err(denied()),
            result = async {
                let max = Duration::from_millis(25);
                let mut backoff = Duration::from_millis(5);
                while !check_peer().await? {
                    sleep(backoff).await;
                    backoff = (2 * backoff).min(max);
                }
                Ok::<_, io::Error>(())
            } => result?,
        }

        if let Some((approval, ready)) = approval {
            approval.fenced(async { ready.send(()).map_err(|_| denied()) }).await?;
        }

        let mut refresh = interval_at(Instant::now() + TCP_REFRESH_INTERVAL, TCP_REFRESH_INTERVAL);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let relay = registry.fenced(live.clone(), consent.as_ref(), async {
            copy_bidirectional(&mut client, &mut stream).await.map(|_| ())
        });
        tokio::pin!(relay);
        loop {
            tokio::select! {
                biased;
                _ = refresh.tick() => {},
                result = &mut relay => return result,
            }
            // Pause copying while the listener inventory and the same peer are revalidated.
            tokio::select! {
                biased;
                _ = live.changed() => return Err(denied()),
                result = timeout(TCP_PROOF_DEADLINE, async {
                    self.refresh_services(scope, inspector.clone(), false).await.map_err(|_| denied())?;
                    if !check_peer().await? { return Err(denied()); }
                    Ok(())
                }) => result.map_err(|_| denied())??,
            }
        }
    }
}
