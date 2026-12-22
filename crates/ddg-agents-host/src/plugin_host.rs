//! Approved stdio JSON-RPC backends. The trust store, not manual placement,
//! controls which plugin processes can start.

use crate::host_service::HostService;
use crate::plugin_store::{Entry, Stage, Store, discover_manifest, io_error, read_manifest, sha256};
use ddg_agents_proto::host::{
    RoomCreateParams, RoomRenameParams, TabCloseParams, TabCreateParams, TabRestartParams,
};
use ddg_agents_proto::plugin::{
    ExpectedOldState, ManifestDiscovery, PluginActionSpec, PluginBadgeClearParams, PluginBadgeSetParams,
    PluginCapability, PluginEvent, PluginHelloParams, PluginHelloResult, PluginInfo, PluginManifest,
    PluginMethodSpec, PluginResyncReason, PluginSource, PluginStatus, PluginTabOrigin,
    PluginVisibleStateGetParams, UNSUPPORTED_PLUGIN_PROTOCOL, admin, is_valid_ext_method,
    is_valid_plugin_name, require_plugin_protocol,
};
use ddg_agents_proto::rpc::{ErrorKind, Notification, Request, Response, RpcError};
use ddg_agents_proto::terminal::{PtyKillParams, PtyListResult};
use ddg_agents_update::archive::{
    ExtractPolicy, PackageTree, extract_tar_gz_with_policy, extract_zip_with_policy,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock, oneshot};
use tokio::task::JoinHandle;

#[derive(Default)]
struct Generation {
    gate: RwLock<()>,
    active: AtomicBool,
    draining: AtomicBool,
}

impl Generation {
    fn accepting(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.draining.load(Ordering::Acquire)
    }
}

// Cancellation is also a rollback path: never leave the previous generation draining.
struct Drain<'a>(&'a Generation);

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        self.0.draining.store(false, Ordering::Release);
    }
}

enum ApprovalChange {
    Keep,
    Write(Box<Entry>),
    Remove,
}

struct PreparedSnapshot {
    stage: Stage,
    tree: PackageTree,
    manifest: PluginManifest,
    old_state: ExpectedOldState,
}

const MAX_LINE: usize = 4 * 1024 * 1024;
const STDIO_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Lanes {
    priority: VecDeque<(Vec<u8>, Option<u64>)>,
    bytes: usize,
    events: VecDeque<PluginEvent>,
    resync: Option<(u64, u64, PluginResyncReason)>,
    waiting_snapshot: bool,
    snapshot_ticket: Option<u64>,
    next_ticket: u64,
    failed: bool,
}

#[derive(Default)]
pub(crate) struct PluginOutbox {
    lanes: Mutex<Lanes>,
    ready: Notify,
    failed: Notify,
}

impl PluginOutbox {
    pub(crate) fn priority(&self, value: &impl serde::Serialize, snapshot: bool) -> bool {
        // Serialize directly into the remaining byte budget, including the line delimiter.
        let mut q = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        if q.failed {
            return false;
        }
        let mut line = LimitedLine {
            bytes: Vec::new(),
            limit: MAX_LINE - q.bytes,
        };
        if q.priority.len() == 32
            || serde_json::to_writer(&mut line, value).is_err()
            || io::Write::write_all(&mut line, b"\n").is_err()
        {
            q.failed = true;
            self.failed.notify_one();
            return false;
        }
        let ticket = snapshot.then(|| {
            q.next_ticket += 1;
            q.events.clear();
            // This snapshot already covers a queued overflow (but not the initial notice).
            if matches!(q.resync, Some((_, _, PluginResyncReason::Overflow))) {
                q.resync = None;
            }
            q.waiting_snapshot = true;
            q.snapshot_ticket = Some(q.next_ticket);
            q.next_ticket
        });
        q.bytes += line.bytes.len();
        q.priority.push_back((line.bytes, ticket));
        self.ready.notify_one();
        true
    }

    pub(crate) fn initial(&self, generation: u64, seq: u64) {
        let mut q = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        q.resync = Some((generation, seq, PluginResyncReason::Initial));
        q.waiting_snapshot = true;
        self.ready.notify_one();
    }

    pub(crate) fn event(&self, generation: u64, seq: u64, event: PluginEvent) {
        let mut q = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        if q.events.len() == 64 {
            q.events.clear();
            q.waiting_snapshot = true;
            q.snapshot_ticket = None;
            // An undelivered initial notice already requires a fresh snapshot.
            if !matches!(q.resync, Some((_, _, PluginResyncReason::Initial))) {
                q.resync = Some((generation, seq, PluginResyncReason::Overflow));
            }
        } else {
            q.events.push_back(event);
        }
        self.ready.notify_one();
    }

    fn close(&self) {
        *self.lanes.lock().unwrap_or_else(|p| p.into_inner()) = Lanes {
            failed: true,
            ..Lanes::default()
        };
    }

    pub(crate) fn next(&self, burst: &mut u8) -> Option<Vec<u8>> {
        let mut q = self.lanes.lock().unwrap_or_else(|p| p.into_inner());
        if q.failed {
            return None;
        }
        let ready_event = q.resync.is_some() || (!q.waiting_snapshot && !q.events.is_empty());
        if (!ready_event || *burst < 8)
            && let Some((line, ticket)) = q.priority.pop_front()
        {
            q.bytes -= line.len();
            *burst = (*burst + 1).min(8);
            if ticket.is_some() && q.snapshot_ticket == ticket {
                q.waiting_snapshot = false;
                q.snapshot_ticket = None;
            }
            return Some(line);
        }
        if !ready_event {
            return None;
        }
        *burst = 0;
        let event = if let Some((instance_gen, event_seq, reason)) = q.resync.take() {
            PluginEvent::StateResyncRequired {
                instance_gen,
                event_seq,
                reason,
            }
        } else {
            q.events.pop_front().expect("ready event")
        };
        let mut line = serde_json::to_vec(&Notification::new("plugin.event", json!(event)))
            .expect("serializable event");
        line.push(b'\n');
        Some(line)
    }
}

struct LimitedLine {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for LimitedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("plugin priority byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PluginInstance {
    manifest: PluginManifest,
    methods: Vec<PluginMethodSpec>,
    outbox: Arc<PluginOutbox>,
    host: Weak<HostService>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
    alive: Arc<AtomicBool>,
    next_id: AtomicU64,
    instance_gen: u64,
    generation: Arc<Generation>,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl PluginInstance {
    fn request_stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = stop.send(());
        }
    }

    async fn stop(&self) {
        self.request_stop();
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let unavailable = || {
            RpcError::new(
                ErrorKind::PluginUnavailable,
                format!("plugin {:?} is unavailable", self.manifest.name),
                None,
            )
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if !self.alive.load(Ordering::Acquire) {
                return Err(unavailable());
            }
            if pending.len() >= 32 {
                return Err(RpcError::with_code(
                    ErrorKind::Unavailable,
                    "plugin_overloaded",
                    "plugin has too many in-flight calls",
                    None,
                ));
            }
            pending.insert(id, tx);
        }
        let _pending = PendingCall {
            instance: self,
            id,
        };
        if !self
            .outbox
            .priority(&Request::new(id, method, params), false)
        {
            return Err(unavailable());
        }
        let resp = tokio::time::timeout(Duration::from_millis(self.manifest.timeout_ms), rx)
            .await
            .map_err(|_| RpcError::new(
                ErrorKind::PluginUnavailable,
                format!("plugin {:?} timed out on {method} after {}ms", self.manifest.name, self.manifest.timeout_ms),
                None,
            ))?
            .map_err(|_| unavailable())?;
        match resp.error {
            Some(err) => Err(err),
            None => Ok(resp.result.unwrap_or(Value::Null)),
        }
    }
}

struct PendingCall<'a> {
    instance: &'a PluginInstance,
    id: u64,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        self.instance.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        self.request_stop();
    }
}

pub struct PluginHost {
    host: OnceLock<Weak<HostService>>,
    plugins: Mutex<HashMap<String, Arc<PluginInstance>>>,
    children: Mutex<HashMap<u32, u64>>,
    store: OnceLock<Result<Store, String>>,
    names: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    stages: Mutex<HashMap<String, PreparedSnapshot>>,
    next_generation: AtomicU64,
}

impl PluginHost {
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            host: OnceLock::new(),
            plugins: Mutex::new(HashMap::new()),
            children: Mutex::new(HashMap::new()),
            store: OnceLock::new(),
            names: Mutex::new(HashMap::new()),
            stages: Mutex::new(HashMap::new()),
            next_generation: AtomicU64::new(1),
        })
    }

    pub fn owns_pid(&self, pid: u32) -> bool {
        self.children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&pid)
    }

    /// Cold start only: load verified, nonrevoked approvals. Manual placements
    /// are discovery/preparation input, never an execution source.
    pub async fn load_dir(self: &Arc<Self>, plugins_dir: &Path, host: Weak<HostService>) {
        let Some(service) = host.upgrade() else {
            return;
        };
        let _ = self.host.set(host.clone());
        let owner = self.clone();
        let root = service.paths.plugin_store_dir();
        let host_id = service.host_id.clone();
        let plugins_dir = plugins_dir.to_owned();
        drop(service);
        let result = tokio::task::spawn_blocking(move || {
            owner.store.get_or_init(|| {
                let store = Store::open(root, &plugins_dir, host_id)?;
                // Seed the approved inventory before management can access the store.
                if let Ok(trust) = store.read()
                    && let Some(host) = owner.host.get().and_then(Weak::upgrade)
                {
                    host.plugin_inventory_start(trust.entries.into_values().map(|entry| approved_info(entry, None)));
                }
                Ok(store)
            });
            owner.store().and_then(Store::read)
        }).await.map_err(io_error).and_then(|r| r);
        let trust = match result {
            Ok(trust) => trust,
            Err(e) => {
                eprintln!("ddg-host: plugin approvals unavailable: {e}");
                return;
            }
        };
        let mut startups = tokio::task::JoinSet::new();
        for (name, entry) in trust.entries {
            if !entry.revoked && require_plugin_protocol(entry.protocol_version).is_ok() {
                let plugins = self.clone();
                let host = host.clone();
                startups.spawn(async move {
                    if let Err(e) = plugins.reload(&name, host).await {
                        eprintln!("ddg-host: plugin {name:?} not started: {e}");
                    }
                });
            }
        }
        while startups.join_next().await.is_some() {}
    }

    pub fn inventory(&self, manual_dir: &Path) -> Result<Vec<PluginInfo>, String> {
        self.inventory_for(manual_dir, self.store()?.read()?)
    }

    fn inventory_for(&self, manual_dir: &Path, trust: crate::plugin_store::Trust) -> Result<Vec<PluginInfo>, String> {
        let mut found = self.manual_plugins(manual_dir)?.into_iter().filter_map(|(dir, manifest)| {
            let ManifestDiscovery::Supported(m) = manifest else { return None; };
            Some(PluginInfo {
                name: m.name,
                version: m.version,
                source: PluginSource::Manual { dir: dir.to_string_lossy().into_owned() },
                status: PluginStatus::Unapproved,
                capabilities: m.capabilities,
                methods: Vec::new(),
                actions: m.actions,
                action_rev: None,
                error: None,
            })
        }).collect::<Vec<_>>();
        let running = self.plugins.lock().unwrap_or_else(|p| p.into_inner());
        found.extend(trust.entries.into_values().map(|entry| {
            let instance = running.get(&entry.name).map(Arc::as_ref);
            let mut info = approved_info(entry, instance);
            if instance.is_some_and(|i| !i.generation.accepting()) {
                info.methods.clear();
            }
            info
        }));
        found.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(found)
    }

    pub fn inspect_readonly(&self, manual_dir: &Path, host_id: &str, name: &str) -> Result<admin::InspectReadonlyResult, String> {
        let trust = self.store()?.read()?;
        let old_state = trust.state(name);
        let plugin = self.inventory_for(manual_dir, trust)?.into_iter().filter(|p| p.name == name)
            .max_by_key(|p| p.status != PluginStatus::Unapproved);
        Ok(admin::InspectReadonlyResult { host_id: host_id.into(), old_state, plugin })
    }

    pub fn execution_root(&self, origin: &PluginTabOrigin) -> Result<PathBuf, String> {
        let (name, digest) = origin_parts(origin);
        let trust = self.store()?.read()?;
        let entry = trust.entries.get(name).filter(|e| !e.revoked && source_digest(e) == digest)
            .ok_or("plugin_revoked")?;
        self.store()?.executable(entry).map(|(dir, _)| dir)
    }

    pub(crate) fn store(&self) -> Result<&Store, String> {
        match self.store.get() {
            Some(Ok(store)) => Ok(store),
            Some(Err(e)) => Err(e.clone()),
            None => Err("plugin_store_unavailable".into()),
        }
    }

    pub(crate) fn name_lock(&self, name: &str) -> Arc<AsyncMutex<()>> {
        let mut names = self.names.lock().unwrap_or_else(|p| p.into_inner());
        names.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = names.get(name).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        names.insert(name.into(), Arc::downgrade(&lock));
        lock
    }

    pub(crate) fn manual_plugins(
        &self,
        dir: &Path,
    ) -> Result<Vec<(PathBuf, ManifestDiscovery)>, String> {
        let store = self.store()?;
        store.check_manual_root(dir)?;
        let dirs = match fs::read_dir(dir) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error(e)),
        };
        let mut found = Vec::new();
        for dir in dirs {
            let dir = dir.map_err(io_error)?;
            if dir.file_type().map_err(io_error)?.is_dir() {
                store.check_manual_root(&dir.path())?;
                match discover_manifest(&dir.path()) {
                    Ok(Some((manifest, _))) => found.push((dir.path(), manifest)),
                    Ok(None) => {}
                    Err(e) => eprintln!(
                        "ddg-host: skipping manual plugin in {:?}: {e}",
                        dir.path()
                    ),
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(found)
    }

    pub(crate) fn trust_prepare(
        &self,
        manual_dir: &Path,
        name: &str,
    ) -> Result<admin::TrustPrepareResult, String> {
        let store = self.store()?;
        let mut matches = self
            .manual_plugins(manual_dir)?
            .into_iter()
            .filter(|(_, m)| match m {
                ManifestDiscovery::Supported(m) => m.name == name,
                ManifestDiscovery::Unsupported { name: declared, .. } => declared.as_deref() == Some(name),
            });
        let (dir, manifest) = matches.next().ok_or("plugin_not_found")?;
        if matches.next().is_some() {
            return Err("ambiguous_manual_plugin".into());
        }
        if let ManifestDiscovery::Unsupported { error, .. } = manifest {
            return Err(error);
        }
        store.check_manual_root(&dir)?;
        let old_state = store.read()?.state(name);
        let stage = store.stage()?;
        let tree = store.freeze_manual(&dir, &stage)?;
        let (manifest, _) = read_manifest(&stage.package())?.ok_or("missing manifest")?;
        if manifest.name != name {
            return Err("manifest_changed".into());
        }
        manifest.validate_package_entrypoints()?;
        let result = admin::TrustPrepareResult {
            stage_id: stage.id.clone(),
            package_tree_sha256: tree.package_tree_sha256.clone(),
            manifest: manifest.clone(),
            old_state: old_state.clone(),
        };
        self.stages
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                stage.id.clone(),
                PreparedSnapshot {
                    stage,
                    tree,
                    manifest,
                    old_state,
                },
            );
        Ok(result)
    }

    pub(crate) fn stage_abort(&self, stage_id: &str) {
        self.stages
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(stage_id);
    }

    pub(crate) async fn trust_commit(
        self: &Arc<Self>,
        params: admin::TrustCommitParams,
        host: Weak<HostService>,
    ) -> Result<(), String> {
        let prepared = self
            .stages
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&params.stage_id)
            .ok_or("stage_not_found")?;
        if prepared.tree.package_tree_sha256 != params.expected_tree_sha256 {
            return Err("integrity_error: approved snapshot digest differs".into());
        }
        if prepared.old_state != params.expected_old_state {
            return Err("revision_conflict".into());
        }
        let entry = Entry::approved(
            prepared.manifest,
            PluginSource::ManualSnapshot {
                package_tree_sha256: params.expected_tree_sha256,
            },
        );
        self.install(
            entry,
            &params.expected_old_state,
            prepared.stage,
            prepared.tree,
            host,
        )
        .await
    }

    pub(crate) fn link_prepare(&self, dir: &Path) -> Result<admin::LinkPrepareResult, String> {
        let dir = dir.canonicalize().map_err(io_error)?;
        let (manifest, manifest_sha256) = read_manifest(&dir)?.ok_or("missing manifest")?;
        let old_state = self.store()?.read()?.state(&manifest.name);
        Ok(admin::LinkPrepareResult {
            canonical_dir: dir
                .into_os_string()
                .into_string()
                .map_err(|_| "non-UTF-8 plugin directory")?,
            manifest_sha256,
            manifest,
            old_state,
        })
    }

    pub(crate) async fn link_commit(
        self: &Arc<Self>,
        params: admin::LinkCommitParams,
        host: Weak<HostService>,
    ) -> Result<(), String> {
        let read_approved = || {
            let dir = Path::new(&params.canonical_dir);
            if dir.canonicalize().ok().as_deref() != Some(dir) {
                return Err("manifest_changed".into());
            }
            let (manifest, digest) = read_manifest(dir)
                .map_err(|error| {
                    if error.starts_with(UNSUPPORTED_PLUGIN_PROTOCOL) { error }
                    else { "manifest_changed".into() }
                })?
                .ok_or("manifest_changed")?;
            if digest != params.expected_manifest_sha256 {
                return Err("manifest_changed".into());
            }
            Ok::<_, String>(manifest)
        };
        let first = read_approved()?;
        let lock = self.name_lock(&first.name);
        let _name = lock.lock().await;
        self.store()?
            .read()?
            .check(&first.name, &params.expected_old_state)?;
        let manifest = read_approved()?;
        let entry = Entry::approved(
            manifest,
            PluginSource::LocalLink {
                canonical_dir: params.canonical_dir,
            },
        );
        let candidate = self.start_candidate(&entry, host).await?;
        self.replace(
            &first.name,
            &params.expected_old_state,
            ApprovalChange::Write(Box::new(entry)),
            Some(candidate),
        )
        .await
    }

    pub(crate) async fn release_install(
        self: &Arc<Self>,
        params: admin::ReleaseInstallParams,
        mut asset: impl Read + Seek + Send + 'static,
        host: Weak<HostService>,
    ) -> Result<(), String> {
        if host.upgrade().as_ref().map(|h| &h.host_id) != Some(&params.expected_host_id) {
            return Err("host_id_mismatch".into());
        }
        let meta = params.expected_release_meta;
        let owner = self.clone();
        let asset_name = params.asset_name;
        let digest = params.expected_asset_sha256;
        let size = params.asset_size;
        let (tree, stage, asset_name, digest) = tokio::task::spawn_blocking(move || {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            let len = io::copy(&mut asset.by_ref().take(64 * 1024 * 1024 + 1), &mut hash)
                .map_err(io_error)?;
            if len == 0 || len > 64 * 1024 * 1024 || len != size
                || format!("{:x}", hash.finalize()) != digest
            {
                return Err("integrity_error: asset size or digest differs".into());
            }
            asset.rewind().map_err(io_error)?;
            let stage = owner.store()?.stage()?;
            let package = stage.package();
            let policy = ExtractPolicy::plugin();
            let tree = if asset_name.ends_with(".zip") {
                extract_zip_with_policy(asset, &package, policy)
            } else if asset_name.ends_with(".tar.gz") {
                extract_tar_gz_with_policy(asset, &package, policy)
            } else {
                return Err("unsupported plugin asset format".into());
            }.map_err(io_error)?.expect("plugin policy collects package metadata");
            Ok::<_, String>((tree, stage, asset_name, digest))
        }).await.map_err(io_error)??;
        let (manifest, _) = read_manifest(&stage.package())?.ok_or("missing manifest")?;
        manifest.validate_package_entrypoints()?;
        if manifest.name != meta.plugin_name
            || manifest.version != meta.version
            || tree.package_tree_sha256 != params.expected_tree_sha256
        {
            return Err("integrity_error: release manifest or digest differs".into());
        }
        let entry = Entry::approved(
            manifest,
            PluginSource::Release {
                repo: meta.repo,
                release_id: meta.release_id,
                tag: meta.tag,
                asset_name,
                asset_sha256: digest,
                package_tree_sha256: params.expected_tree_sha256,
            },
        );
        self.install(entry, &params.expected_old_state, stage, tree, host)
            .await
    }

    async fn install(
        self: &Arc<Self>,
        entry: Entry,
        expected: &ExpectedOldState,
        stage: Stage,
        tree: PackageTree,
        host: Weak<HostService>,
    ) -> Result<(), String> {
        let lock = self.name_lock(&entry.name);
        let _name = lock.lock().await;
        let store = self.store()?;
        store.read()?.check(&entry.name, expected)?;
        let owner = self.clone();
        let (entry, _stage) = tokio::task::spawn_blocking(move || {
            owner.store()?.install(&stage, &entry, tree)?;
            Ok::<_, String>((entry, stage))
        }).await.map_err(io_error)??;
        let candidate = self.start_candidate(&entry, host).await?;
        let name = entry.name.clone();
        self.replace(
            &name,
            expected,
            ApprovalChange::Write(Box::new(entry)),
            Some(candidate),
        )
        .await
    }

    pub(crate) async fn reload(
        self: &Arc<Self>,
        name: &str,
        host: Weak<HostService>,
    ) -> Result<(), String> {
        let lock = self.name_lock(name);
        let _name = lock.lock().await;
        let trust = self.store()?.read()?;
        let entry = trust.entries.get(name).ok_or("approval_required")?;
        let candidate = self.start_candidate(entry, host).await?;
        self.replace(
            name,
            &trust.state(name),
            ApprovalChange::Keep,
            Some(candidate),
        )
        .await
    }

    pub(crate) async fn revoke(&self, name: &str) -> Result<(), String> {
        let lock = self.name_lock(name);
        let _name = lock.lock().await;
        let trust = self.store()?.read()?;
        let mut entry = trust.entries.get(name).cloned().ok_or("plugin_not_found")?;
        entry.revoked = true;
        self.replace(name, &trust.state(name), ApprovalChange::Write(Box::new(entry)), None)
            .await
    }

    pub(crate) async fn uninstall(&self, name: &str) -> Result<(), String> {
        self.remove(name, false).await
    }

    pub(crate) async fn unlink(&self, name: &str) -> Result<(), String> {
        self.remove(name, true).await
    }

    async fn remove(&self, name: &str, link_only: bool) -> Result<(), String> {
        let lock = self.name_lock(name);
        let _name = lock.lock().await;
        let trust = self.store()?.read()?;
        let entry = trust.entries.get(name).ok_or("plugin_not_found")?;
        if link_only != matches!(entry.source, PluginSource::LocalLink { .. }) {
            return Err("plugin_source_mismatch".into());
        }
        self.replace(name, &trust.state(name), ApprovalChange::Remove, None)
            .await
    }

    async fn start_candidate(
        self: &Arc<Self>,
        entry: &Entry,
        host: Weak<HostService>,
    ) -> Result<Arc<PluginInstance>, String> {
        let digest = source_digest(entry);
        let owner = self.clone();
        let entry = entry.clone();
        let (dir, manifest) = tokio::task::spawn_blocking(move || owner.store()?.executable(&entry))
            .await.map_err(io_error)??;
        let instance_gen = self.next_generation.fetch_add(1, Ordering::Relaxed);
        spawn_plugin(manifest, &dir, host, Arc::downgrade(self), instance_gen, digest).await
    }

    // The caller holds the name lock across precheck, spawn, drain and publication.
    // No await between the durable commit and publishing the new generation.
    async fn replace(
        &self,
        name: &str,
        expected: &ExpectedOldState,
        change: ApprovalChange,
        candidate: Option<Arc<PluginInstance>>,
    ) -> Result<(), String> {
        let old = self
            .plugins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
            .cloned();
        let drain = old.as_ref().map(|old| {
            old.generation.draining.store(true, Ordering::Release);
            Drain(&old.generation)
        });
        let gate = if let Some(old) = &old {
            match tokio::time::timeout(Duration::from_secs(2), old.generation.gate.write()).await {
                Ok(gate) => Some(gate),
                Err(_) => {
                    drop(drain);
                    if let Some(candidate) = candidate {
                        candidate.stop().await;
                    }
                    return Err("plugin_busy_drain_timeout".into());
                }
            }
        } else {
            None
        };
        let store = self.store()?;
        let result = if candidate
            .as_ref()
            .is_some_and(|c| !c.alive.load(Ordering::Acquire))
        {
            Err("plugin candidate exited before commit".into())
        } else {
            match change {
                ApprovalChange::Keep => store.read().and_then(|trust| trust.check(name, expected)),
                ApprovalChange::Write(entry) => store.commit(name, expected, Some(*entry)),
                ApprovalChange::Remove => store.commit(name, expected, None),
            }
        };
        if let Err(e) = result {
            drop(gate);
            drop(drain);
            if let Some(candidate) = candidate {
                candidate.stop().await;
            }
            return Err(e);
        }
        let publish = || {
            let mut plugins = self.plugins.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(old) = &old {
                old.generation.active.store(false, Ordering::Release);
                old.outbox.close();
                old.request_stop();
            }
            if let Some(candidate) = &candidate {
                candidate
                    .generation
                    .active
                    .store(candidate.alive.load(Ordering::Acquire), Ordering::Release);
                plugins.insert(name.into(), candidate.clone());
            } else {
                plugins.remove(name);
            }
        };
        if let Some(host) = candidate
            .as_ref()
            .or(old.as_ref())
            .and_then(|p| p.host.upgrade())
            .or_else(|| self.host.get().and_then(Weak::upgrade))
        {
            // Still under the name lock: the committed revision for this name cannot change.
            let inventory = store.read().ok().map(|mut trust| {
                let info = trust.entries.remove(name).map(|entry| approved_info(entry, candidate.as_deref()));
                (name.to_owned(), info)
            });
            host.plugin_transition_with_inventory(
                old.as_ref().map(|p| p.instance_gen),
                candidate.as_ref().map(|p| {
                    (
                        p.instance_gen,
                        &p.manifest.subscriptions[..],
                        &p.outbox,
                        p.alive.as_ref(),
                    )
                }),
                inventory,
                publish,
            );
        } else {
            publish();
        }
        drop(gate);
        drop(drain);
        if let Some(old) = old {
            old.stop().await;
        }
        Ok(())
    }

    pub fn discover_methods(&self) -> Vec<Value> {
        let guard = self.plugins.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        let mut names: Vec<&String> = guard.keys().collect();
        names.sort();
        for name in names {
            if let Some(inst) = guard.get(name)
                && inst.alive.load(Ordering::Relaxed)
                && inst.generation.accepting()
            {
                for m in &inst.methods {
                    out.push(json!({
                        "name": m.name,
                        "summary": m.description.clone().unwrap_or_else(|| format!("Plugin {} method", inst.manifest.name)),
                        "paramStructure": "by-name",
                        "params": [{
                            "name": "params",
                            "required": false,
                            "schema": m.params_schema.clone().unwrap_or_else(|| json!({"type": "object"})),
                        }],
                        "result": {
                            "name": "result",
                            "schema": m.result_schema.clone().unwrap_or_else(|| json!({})),
                        }
                    }));
                }
            }
        }
        out
    }

    pub(crate) async fn action_run(
        &self,
        host: &HostService,
        p: ddg_agents_proto::host::PluginActionRunParams,
        eligible: impl Fn() -> bool,
    ) -> Result<ddg_agents_proto::host::PluginActionRunResult, RpcError> {
        use ddg_agents_proto::host::PluginActionRunResult;

        if !is_valid_plugin_name(&p.plugin) || !is_valid_plugin_name(&p.action_id) {
            return Err(RpcError::invalid_params("invalid plugin name or action ID"));
        }
        let lock = self.name_lock(&p.plugin);
        let name = lock.lock().await;
        if !eligible() {
            return Err(RpcError::permission_denied("action requires a local operator connection"));
        }
        let trust = self.store().and_then(Store::read).map_err(crate::admin::plugin_error)?;
        let entry = trust.entries.get(&p.plugin).filter(|entry| !entry.revoked)
            .ok_or_else(|| RpcError::permission_denied("plugin is not approved"))?;
        require_plugin_protocol(entry.protocol_version).map_err(crate::admin::plugin_error)?;
        if p.expected_action_rev != entry.entry_revision {
            return Err(RpcError::new(ErrorKind::Conflict, "plugin action revision changed", None));
        }
        let active = self.plugins.lock().unwrap_or_else(|e| e.into_inner()).get(&p.plugin)
            .filter(|i| i.alive.load(Ordering::Acquire) && i.generation.accepting())
            .cloned().ok_or_else(|| RpcError::new(ErrorKind::PluginUnavailable, "plugin is not active", None))?;
        let action = entry.approved_actions.iter().find(|action| match action {
            PluginActionSpec::Rpc { id, .. } | PluginActionSpec::Tui { id, .. } => id == &p.action_id,
        }).ok_or_else(|| RpcError::not_found("plugin action not found"))?;
        if !active.manifest.actions.contains(action) {
            return Err(RpcError::permission_denied("action does not match the active plugin"));
        }
        match action {
            PluginActionSpec::Rpc { scope, method, default_params, .. } => {
                if !is_valid_ext_method(&p.plugin, method) || !active.methods.iter().any(|m| &m.name == method) {
                    return Err(RpcError::not_found("action RPC was not declared by the active plugin"));
                }
                host.plugin_action_scope(&p, *scope)?;
                let _gate = active.generation.gate.try_read().map_err(|_| crate::admin::draining())?;
                drop(name);
                let result = active.call(method, default_params.clone().unwrap_or_else(|| json!({}))).await?;
                Ok(PluginActionRunResult::Rpc { result })
            }
            PluginActionSpec::Tui { scope, label, argv, mode, .. } => {
                host.plugin_action_tui(p, source_digest(entry), label.clone(), argv.clone(), (*mode, *scope), || {
                    eligible() && active.alive.load(Ordering::Acquire) && active.generation.accepting()
                }).await
            }
        }
    }

    pub async fn call_ext(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let Some(rest) = method.strip_prefix("ext.") else {
            return Err(RpcError::not_found(format!("unknown method {method:?}")));
        };
        let Some((plugin_name, _)) = rest.split_once('.') else {
            return Err(RpcError::invalid_params(format!(
                "invalid extension method {method:?} (expected ext.<plugin>.<action>)"
            )));
        };
        if !is_valid_ext_method(plugin_name, method) {
            return Err(RpcError::invalid_params(format!(
                "invalid extension method name {method:?}"
            )));
        }
        let inst = self
            .plugins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(plugin_name)
            .cloned();
        let Some(inst) = inst else {
            if let Ok(trust) = self.store().and_then(Store::read)
                && let Some(entry) = trust.entries.get(plugin_name).filter(|entry| !entry.revoked)
            {
                require_plugin_protocol(entry.protocol_version).map_err(crate::admin::plugin_error)?;
            }
            return Err(RpcError::new(
                ErrorKind::PluginUnavailable,
                format!("plugin {plugin_name:?} is not loaded"),
                None,
            ));
        };
        if !inst.alive.load(Ordering::Acquire) {
            return Err(RpcError::new(
                ErrorKind::PluginUnavailable,
                "plugin exited",
                None,
            ));
        }
        let _gate = inst
            .generation
            .gate
            .try_read()
            .map_err(|_| crate::admin::draining())?;
        if !inst.generation.accepting() {
            return Err(crate::admin::draining());
        }
        if !inst.methods.iter().any(|m| m.name == method) {
            return Err(RpcError::not_found("extension method was not declared"));
        }
        inst.call(method, params).await
    }
}

fn approved_info(entry: Entry, instance: Option<&PluginInstance>) -> PluginInfo {
    let error = require_plugin_protocol(entry.protocol_version).err();
    let instance = instance.filter(|_| error.is_none());
    let alive = instance.is_some_and(|i| i.alive.load(Ordering::Acquire));
    PluginInfo {
        name: entry.name,
        version: entry.version,
        source: entry.source,
        status: if entry.revoked { PluginStatus::Revoked }
            else if alive { PluginStatus::Running }
            else if instance.is_some() { PluginStatus::Failed }
            else { PluginStatus::Stopped },
        capabilities: entry.approved_capabilities,
        methods: instance.filter(|_| alive)
            .map(|i| i.methods.iter().map(|m| m.name.clone()).collect()).unwrap_or_default(),
        actions: entry.approved_actions,
        action_rev: Some(entry.entry_revision),
        error: if entry.revoked { None } else { error },
    }
}

pub(crate) fn origin_parts(origin: &PluginTabOrigin) -> (&str, &str) {
    match origin {
        PluginTabOrigin::ReverseRpc { plugin_name, source_digest }
        | PluginTabOrigin::ActionTui { plugin_name, source_digest, .. } => (plugin_name, source_digest),
    }
}

fn source_digest(entry: &Entry) -> String {
    match &entry.source {
        PluginSource::ManualSnapshot { package_tree_sha256 }
        | PluginSource::Release { package_tree_sha256, .. } => package_tree_sha256.clone(),
        // A link permits source edits but binds the canonical directory and approved manifest.
        source => sha256(&serde_json::to_vec(&(source, entry.manifest())).expect("serializable")),
    }
}

async fn spawn_plugin(
    manifest: PluginManifest,
    plugin_dir: &Path,
    host: Weak<HostService>,
    owner: Weak<PluginHost>,
    instance_gen: u64,
    source_digest: String,
) -> Result<Arc<PluginInstance>, String> {
    let mut program = PathBuf::from(&manifest.command[0]);
    if program.is_relative() && manifest.command[0].contains(['/', '\\']) {
        program = plugin_dir.join(&program);
    }
    let mut cmd = Command::new(&program);
    cmd.args(&manifest.command[1..])
        .current_dir(plugin_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("DDG_")
        {
            cmd.env_remove(key);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {} failed: {e}", program.display()))?;
    let pid = child.id().expect("new child has a PID");
    let mut stdin = child.stdin.take().expect("piped plugin stdin");
    let stdout = child.stdout.take().expect("piped plugin stdout");
    if let Some(owner) = owner.upgrade() {
        owner
            .children
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(pid, instance_gen);
    }

    let outbox = Arc::new(PluginOutbox::default());
    let (hello_tx, hello_rx) = oneshot::channel();
    let pending = Arc::new(Mutex::new(HashMap::<u64, oneshot::Sender<Response>>::from(
        [(1, hello_tx)],
    )));
    let alive = Arc::new(AtomicBool::new(true));
    let generation = Arc::new(Generation::default());
    let (stop, mut stopping) = oneshot::channel::<()>();
    let reverse = ReversePeer {
        host: host.clone(),
        origin: PluginTabOrigin::ReverseRpc {
            plugin_name: manifest.name.clone(),
            source_digest,
        },
        generation: generation.clone(),
        outbox: outbox.clone(),
        caps: Arc::new(manifest.capabilities.iter().copied().collect()),
        instance_gen,
    };
    let pending_r = pending.clone();
    let alive_r = alive.clone();
    let task = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        {
            let reading = read_plugin(stdout, &reverse, &pending_r, &mut tasks);
            tokio::pin!(reading);
            tokio::select! {
                biased;
                _ = &mut stopping => {},
                _ = reverse.outbox.failed.notified() => {},
                _ = &mut reading => {},
                exited = child.wait() => {
                    if exited.is_ok() {
                        // A well-behaved backend may exit immediately after its last reply.
                        // Drain stdout, but bound EOF if a descendant inherited the pipe.
                        reverse.generation.active.store(false, Ordering::Release);
                        tokio::select! {
                            biased;
                            _ = &mut stopping => {},
                            _ = reverse.outbox.failed.notified() => {},
                            _ = tokio::time::timeout(STDIO_DEADLINE, &mut reading) => {},
                        }
                    }
                },
                _ = write_plugin(&reverse.outbox, &mut stdin) => {},
            }
        }

        alive_r.store(false, Ordering::Release);
        if let Some(host) = reverse.host.upgrade() {
            host.plugin_transition(Some(instance_gen), None, || {
                reverse.generation.active.store(false, Ordering::Release);
            });
        }
        reverse.outbox.close();
        pending_r.lock().unwrap_or_else(|p| p.into_inner()).clear();
        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;
        if let Some(owner) = owner.upgrade() {
            let mut children = owner.children.lock().unwrap_or_else(|p| p.into_inner());
            if children.get(&pid) == Some(&instance_gen) {
                children.remove(&pid);
            }
        }
        // In-progress host lifecycle mutations still own their generation gates.
        // Let them finish compensation rather than canceling mid-spawn.
        while tasks.join_next().await.is_some() {}
    });

    // Construct the owner before awaiting hello so errors and cancellation stop the child.
    let mut inst = PluginInstance {
        manifest,
        methods: Vec::new(),
        outbox,
        host,
        pending,
        alive,
        next_id: AtomicU64::new(2),
        instance_gen,
        generation,
        stop: Mutex::new(Some(stop)),
        task: AsyncMutex::new(Some(task)),
    };
    match hello(&inst, hello_rx).await {
        Ok(methods) => {
            inst.methods = methods;
            Ok(Arc::new(inst))
        }
        Err(e) => {
            inst.stop().await;
            Err(e)
        }
    }
}

async fn write_plugin(outbox: &PluginOutbox, stdin: &mut (impl AsyncWriteExt + Unpin)) {
    let mut burst = 0;
    loop {
        let Some(line) = outbox.next(&mut burst) else {
            outbox.ready.notified().await;
            continue;
        };
        if !matches!(
            tokio::time::timeout(STDIO_DEADLINE, async {
                stdin.write_all(&line).await?;
                stdin.flush().await
            })
            .await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
}

#[derive(Clone)]
struct ReversePeer {
    host: Weak<HostService>,
    origin: PluginTabOrigin,
    caps: Arc<HashSet<PluginCapability>>,
    generation: Arc<Generation>,
    outbox: Arc<PluginOutbox>,
    instance_gen: u64,
}

async fn read_plugin(
    stdout: impl tokio::io::AsyncRead + Unpin,
    peer: &ReversePeer,
    pending: &Mutex<HashMap<u64, oneshot::Sender<Response>>>,
    tasks: &mut tokio::task::JoinSet<()>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line)
            .await;
        if !matches!(n, Ok(n) if n > 0) || line.last() != Some(&b'\n') {
            return;
        }
        let Ok(val) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if val.get("method").is_some() {
            let Ok(req) = serde_json::from_value::<Request>(val) else {
                continue;
            };
            // Drop completed task slots before checking admission.
            while tasks.try_join_next().is_some() {}
            if !peer.generation.accepting() {
                if !peer
                    .outbox
                    .priority(&Response::err(req.id, crate::admin::draining()), false)
                {
                    return;
                }
                continue;
            }
            if tasks.len() == 16 {
                return;
            }
            let peer = peer.clone();
            tasks.spawn(async move {
                let reply = match peer.generation.gate.try_read() {
                    Ok(_gate) if peer.generation.accepting() => {
                        let reply = reverse_call(
                            &peer.origin,
                            &peer.caps,
                            peer.host.upgrade(),
                            peer.instance_gen,
                            Some(&peer.outbox),
                            req,
                        )
                        .await;
                        if let Some(reply) = reply {
                            peer.outbox.priority(&reply, false);
                        }
                        return;
                    }
                    _ => Response::err(req.id, crate::admin::draining()),
                };
                peer.outbox.priority(&reply, false);
            });
        } else if let Some(id) = val.get("id").and_then(Value::as_u64)
            && let Ok(resp) = serde_json::from_value::<Response>(val)
            && let Some(waiter) = pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id)
        {
            let _ = waiter.send(resp);
        }
    }
}

async fn hello(
    inst: &PluginInstance,
    reply: oneshot::Receiver<Response>,
) -> Result<Vec<PluginMethodSpec>, String> {
    let manifest = &inst.manifest;
    let mut params = json!(PluginHelloParams {
        protocol_version: manifest.protocol_version,
        plugin: manifest.name.clone(),
        capabilities: manifest.capabilities.clone(),
        instance_gen: Some(inst.instance_gen),
        subscribed_topics: manifest.subscriptions.clone(),
    });
    params["subscribed_topics"] = json!(manifest.subscriptions);
    let req = Request::new(1, "plugin.hello", params);
    if !inst.outbox.priority(&req, false) {
        return Err("plugin closed before handshake".into());
    }
    let resp = tokio::time::timeout(STDIO_DEADLINE, reply)
        .await
        .map_err(|_| format!("plugin {:?} timed out on plugin.hello", manifest.name))?
        .map_err(|_| format!("plugin {:?} exited during plugin.hello", manifest.name))?;
    if let Some(err) = resp.error {
        return Err(format!("plugin.hello rejected: {}", err.message));
    }
    let hello: PluginHelloResult = serde_json::from_value(resp.result.unwrap_or(Value::Null))
        .map_err(|e| format!("invalid plugin.hello result: {e}"))?;
    if hello
        .methods
        .iter()
        .any(|m| !is_valid_ext_method(&manifest.name, &m.name))
    {
        return Err("plugin tried to register a forbidden method".into());
    }
    let mut expected_methods = manifest
        .methods
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut methods = hello
        .methods
        .iter()
        .map(|m| m.name.as_str())
        .collect::<Vec<_>>();
    expected_methods.sort_unstable();
    methods.sort_unstable();
    let mut events = hello.events;
    events.sort_unstable();
    let mut expected_events: Vec<String> =
        serde_json::from_value(json!(manifest.subscriptions))
            .expect("plugin topics serialize as strings");
    expected_events.sort_unstable();
    if hello.name != manifest.name
        || hello.version != manifest.version
        || methods != expected_methods
        || events != expected_events
    {
        return Err("plugin.hello differs from approved manifest".into());
    }
    Ok(hello.methods)
}

#[cfg(all(test, unix))]
async fn handle_plugin_reverse_call(
    plugin_name: &str,
    caps: &HashSet<PluginCapability>,
    host: Option<Arc<HostService>>,
    req: Request,
) -> Response {
    reverse_call(&PluginTabOrigin::ReverseRpc {
        plugin_name: plugin_name.into(), source_digest: String::new(),
    }, caps, host, 0, None, req).await.expect("test reply")
}

fn reverse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))
}

async fn reverse_call(
    origin: &PluginTabOrigin,
    caps: &HashSet<PluginCapability>,
    host: Option<Arc<HostService>>,
    instance_gen: u64,
    outbox: Option<&PluginOutbox>,
    req: Request,
) -> Option<Response> {
    let (plugin_name, _) = origin_parts(origin);
    let id = req.id;
    let Some(host) = host else {
        return Some(Response::err(
            id,
            RpcError::new(ErrorKind::Unavailable, "host shutting down", None),
        ));
    };
    let Ok(_op) = host.reload_gate.try_read() else {
        return Some(Response::err(id, crate::admin::draining()));
    };
    let require = |cap: PluginCapability| -> Result<(), RpcError> {
        if caps.contains(&cap) {
            Ok(())
        } else {
            Err(RpcError::new(
                ErrorKind::PermissionDenied,
                format!(
                    "plugin {plugin_name:?} lacks capability {cap:?} for {}",
                    req.method
                ),
                None,
            ))
        }
    };

    let mut params = req.params;
    if let Some(target) = params.as_object_mut().and_then(|p| p.remove("host_id"))
        && target.as_str() != Some(&host.host_id)
    {
        return Some(Response::err(
            id,
            RpcError::permission_denied("plugin reverse calls are local only"),
        ));
    }
    if req.method == "host.visible_state_get" {
        if let Err(e) = require(PluginCapability::HostRead)
            .and_then(|()| reverse_params::<PluginVisibleStateGetParams>(params))
        {
            return Some(Response::err(id, e));
        }
        return host.plugin_snapshot(instance_gen, |snapshot| {
            let reply = Response::ok(id, json!(snapshot));
            if let Some(outbox) = outbox {
                outbox.priority(&reply, true);
                None
            } else {
                Some(reply)
            }
        });
    }
    let result: Result<Value, RpcError> = async {
        match req.method.as_str() {
            "host.catalog_get" => {
                require(PluginCapability::HostRead)?;
                Ok(json!(host.plugin_catalog()))
            }
            "host.room_create" => {
                require(PluginCapability::HostWrite)?;
                let p: RoomCreateParams = reverse_params(params)?;
                let mut result = host
                    .room_create_from_plugin(p, Some(origin.clone()))
                    .await?;
                host.project_plugin_room(&mut result.room)?;
                Ok(json!(result))
            }
            "host.room_rename" => {
                require(PluginCapability::HostWrite)?;
                let p: RoomRenameParams = reverse_params(params)?;
                let mut result = host.room_rename_with_visibility(p, true)?;
                host.project_plugin_room(&mut result.room)?;
                Ok(json!(result))
            }
            "host.tab_create" => {
                require(PluginCapability::HostWrite)?;
                let p: TabCreateParams = reverse_params(params)?;
                let mut result = host.tab_create_from_plugin(p, Some(origin.clone())).await?;
                host.project_plugin_tab(&mut result.tab)?;
                Ok(json!(result))
            }
            "host.tab_close" => {
                require(PluginCapability::HostWrite)?;
                let p: TabCloseParams = reverse_params(params)?;
                Ok(json!(host.tab_close_from_plugin(p, instance_gen).await?))
            }
            "host.tab_restart" => {
                require(PluginCapability::HostWrite)?;
                let p: TabRestartParams = reverse_params(params)?;
                let mut result = host.tab_restart_with_visibility(p, true).await?;
                host.project_plugin_tab(&mut result.tab)?;
                Ok(json!(result))
            }
            "pty.list" => {
                require(PluginCapability::PtyObserve)?;
                let term = host.term()?;
                let mut list: PtyListResult = term.call("pty.list", json!({})).await?;
                host.project_plugin_ptys(&term, &mut list)?;
                Ok(json!(list))
            }
            "pty.kill" => {
                require(PluginCapability::PtyControl)?;
                let params: PtyKillParams = reverse_params(params)?;
                let term = host.term()?;
                let list: PtyListResult = term.call("pty.list", json!({})).await?;
                let pty = list
                    .ptys
                    .iter()
                    .find(|p| p.pty_id == params.pty_id)
                    .ok_or_else(|| RpcError::not_found("PTY not found"))?;
                host.check_plugin_pty(&term, pty)?;
                term.call_value("pty.kill", json!(params)).await
            }
            "host.plugin_badge_set" => {
                require(PluginCapability::UiBadge)?;
                let p: PluginBadgeSetParams = reverse_params(params)?;
                host.plugin_badge_set(instance_gen, plugin_name, p)?;
                Ok(json!(admin::AckResult { ok: true }))
            }
            "host.plugin_badge_clear" => {
                require(PluginCapability::UiBadge)?;
                let p: PluginBadgeClearParams = reverse_params(params)?;
                host.plugin_badge_clear(instance_gen, p)?;
                Ok(json!(admin::AckResult { ok: true }))
            }
            _ => Err(RpcError::permission_denied(
                "plugin reverse-call is not permitted",
            )),
        }
    }
    .await;

    Some(match result {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::err(id, e),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::host_service::tests::{Fixture, fixture_catalog};
    use ddg_agents_proto::host::ExecutorSpec;
    use ddg_agents_proto::terminal::PtyInfo;

    fn tab_event(seq: u64) -> PluginEvent {
        PluginEvent::TabChanged {
            instance_gen: 9,
            event_seq: seq,
            host_id: "test".into(),
            room_id: "room".into(),
            tab_id: "tab".into(),
            run_generation: 1,
            kind: ddg_agents_proto::plugin::PluginTabChange::Renamed,
        }
    }

    #[test]
    fn ut05_non_saturated_event_and_resync_get_a_turn_after_eight_priority_lines() {
        let outbox = PluginOutbox::default();
        let mut burst = 0;
        for i in 0..32 {
            assert!(outbox.priority(&json!({"priority": i}), false));
        }
        outbox.event(9, 1, tab_event(1));
        for i in 0..8 {
            let line = outbox.next(&mut burst).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&line).unwrap()["priority"],
                i
            );
            assert!(outbox.priority(&json!({"priority": 32 + i}), false));
        }
        let line = outbox.next(&mut burst).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&line).unwrap()["params"],
            json!(tab_event(1))
        );

        for seq in 2..=66 {
            outbox.event(9, seq, tab_event(seq));
        }
        for _ in 0..8 {
            let line = outbox.next(&mut burst).unwrap();
            assert!(
                serde_json::from_slice::<Value>(&line)
                    .unwrap()
                    .get("priority")
                    .is_some()
            );
        }
        let line = outbox.next(&mut burst).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&line).unwrap()["params"],
            json!({"type":"state_resync_required","instance_gen":9,"event_seq":66,"reason":"overflow"})
        );
    }

    #[tokio::test]
    async fn ut05_last_overflow_wakes_idle_writer_and_holds_deltas_until_snapshot_reply() {
        let outbox = Arc::new(PluginOutbox::default());
        let (mut tx, rx) = tokio::io::duplex(1024);
        let mut rx = BufReader::new(rx).lines();
        let writer = tokio::spawn({
            let outbox = outbox.clone();
            async move { write_plugin(&outbox, &mut tx).await }
        });
        let read = |line: String| serde_json::from_str::<Value>(&line).unwrap();
        outbox.initial(9, 0);
        let initial = read(rx.next_line().await.unwrap().unwrap());
        assert_eq!(initial["params"]["reason"], "initial");
        for seq in 1..=64 {
            outbox.event(9, seq, tab_event(seq));
        }
        tokio::task::yield_now().await;
        outbox.event(9, 65, tab_event(65));
        let overflow = tokio::time::timeout(Duration::from_secs(1), rx.next_line())
            .await
            .unwrap()
            .unwrap()
            .map(read)
            .unwrap();
        assert_eq!(overflow["params"]["reason"], "overflow");
        assert_eq!(overflow["params"]["event_seq"], 65);

        outbox.event(9, 66, tab_event(66));
        assert!(outbox.priority(&json!({"snapshot": 66}), true));
        outbox.event(9, 67, tab_event(67));
        let snapshot = read(rx.next_line().await.unwrap().unwrap());
        assert_eq!(snapshot["snapshot"], 66);
        let after = read(rx.next_line().await.unwrap().unwrap());
        assert_eq!(after["params"], json!(tab_event(67)));
        writer.abort();
    }

    #[test]
    fn ut05_priority_rejects_both_count_and_serialized_byte_overflow() {
        let count = PluginOutbox::default();
        for _ in 0..32 {
            assert!(count.priority(&Value::Null, false));
        }
        assert!(!count.priority(&Value::Null, false));
        assert!(count.next(&mut 0).is_none());
        let bytes = PluginOutbox::default();
        assert!(bytes.priority(&"x".repeat(MAX_LINE - 3), false));
        assert!(!bytes.priority(&Value::Null, false));
    }

    const STDIO_PROBE: &str = r#"
import json, os, pathlib, sys, time
mode, path = sys.argv[1:]
hello = json.loads(sys.stdin.readline())
assert hello['method'] == 'plugin.hello'
pathlib.Path(path + '.pid').write_text(str(os.getpid()))
def send(message):
    print(json.dumps(dict(jsonrpc='2.0', **message)), flush=True)
if mode == 'hello':
    time.sleep(60)
send(dict(id=hello['id'], result=dict(name='limit', version='1',
    methods=[dict(name='ext.limit.probe')], events=[])))
if mode == 'flush':
    time.sleep(60)
if mode == 'line':
    sys.stdout.buffer.write(b'x' * (4 * 1024 * 1024 + 1) + b'\n')
    sys.stdout.buffer.flush()
if mode == 'reverse':
    sys.stdin.readline()
    for i in range(16):
        send(dict(id=100 + i, method='pty.list', params={}))
    while not pathlib.Path(path).exists():
        time.sleep(0.005)
    send(dict(id=116, method='pty.list', params={}))
for i, raw in enumerate(sys.stdin, 1):
    assert json.loads(raw)['method'] == 'ext.limit.probe'
    pathlib.Path(path).write_text(str(i))
"#;

    fn stdio_fixture(f: &Fixture, mode: &str) -> (PluginManifest, PathBuf) {
        let marker = f.host.paths.state_dir.join(mode);
        let manifest = serde_json::from_value(json!({
            "name": "limit", "version": "1", "protocol_version": 2,
            "command": ["python3", "-c", STDIO_PROBE, mode, marker],
            "methods": ["ext.limit.probe"],
            "capabilities": ["pty_observe"],
            "timeout_ms": 15000
        }))
        .unwrap();
        (manifest, marker)
    }

    async fn wait_for(mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn ut05_admission_bounds_a_reader_that_never_replies() {
        let limit = 32;
        let f = Fixture::new(fixture_catalog()).await;
        let (manifest, marker) = stdio_fixture(&f, "count");
        let owner = &f.host.plugins;
        let inst = spawn_plugin(
            manifest,
            &f.host.paths.state_dir,
            Arc::downgrade(&f.host),
            Arc::downgrade(owner),
            1,
            String::new(),
        )
        .await
        .unwrap();
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..limit {
            let inst = inst.clone();
            calls.spawn(async move { inst.call("ext.limit.probe", json!({})).await });
        }
        wait_for(|| {
            fs::read_to_string(&marker)
                .ok()
                .and_then(|s| s.parse().ok())
                == Some(limit)
        })
        .await;
        for _ in 0..100 {
            let error = inst.call("ext.limit.probe", json!({})).await.unwrap_err();
            assert_eq!(error.data.code.as_deref(), Some("plugin_overloaded"));
        }
        let pid = fs::read_to_string(marker.with_extension("pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(owner.owns_pid(pid));
        assert_eq!(inst.pending.lock().unwrap().len(), limit);
        inst.stop().await;
        assert!(!owner.owns_pid(pid));
        assert!(inst.pending.lock().unwrap().is_empty());
        while let Some(result) = calls.join_next().await {
            assert_eq!(
                result.unwrap().unwrap_err().data.kind,
                ErrorKind::PluginUnavailable
            );
        }
    }

    async fn assert_stdio_failure(f: &Fixture, mode: &str, generation: u64) {
        let (manifest, marker) = stdio_fixture(f, mode);
        let owner = &f.host.plugins;
        let instance = spawn_plugin(
            manifest,
            &f.host.paths.state_dir,
            Arc::downgrade(&f.host),
            Arc::downgrade(owner),
            generation,
            String::new(),
        )
        .await;
        if mode == "hello" {
            assert!(instance.err().unwrap().contains("timed out"));
        } else if let Ok(inst) = instance {
            if mode == "flush" {
                let start = tokio::time::Instant::now();
                let error = inst
                    .call("ext.limit.probe", json!("x".repeat(512 * 1024)))
                    .await
                    .unwrap_err();
                assert_eq!(error.data.kind, ErrorKind::PluginUnavailable);
                assert!(start.elapsed() >= Duration::from_secs(5));
                assert!(start.elapsed() < Duration::from_secs(12));
            }
            wait_for(|| !inst.alive.load(Ordering::Acquire)).await;
            inst.stop().await;
            assert!(inst.pending.lock().unwrap().is_empty());
        } else {
            assert_eq!(mode, "line");
        }
        let pid = fs::read_to_string(marker.with_extension("pid")).unwrap().parse().unwrap();
        assert!(!owner.owns_pid(pid));
    }

    #[tokio::test]
    async fn ut05_oversized_stdout_stuck_stdin_and_silent_hello_reap_the_child() {
        let f = Fixture::new(fixture_catalog()).await;
        tokio::join!(
            assert_stdio_failure(&f, "line", 1),
            assert_stdio_failure(&f, "flush", 2),
            assert_stdio_failure(&f, "hello", 3)
        );
    }

    #[tokio::test]
    async fn ut05_reverse_requests_above_sixteen_stop_only_the_offending_generation() {
        let mut f = Fixture::new(fixture_catalog()).await;
        let (manifest, marker) = stdio_fixture(&f, "reverse");
        let owner = f.host.plugins.clone();
        let inst = spawn_plugin(
            manifest,
            &f.host.paths.state_dir,
            Arc::downgrade(&f.host),
            Arc::downgrade(&owner),
            1,
            String::new(),
        )
        .await
        .unwrap();
        let (safe_manifest, _) = stdio_fixture(&f, "count");
        let safe = spawn_plugin(
            safe_manifest,
            &f.host.paths.state_dir,
            Arc::downgrade(&f.host),
            Arc::downgrade(&owner),
            2,
            String::new(),
        )
        .await
        .unwrap();
        inst.generation.active.store(true, Ordering::Release);
        let call = tokio::spawn({
            let inst = inst.clone();
            async move { inst.call("ext.limit.probe", json!({})).await }
        });
        let mut requests = Vec::new();
        for _ in 0..16 {
            requests.push(f.expect("pty.list").await);
        }
        fs::write(&marker, "").unwrap();
        wait_for(|| !inst.alive.load(Ordering::Acquire)).await;
        assert_eq!(
            call.await.unwrap().unwrap_err().data.kind,
            ErrorKind::PluginUnavailable
        );
        let pid = fs::read_to_string(marker.with_extension("pid"))
            .unwrap()
            .parse()
            .unwrap();
        wait_for(|| !owner.owns_pid(pid)).await;
        assert!(safe.alive.load(Ordering::Acquire));
        assert!(inst.pending.lock().unwrap().is_empty());
        for req in requests {
            f.reply(req, json!({"ptys":[]})).await;
        }
        inst.stop().await;
        safe.stop().await;
    }

    #[tokio::test]
    async fn reverse_rpc_never_exposes_or_mutates_hidden_sessions() {
        let catalog = fixture_catalog();
        let room_id = catalog.rooms[1].id.clone();
        let child = catalog.rooms[1].tabs[0].id.clone();
        let mut ptys: Vec<_> = catalog
            .rooms
            .iter()
            .flat_map(|room| &room.tabs)
            .map(|tab| PtyInfo {
                awaiting_initial_fit: false,
                pty_id: tab.pty_id.unwrap(),
                session_id: tab.id.clone(),
                run_generation: 1,
                pid: 100,
                cols: 80,
                rows: 24,
                cwd: None,
                title: String::new(),
                controller: None,
                agent_status: Some(serde_json::from_value(json!({
                    "state":"working","title":"private-title","msg":"private-msg","app":"private-app",
                    "status_ms":0,"records":[{"state":"working","updated_ms":0,"msg":"private-record"}]
                })).unwrap()),
                foreground: Some(ddg_agents_proto::terminal::ForegroundHint {
                    pid: tab.pty_id.unwrap(),
                    comm: if tab.pty_id == Some(11) {
                        "hidden-agent"
                    } else {
                        "visible-agent"
                    }
                    .into(),
                    script_hint: Some("private-script".into()),
                }),
            })
            .collect();
        let mut unmanaged = ptys[0].clone();
        unmanaged.pty_id = 25;
        unmanaged.session_id.clear();
        ptys.push(unmanaged);
        let mut f = Fixture::new(catalog).await;
        let caps = HashSet::from([
            PluginCapability::HostRead,
            PluginCapability::HostWrite,
            PluginCapability::PtyControl,
            PluginCapability::PtyObserve,
        ]);
        let call = |method: &str, params| {
            let host = f.host.clone();
            let caps = caps.clone();
            let req = Request::new(1, method, params);
            tokio::spawn(
                async move { handle_plugin_reverse_call("test", &caps, Some(host), req).await },
            )
        };
        let result = call("host.catalog_get", json!({}))
            .await
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result["rooms"].as_array().unwrap().len(), 1);
        assert_eq!(result["rooms"][0]["visibility"], "visible");
        for (method, params) in [
            (
                "host.room_rename",
                json!({"room_id": room_id, "name": "mutated"}),
            ),
            (
                "host.tab_create",
                json!({"room_id": room_id, "cols": 80, "rows": 24}),
            ),
            ("host.tab_create", json!({"cols": 80, "rows": 24})),
            (
                "host.tab_create",
                json!({"background": true, "cols": 80, "rows": 24}),
            ),
            ("host.tab_screen", json!({"tab_id": child})),
            (
                "host.tab_write",
                json!({"tab_id": child, "data_b64": "eA=="}),
            ),
            (
                "host.tab_move",
                json!({"tab_id": child, "target": {"kind": "new_room"}}),
            ),
            ("host.tab_close", json!({"tab_id": child})),
            (
                "host.tab_restart",
                json!({"tab_id": child, "cols": 80, "rows": 24}),
            ),
            (
                "host.tab_attach",
                json!({"tab_id": child, "cols": 80, "rows": 24}),
            ),
            ("host.catalog_get", json!({"host_id": "remote"})),
            ("host.session_list", json!({})),
            ("host.session_write", json!({})),
            ("host.relay_attach", json!({})),
            ("host.list_hosts", json!({})),
        ] {
            let params_for_hidden_room = params.get("room_id").is_some();
            let denied = call(method, params).await.unwrap().error.unwrap();
            let kind = match method {
                "host.room_rename" | "host.tab_close" | "host.tab_restart" => ErrorKind::NotFound,
                "host.tab_create" if params_for_hidden_room => ErrorKind::NotFound,
                _ => ErrorKind::PermissionDenied,
            };
            assert_eq!(denied.data.kind, kind, "{method}");
        }
        let list = call("pty.list", json!({}));
        let kills = [11, 25, u32::MAX].map(|pty_id| call("pty.kill", json!({"pty_id": pty_id})));
        // Hidden, unmanaged and missing PTYs emit no kill upstream.
        for _ in 0..4 {
            let req = f.expect("pty.list").await;
            f.reply(req, json!({ "ptys": ptys })).await;
        }
        let listed: PtyListResult =
            serde_json::from_value(list.await.unwrap().result.unwrap()).unwrap();
        assert_eq!(listed.ptys.len(), 1);
        assert_eq!(listed.ptys[0].pty_id, ptys[0].pty_id);
        assert_eq!(
            listed.ptys[0].agent_status.as_ref().unwrap().state,
            ddg_agents_proto::terminal::AgentState::Working
        );
        assert!(!json!(listed).to_string().contains("private-"));
        for kill in kills {
            let denied = kill.await.unwrap().error.unwrap();
            assert_eq!(json!(denied), json!(RpcError::not_found("PTY not found")));
        }
    }

    #[tokio::test]
    async fn reverse_rpc_cannot_write_raw_input_or_replay_an_operator_close() {
        let mut catalog = fixture_catalog();
        let tab = &mut catalog.rooms[1].tabs[0];
        tab.pty_id = None;
        tab.parent_session_id = None;
        tab.runtime = ddg_agents_proto::host::TabRuntimeState::StoppedAfterReboot;
        let tab_id = tab.id.clone();
        let f = Fixture::new(catalog).await;
        let caps = HashSet::from([PluginCapability::HostWrite]);
        let message = handle_plugin_reverse_call(
            "test",
            &caps,
            Some(f.host.clone()),
            Request::new(
                1,
                "host.tab_write",
                json!({"tab_id": tab_id, "data_b64": "eA=="}),
            ),
        )
        .await;
        assert_eq!(
            message.error.unwrap().data.kind,
            ErrorKind::PermissionDenied
        );

        let close = TabCloseParams {
            tab_id,
            request_id: Some("close-hidden".into()),
        };
        f.host
            .tab_close_with_visibility(close.clone(), false)
            .await
            .unwrap();
        let replay = handle_plugin_reverse_call(
            "test",
            &caps,
            Some(f.host.clone()),
            Request::new(2, "host.tab_close", json!(close)),
        )
        .await;
        assert_eq!(replay.error.unwrap().data.kind, ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn plugin_redaction_and_hub_boundary() {
        let mut catalog = fixture_catalog();
        let visible = catalog.rooms[0].id.clone();
        let hidden = catalog.rooms[1].tabs[0].id.clone();
        let icon = json!({"sha256":"a".repeat(64),"mime":"image/png","width":1,"height":1,"bytes":70});
        catalog.rooms[0].icon = Some(serde_json::from_value(icon.clone()).unwrap());
        let command = json!({"kind":"command","argv":["cat"],"env":{"PRIVATE":"secret"}});
        catalog.rooms[0].tabs[0].executor = serde_json::from_value(command.clone()).unwrap();
        catalog.rooms[1].tabs[0].executor = serde_json::from_value(command.clone()).unwrap();
        let mut f = Fixture::new(catalog).await;
        let probe = Probe::new(&f, "test", false, false);
        crate::plugin_store::approve_test_snapshot(&f.host.paths.state_dir, &f.host.host_id, &probe.dir);
        let (plugins, _) = fixture_plugins(&f).await;
        let approved = plugins.store().unwrap().read().unwrap().entries.remove("test").unwrap();
        let origin = PluginTabOrigin::ReverseRpc { plugin_name: "test".into(), source_digest: source_digest(&approved) };
        let caps = HashSet::from([
            PluginCapability::HostRead,
            PluginCapability::HostWrite,
            PluginCapability::PtyObserve,
        ]);
        let host = f.host.clone();
        let call = |method: &str, params| {
            let req = Request::new(1, method, params);
            let host = host.clone();
            let caps = caps.clone();
            let origin = origin.clone();
            tokio::spawn(async move {
                reverse_call(&origin, &caps, Some(host), 0, None, req)
                    .await
                    .unwrap()
            })
        };
        let assert_redacted = |result: &Value| {
            let data = result.to_string();
            for forbidden in [
                "secret",
                "PRIVATE",
                "OPERATOR_ONLY",
                "rm_bg_",
                "activities",
                hidden.as_str(),
            ] {
                assert!(!data.contains(forbidden), "{forbidden}: {result}");
            }
            let assert_tab = |tab: &Value| {
                let executor: ExecutorSpec =
                    serde_json::from_value(tab["executor"].clone()).unwrap();
                assert!(matches!(executor, ExecutorSpec::Command { env, .. } if env.is_empty()));
            };
            let assert_room = |room: &Value| {
                assert_eq!(room["visibility"], "visible");
                for tab in room["tabs"].as_array().unwrap() {
                    assert_tab(tab);
                }
            };
            if let Some(rooms) = result["rooms"].as_array() {
                rooms.iter().for_each(assert_room);
            } else if let Some(room) = result.get("room") {
                assert_room(room);
            } else {
                assert_tab(&result["tab"]);
            }
        };
        let get = call("host.catalog_get", json!({}))
            .await
            .unwrap()
            .result
            .unwrap();
        assert_eq!(get["rooms"].as_array().unwrap().len(), 1);
        assert_redacted(&get);
        let rename = call(
            "host.room_rename",
            json!({"room_id":visible,"name":"renamed"}),
        )
        .await
        .unwrap()
        .result
        .unwrap();
        assert_redacted(&rename);
        assert_eq!(rename["room"]["icon"], icon);
        for method in ["host.room_update", "host.room_icon_get"] {
            assert!(!crate::hub::allowed(method));
            let error = call(method, json!({"room_id": visible}))
                .await
                .unwrap()
                .error
                .unwrap();
            assert_eq!(error.data.kind, ErrorKind::PermissionDenied);
        }

        let room_params = json!({"cols":80,"rows":24,"executor":command,"request_id":"room"});
        let legacy = call("host.room_create", room_params.clone()).await.unwrap().error.unwrap();
        assert_eq!(legacy.data.code.as_deref(), Some("terminal_server_upgrade_required"));
        f.host.fixture_set_plugin_spawn_feature(true);
        let create_room = call("host.room_create", room_params.clone());
        let spawn = f.expect("pty.spawn").await;
        assert_eq!(spawn.params["env"], json!({"PRIVATE":"secret"}));
        assert_eq!(spawn.params["auth_policy"], "no_session_bridge");
        f.reply(spawn, json!({"pty_id":20,"pid":120})).await;
        let room = create_room.await.unwrap().result.unwrap();
        assert_redacted(&room);
        assert_eq!(
            call("host.room_create", room_params)
                .await
                .unwrap()
                .result
                .unwrap(),
            room
        );

        let operator_host = host.clone();
        let operator = tokio::spawn(async move {
            let params = serde_json::from_value(json!({"cols":80,"rows":24,"executor":{"kind":"command","argv":["cat"],"env":{"OPERATOR_ONLY":"hidden"}},"request_id":"req-1"})).unwrap();
            operator_host.tab_create(params).await.unwrap()
        });
        let spawn = f.expect("pty.spawn").await;
        f.reply(spawn, json!({"pty_id":21,"pid":121})).await;
        let operator_id = operator.await.unwrap().tab.id;
        let params =
            json!({"room_id":visible,"cols":80,"rows":24,"executor":command,"request_id":"req-1"});
        let create_tab = call("host.tab_create", params.clone());
        let spawn = f.expect("pty.spawn").await;
        assert_eq!(spawn.params["env"]["PRIVATE"], "secret");
        f.reply(spawn, json!({"pty_id":22,"pid":122})).await;
        let tab = create_tab.await.unwrap().result.unwrap();
        assert_ne!(tab["tab"]["id"], operator_id);
        assert_redacted(&tab);
        assert_eq!(
            call("host.tab_create", params.clone())
                .await
                .unwrap()
                .result
                .unwrap(),
            tab
        );

        let restart_params = json!({"tab_id":tab["tab"]["id"],"cols":80,"rows":24});
        let held = f.host.plugins.name_lock("test").lock_owned().await;
        let denied = tokio::time::timeout(Duration::from_secs(1), call("host.tab_restart", restart_params.clone()))
            .await.unwrap().unwrap().error.unwrap();
        assert_eq!(denied.data.kind, ErrorKind::Unavailable);
        drop(held);
        let restart = call("host.tab_restart", restart_params);
        let kill = f.expect("pty.kill").await;
        f.reply(kill, json!({"exit_code":0})).await;
        let spawn = f.expect("pty.spawn").await;
        f.reply(spawn, json!({"pty_id":23,"pid":123})).await;
        assert_redacted(&restart.await.unwrap().result.unwrap());
        f.host.fixture_set_plugin_spawn_feature(false);
        let id = tab["tab"]["id"].as_str().unwrap();
        let restart_params = json!({"tab_id":id,"cols":80,"rows":24});
        let legacy = call("host.tab_restart", restart_params).await.unwrap().error.unwrap();
        assert_eq!(legacy.data.code.as_deref(), Some("terminal_server_upgrade_required"));
        let legacy = f.host.session_local("host.session_restart", json!({"session_id": id, "session_token":"unused"}),
            &crate::hub::Caller { session_id: "fixture".into(), sender_name: None, host_id: f.host.host_id.clone(), is_remote: false },
        ).await.unwrap_err();
        assert_eq!(legacy.data.code.as_deref(), Some("terminal_server_upgrade_required"));
        assert_eq!(f.host.lookup_tab_any(id).unwrap().pty_id, Some(23));

        for key in ["parent_session_id", "parent_host_id"] {
            let mut params = params.clone();
            params[key] = json!("forged");
            let error = call("host.tab_create", params)
                .await
                .unwrap()
                .error
                .unwrap();
            assert_eq!(error.data.kind, ErrorKind::InvalidParams);
        }
        for method in [
            "admin.plugin_revoke",
            "host.tab_mark_seen",
            "host.catalog_subscribe",
            "host.tab_activity_changed",
            "host.tab_seen_changed",
        ] {
            assert!(!crate::hub::allowed(method));
            assert_eq!(
                call(method, json!({}))
                    .await
                    .unwrap()
                    .error
                    .unwrap()
                    .data
                    .kind,
                ErrorKind::PermissionDenied
            );
        }
    }

    #[tokio::test]
    async fn ut05_live_swap_crash_and_revoke_clear_only_the_retired_badges() {
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, host) = fixture_plugins(&f).await;
        let probe = Probe::new(&f, "badge", true, false);
        let path = probe.dir.join("plugin.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["capabilities"] = json!(["host_read", "ui_badge"]);
        manifest["subscriptions"] = json!([]);
        fs::write(path, manifest.to_string()).unwrap();
        fs::write(
            probe.dir.join("probe.py"),
            r#"
import json, sys
def send(**value):
    print(json.dumps(dict(jsonrpc="2.0", **value)), flush=True)
hello = json.loads(sys.stdin.readline())
send(id=hello["id"], result={"name":"badge","version":"1","methods":[{"name":"ext.badge.probe"}]})
for raw in sys.stdin:
    req = json.loads(raw)
    params = req["params"]
    if params == "crash":
        sys.exit(1)
    send(id=0, method="host.plugin_badge_set", params=params)
    response = json.loads(sys.stdin.readline())
    assert response["result"] == {"ok":True}
    send(id=req["id"], result=True)
"#,
        )
        .unwrap();
        plugins
            .link_commit(probe.prepared(plugins), host.clone())
            .await
            .unwrap();
        let room = f.host.plugin_catalog().rooms[0].id.clone();
        let put = |label| {
            plugins.call_ext(
                "ext.badge.probe",
                json!({
                    "room_id":room,"key":"shared","icon":"info","label":label
                }),
            )
        };
        put("old").await.unwrap();
        let old = plugins.plugins.lock().unwrap()["badge"].clone();
        assert_eq!(f.host.fixture_plugin_badges()[0].label, "old");

        plugins.reload("badge", host.clone()).await.unwrap();
        assert!(f.host.fixture_plugin_badges().is_empty());
        assert!(!old.generation.accepting());
        put("new").await.unwrap();
        // A delayed completion from the retired generation cannot clear the replacement.
        assert!(
            f.host
                .plugin_badge_clear(
                    old.instance_gen,
                    PluginBadgeClearParams {
                        room_id: room.clone(),
                        tab_id: None,
                        key: "shared".into(),
                    }
                )
                .is_err()
        );
        f.host
            .plugin_transition(Some(old.instance_gen), None, || {});
        assert_eq!(f.host.fixture_plugin_badges()[0].label, "new");

        assert_eq!(
            plugins
                .call_ext("ext.badge.probe", json!("crash"))
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::PluginUnavailable
        );
        assert!(f.host.fixture_plugin_badges().is_empty());
        plugins.reload("badge", host).await.unwrap();
        put("revocable").await.unwrap();
        plugins.revoke("badge").await.unwrap();
        assert!(f.host.fixture_plugin_badges().is_empty());
    }

    // These children exchange only fixture JSON over stdio; no real sockets or credentials.
    const PROBE: &str = r#"
import json, os, pathlib, sys, time
marker, gate, name = sys.argv[1:4]
req = json.loads(sys.stdin.readline())
assert req['method'] == 'plugin.hello'
params = req['params']
assert params['protocol_version'] == 2
assert 'instance_gen' in params and 'subscribed_topics' in params
assert not any(k.startswith('DDG_') for k in os.environ)
print(json.dumps(dict(jsonrpc='2.0', id=99, method='host.catalog_get', params={})), flush=True)
assert json.loads(sys.stdin.readline())['error']
with open(marker, 'a') as fp:
    print(json.dumps(dict(pid=os.getpid(), params=params)), file=fp)
if gate:
    while not pathlib.Path(gate).exists():
        time.sleep(0.01)
print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=dict(
    name=name, version=VERSION, methods=[dict(name='ext.' + name + '.probe')],
    events=params.get('subscribed_topics', [])))), flush=True)
for line in sys.stdin:
    req = json.loads(line)
    if req.get('method') == 'plugin.event':
        continue
    print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=LABEL)), flush=True)
"#;

    struct Probe {
        dir: PathBuf,
        marker: PathBuf,
        gate: PathBuf,
    }

    impl Probe {
        fn new(fixture: &Fixture, name: &str, actions: bool, held: bool) -> Self {
            let root = &fixture.host.paths.state_dir;
            let dir = root.join("manual").join(name);
            let marker = root.join(format!("{name}.hello"));
            let gate = root.join(format!("{name}.continue"));
            fs::create_dir_all(&dir).unwrap();
            let mut manifest = json!({
                "name": name, "version": "1", "protocol_version": 2,
                "methods": [format!("ext.{name}.probe")],
                "command": ["python3", "./probe.py", marker, if held { gate.to_str().unwrap() } else { "" }, name],
                "capabilities": ["host_read"]
            });
            if actions {
                manifest["subscriptions"] = json!(["room"]);
                manifest["actions"] = json!([
                    {"kind":"rpc","id":"read","label":"Read","scope":"host",
                     "method":format!("ext.{name}.probe"),"default_params":{"q":1}},
                    {"kind":"tui","id":"view","label":"View","scope":"host","argv":["./view"],"mode":"tab"}
                ]);
            }
            fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
            let probe = Self { dir, marker, gate };
            probe.script("first", "1");
            probe
        }

        fn script(&self, label: &str, version: &str) {
            fs::write(
                self.dir.join("probe.py"),
                format!("LABEL = {label:?}\nVERSION = {version:?}\n{PROBE}"),
            )
            .unwrap();
        }

        fn hellos(&self) -> Vec<Value> {
            fs::read_to_string(&self.marker)
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        async fn wait_for_hello(&self, index: usize) -> u32 {
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    if let Some(hello) = self.hellos().get(index) {
                        return hello["pid"].as_u64().unwrap() as u32;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap()
        }

        fn release(&self) {
            fs::write(&self.gate, []).unwrap();
        }

        fn prepared(&self, plugins: &PluginHost) -> admin::LinkCommitParams {
            let p = plugins.link_prepare(&self.dir).unwrap();
            admin::LinkCommitParams {
                canonical_dir: p.canonical_dir,
                expected_manifest_sha256: p.manifest_sha256,
                expected_old_state: p.old_state,
            }
        }

        fn hold(&self) {
            fs::remove_file(&self.gate).unwrap();
        }
    }

    async fn fixture_plugins(f: &Fixture) -> (&Arc<PluginHost>, Weak<HostService>) {
        let plugins = &f.host.plugins;
        let host = Arc::downgrade(&f.host);
        plugins
            .load_dir(&f.host.paths.state_dir.join("manual"), host.clone())
            .await;
        (plugins, host)
    }

    fn snapshot(p: admin::TrustPrepareResult) -> admin::TrustCommitParams {
        admin::TrustCommitParams {
            stage_id: p.stage_id,
            expected_tree_sha256: p.package_tree_sha256,
            expected_old_state: p.old_state,
        }
    }

    #[tokio::test]
    async fn legacy_approvals_survive_cold_start_but_cannot_execute_or_be_reapproved() {
        let f = Fixture::new(fixture_catalog()).await;
        let linked = Probe::new(&f, "legacy", false, false);
        let current = Probe::new(&f, "current", false, false);
        let manual = linked.dir.parent().unwrap();
        let root = f.host.paths.plugin_store_dir();
        let journal = root.join("trust.json");
        let store = Store::open(root.clone(), manual, f.host.host_id.clone()).unwrap();
        let (modern, _) = read_manifest(&current.dir).unwrap().unwrap();
        let modern = Entry::approved(modern, PluginSource::LocalLink {
            canonical_dir: current.dir.canonicalize().unwrap().to_str().unwrap().into(),
        });
        let legacy_path = linked.dir.join("plugin.json");
        let spawn_marker = f.host.paths.state_dir.join("legacy-spawned");
        fs::write(linked.dir.join("probe.py"), format!("from pathlib import Path
Path({:?}).touch()
", spawn_marker.to_str().unwrap())).unwrap();
        let (mut legacy, _) = read_manifest(&linked.dir).unwrap().unwrap();
        legacy.protocol_version = 1;
        legacy.methods.clear();
        fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut legacy_link = Entry::approved(legacy.clone(), PluginSource::LocalLink {
            canonical_dir: linked.dir.canonicalize().unwrap().to_str().unwrap().into(),
        });
        let unsupported = require_plugin_protocol(1).unwrap_err();
        assert_eq!(store.commit("legacy", &store.read().unwrap().state("legacy"), Some(legacy_link.clone())).unwrap_err(), unsupported);
        legacy_link.entry_revision = 1;
        let stage = store.stage().unwrap();
        let frozen = store.freeze_manual(&linked.dir, &stage).unwrap();
        let mut legacy_snapshot = Entry::approved(legacy, PluginSource::ManualSnapshot {
            package_tree_sha256: frozen.package_tree_sha256.clone(),
        });
        store.install(&stage, &legacy_snapshot, frozen).unwrap();
        drop(stage);
        let mut saved = json!({"schema_version":1,"host_id":f.host.host_id,"next_revision":3,
            "entries":{"legacy":legacy_link},"tombstones":{"removed":2}});
        let bytes = |value: &Value| serde_json::to_vec_pretty(value).unwrap();
        let initial = bytes(&saved);
        fs::write(&journal, &initial).unwrap();
        let only = PluginHost::empty();
        let host = Arc::downgrade(&f.host);
        only.load_dir(manual, host.clone()).await;
        assert!(only.discover_methods().is_empty());
        assert_eq!(fs::read(&journal).unwrap(), initial);
        drop(only);

        saved["entries"]["current"] = serde_json::to_value(modern.clone()).unwrap();
        saved["entries"]["current"]["entry_revision"] = json!(3);
        saved["next_revision"] = json!(4);
        let mixed = bytes(&saved);
        fs::write(&journal, &mixed).unwrap();
        let (plugins, _) = fixture_plugins(&f).await;
        let (seed, _) = f.host.plugin_subscribe(1);
        let stopped = seed.plugins.iter().find(|p| p.name == "legacy").unwrap();
        assert_eq!(stopped.status, PluginStatus::Stopped);
        assert_eq!(stopped.error.as_deref(), Some(unsupported.as_str()));
        assert!(stopped.methods.is_empty() && stopped.actions.is_empty());
        assert_eq!(plugins.discover_methods().len(), 1);
        assert_eq!(plugins.call_ext("ext.current.probe", Value::Null).await.unwrap(), "first");
        assert_eq!(plugins.reload("legacy", host.clone()).await.unwrap_err(), unsupported);
        assert_eq!(plugins.call_ext("ext.legacy.probe", Value::Null).await.unwrap_err().data.code.as_deref(), Some(UNSUPPORTED_PLUGIN_PROTOCOL));
        let action = serde_json::from_value(json!({"plugin":"legacy","action_id":"read","expected_action_rev":1})).unwrap();
        assert_eq!(plugins.action_run(&f.host, action, || true).await.unwrap_err().data.code.as_deref(), Some(UNSUPPORTED_PLUGIN_PROTOCOL));
        let origin = PluginTabOrigin::ReverseRpc { plugin_name: "legacy".into(), source_digest: source_digest(&legacy_link) };
        assert_eq!(plugins.execution_root(&origin).unwrap_err(), unsupported);
        assert_eq!(plugins.trust_prepare(manual, "legacy").unwrap_err(), unsupported);
        assert_eq!(plugins.link_prepare(&linked.dir).unwrap_err(), unsupported);
        assert_eq!(plugins.link_commit(admin::LinkCommitParams {
            canonical_dir: linked.dir.canonicalize().unwrap().to_str().unwrap().into(),
            expected_manifest_sha256: sha256(&fs::read(&legacy_path).unwrap()),
            expected_old_state: plugins.store().unwrap().read().unwrap().state("legacy"),
        }, host.clone()).await.unwrap_err(), unsupported);
        let omitted = fs::read_to_string(&legacy_path).unwrap().replace("\"protocol_version\":1,", "");
        fs::write(&legacy_path, omitted).unwrap();
        assert_eq!(plugins.trust_prepare(manual, "legacy").unwrap_err(), unsupported);
        let second = manual.join("same-name");
        fs::create_dir(&second).unwrap();
        let mut duplicate = modern.manifest();
        duplicate.name = "legacy".into();
        duplicate.methods.clear();
        fs::write(second.join("plugin.json"), serde_json::to_vec(&duplicate).unwrap()).unwrap();
        assert_eq!(plugins.trust_prepare(manual, "legacy").unwrap_err(), "ambiguous_manual_plugin");
        assert!(!spawn_marker.exists());
        assert_eq!(fs::read(&journal).unwrap(), mixed);

        plugins.link_commit(current.prepared(plugins), host.clone()).await.unwrap();
        let after: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(after["entries"]["legacy"], saved["entries"]["legacy"]);
        assert_eq!(after["entries"]["current"]["entry_revision"], 4);
        assert_eq!(after["tombstones"], saved["tombstones"]);
        let current_path = current.dir.join("plugin.json");
        let approved_manifest = fs::read_to_string(&current_path).unwrap();
        fs::write(&current_path, approved_manifest.replace("\"protocol_version\":2", "\"protocol_version\":1")).unwrap();
        assert_eq!(plugins.reload("current", host.clone()).await.unwrap_err(), unsupported);
        assert_eq!(current.hellos().len(), 2);
        fs::write(&current_path, approved_manifest).unwrap();
        assert_eq!(plugins.uninstall("legacy").await.unwrap_err(), "plugin_source_mismatch");
        plugins.revoke("legacy").await.unwrap();
        assert_eq!(plugins.reload("legacy", host).await.unwrap_err(), "plugin_revoked");
        plugins.unlink("legacy").await.unwrap();
        assert!(legacy_path.exists());

        // Seed an old frozen approval, then exercise its supported cleanup route.
        let mut after: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        legacy_snapshot.entry_revision = after["next_revision"].as_u64().unwrap();
        after["next_revision"] = json!(legacy_snapshot.entry_revision + 1);
        after["entries"]["legacy"] = serde_json::to_value(&legacy_snapshot).unwrap();
        fs::write(&journal, bytes(&after)).unwrap();
        assert_eq!(plugins.unlink("legacy").await.unwrap_err(), "plugin_source_mismatch");
        plugins.revoke("legacy").await.unwrap();
        plugins.uninstall("legacy").await.unwrap();
        let final_trust: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(final_trust["entries"]["current"], after["entries"]["current"]);
        assert_eq!(final_trust["tombstones"]["removed"], 2);
        assert!(final_trust["tombstones"]["legacy"].as_u64().unwrap() > legacy_snapshot.entry_revision);
        assert!(!spawn_marker.exists());
    }

    #[tokio::test]
    async fn ut03_manual_snapshot_is_frozen_and_only_approved_copies_start() {
        let f = Fixture::new(fixture_catalog()).await;
        let probe = Probe::new(&f, "manual", false, false);
        let (plugins, host) = fixture_plugins(&f).await;
        assert!(probe.hellos().is_empty());
        assert_eq!(
            plugins
                .manual_plugins(probe.dir.parent().unwrap())
                .unwrap()
                .len(),
            1
        );
        let prepare = || {
            plugins
                .trust_prepare(probe.dir.parent().unwrap(), "manual")
                .unwrap()
        };
        let abandoned = prepare();
        let staging = f.host.paths.plugin_store_dir().join("staging");
        assert!(staging.join(&abandoned.stage_id).is_dir());
        plugins.stage_abort(&abandoned.stage_id);
        assert!(!staging.join(&abandoned.stage_id).exists());
        assert_eq!(
            plugins
                .trust_commit(snapshot(abandoned), host.clone())
                .await
                .unwrap_err(),
            "stage_not_found"
        );
        let prepared = prepare();
        probe.script("changed source", "1");
        assert!(probe.hellos().is_empty());
        plugins
            .trust_commit(snapshot(prepared), host.clone())
            .await
            .unwrap();
        assert_eq!(
            plugins
                .call_ext("ext.manual.probe", Value::Null)
                .await
                .unwrap(),
            "first"
        );
        assert_eq!(probe.hellos().len(), 1);
        assert_eq!(fs::read_dir(staging).unwrap().count(), 0);

        plugins.revoke("manual").await.unwrap();
        assert_eq!(
            plugins.reload("manual", host.clone()).await.unwrap_err(),
            "plugin_revoked"
        );
        assert!(!plugins.owns_pid(probe.hellos()[0]["pid"].as_u64().unwrap() as u32));
        let cold = PluginHost::empty();
        cold.load_dir(probe.dir.parent().unwrap(), host.clone())
            .await;
        assert!(cold.discover_methods().is_empty());
        assert_eq!(probe.hellos().len(), 1);

        let stale = prepare();
        plugins.uninstall("manual").await.unwrap();
        let after_uninstall = prepare();
        assert!(matches!(
            after_uninstall.old_state,
            ExpectedOldState::Absent {
                last_tombstone_revision: Some(_)
            }
        ));
        plugins
            .trust_commit(snapshot(after_uninstall), host.clone())
            .await
            .unwrap();
        assert_eq!(
            plugins
                .call_ext("ext.manual.probe", Value::Null)
                .await
                .unwrap(),
            "changed source"
        );
        assert_eq!(
            plugins
                .trust_commit(snapshot(stale), host)
                .await
                .unwrap_err(),
            "revision_conflict"
        );
        assert_eq!(probe.hellos().len(), 2);
        assert!(probe.dir.join("probe.py").is_file());
        plugins.uninstall("manual").await.unwrap();
    }

    #[tokio::test]
    async fn ut03_local_link_rechecks_approved_bytes_then_allows_script_reload() {
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, host) = fixture_plugins(&f).await;
        let probe = Probe::new(&f, "link", true, false);
        fs::copy(probe.dir.join("probe.py"), probe.dir.join("other.py")).unwrap();
        let path = probe.dir.join("plugin.json");
        let bytes = fs::read(&path).unwrap();
        let original: Value = serde_json::from_slice(&bytes).unwrap();
        for (field, replacement) in [
            ("/capabilities", json!(["host_read", "host_write"])),
            ("/command/1", json!("./other.py")),
            ("/actions/0/default_params/q", json!(9)),
            ("/actions/1/argv/0", json!("./other")),
            ("/actions/1/mode", json!("overlay")),
        ] {
            let approved = probe.prepared(plugins);
            let mut changed = original.clone();
            *changed.pointer_mut(field).unwrap() = replacement;
            fs::write(&path, changed.to_string()).unwrap();
            assert_eq!(
                plugins
                    .link_commit(approved, host.clone())
                    .await
                    .unwrap_err(),
                "manifest_changed",
                "{field}"
            );
            assert!(probe.hellos().is_empty(), "{field}");
            fs::write(&path, &bytes).unwrap();
        }
        let approved = probe.prepared(plugins);
        let mut whitespace = bytes.clone();
        whitespace.push(b'\n');
        fs::write(&path, whitespace).unwrap();
        assert_eq!(
            plugins
                .link_commit(approved, host.clone())
                .await
                .unwrap_err(),
            "manifest_changed"
        );
        fs::write(&path, &bytes).unwrap();

        let stale = probe.prepared(plugins);
        plugins
            .link_commit(probe.prepared(plugins), host.clone())
            .await
            .unwrap();
        assert_eq!(
            plugins.link_commit(stale, host.clone()).await.unwrap_err(),
            "revision_conflict"
        );
        assert_eq!(probe.hellos().len(), 1);
        assert_eq!(
            probe.hellos()[0]["params"]["subscribed_topics"],
            json!(["room"])
        );
        assert_eq!(
            plugins
                .call_ext("ext.link.probe", Value::Null)
                .await
                .unwrap(),
            "first"
        );
        probe.script("second", "1");
        plugins.reload("link", host.clone()).await.unwrap();
        assert_eq!(
            plugins
                .call_ext("ext.link.probe", Value::Null)
                .await
                .unwrap(),
            "second"
        );
        let hellos = probe.hellos();
        assert_eq!(hellos.len(), 2);
        assert!(
            hellos[1]["params"]["instance_gen"].as_u64()
                > hellos[0]["params"]["instance_gen"].as_u64()
        );
        assert!(!plugins.owns_pid(hellos[0]["pid"].as_u64().unwrap() as u32));

        let mut changed = original;
        changed["actions"][0]["default_params"]["q"] = json!(42);
        fs::write(&path, changed.to_string()).unwrap();
        assert!(
            plugins
                .reload("link", host)
                .await
                .unwrap_err()
                .starts_with("approval_required")
        );
        assert_eq!(probe.hellos().len(), 2);
        assert_eq!(
            plugins
                .call_ext("ext.link.probe", Value::Null)
                .await
                .unwrap(),
            "second"
        );
        plugins.unlink("link").await.unwrap();
        assert!(path.is_file());
    }

    #[tokio::test]
    async fn ut03_other_name_can_commit_during_hello_and_neither_update_is_lost() {
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, host) = fixture_plugins(&f).await;
        let a = Probe::new(&f, "alpha", false, true);
        let b = Probe::new(&f, "beta", false, false);
        let c = Probe::new(&f, "gamma", false, false);
        let b_params = b.prepared(plugins);
        let c_params = c.prepared(plugins);
        let task = {
            let plugins = plugins.clone();
            let host = host.clone();
            let params = a.prepared(&plugins);
            tokio::spawn(async move { plugins.link_commit(params, host).await })
        };
        a.wait_for_hello(0).await;
        assert!(plugins.discover_methods().is_empty());
        let (b_result, c_result) = tokio::join!(
            plugins.link_commit(b_params, host.clone()),
            plugins.link_commit(c_params, host)
        );
        b_result.unwrap();
        c_result.unwrap();
        a.release();
        task.await.unwrap().unwrap();
        let trust = plugins.store().unwrap().read().unwrap();
        let names: Vec<_> = trust.entries.keys().map(String::as_str).collect();
        assert_eq!(names, ["alpha", "beta", "gamma"]);
        assert_eq!(plugins.discover_methods().len(), 3);
        for name in names {
            plugins.unlink(name).await.unwrap();
        }
    }

    #[tokio::test]
    async fn ut03_trust_rmw_preserves_simultaneous_different_names() {
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, _) = fixture_plugins(&f).await;
        let store = plugins.store().unwrap();
        let writes = ["left", "right"].map(|name| {
            let probe = Probe::new(&f, name, false, false);
            let prepared = plugins.link_prepare(&probe.dir).unwrap();
            (name, prepared)
        });
        let barrier = std::sync::Barrier::new(writes.len());
        std::thread::scope(|s| {
            for (name, prepared) in writes {
                let barrier = &barrier;
                s.spawn(move || {
                    let entry = Entry::approved(
                        prepared.manifest,
                        PluginSource::LocalLink {
                            canonical_dir: prepared.canonical_dir,
                        },
                    );
                    barrier.wait();
                    store
                        .commit(name, &prepared.old_state, Some(entry))
                        .unwrap();
                });
            }
        });
        let trust = store.read().unwrap();
        assert_eq!(trust.entries.len(), 2);
        assert_ne!(trust.state("left"), trust.state("right"));
    }

    #[tokio::test]
    async fn ut03_candidate_reaped_and_old_resumes_on_drain_cas_and_storage_failures() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, host) = fixture_plugins(&f).await;
        let probe = Probe::new(&f, "rollback", true, true);
        probe.release();
        plugins
            .link_commit(probe.prepared(plugins), host.clone())
            .await
            .unwrap();
        let old = plugins.plugins.lock().unwrap()["rollback"].clone();
        let store = plugins.store().unwrap();
        let root = f.host.paths.plugin_store_dir();
        let mut faults = vec!["drain", "cas", "hello"];
        // When running as root the OS will ignore this permission fault.
        if unsafe { libc::geteuid() } != 0 {
            faults.push("write");
        } else {
            eprintln!("write failure not run: root bypasses directory permissions");
        }
        for (index, reason) in faults.into_iter().enumerate() {
            probe.hold();
            probe.script("candidate", if reason == "hello" { "wrong" } else { "1" });
            let prepared = probe.prepared(plugins);
            let old_state = prepared.expected_old_state.clone();
            let task = {
                let plugins = plugins.clone();
                let host = host.clone();
                tokio::spawn(async move { plugins.link_commit(prepared, host).await })
            };
            let candidate_pid = probe.wait_for_hello(index + 1).await;
            assert!(plugins.owns_pid(candidate_pid));
            let read = if reason == "drain" {
                Some(old.generation.gate.read().await)
            } else {
                None
            };
            if reason == "cas" {
                // Fault injection: an exceptional writer changes the same revision after precheck.
                let old_entry = store.read().unwrap().entries["rollback"].clone();
                store
                    .commit("rollback", &old_state, Some(old_entry))
                    .unwrap();
            }
            let durable = fs::read(root.join("trust.json")).unwrap();
            if reason == "write" {
                // Existing lock and trust remain readable; only creation of the atomic temp fails.
                fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
            }
            probe.release();
            let result = task.await.unwrap();
            if reason == "write" {
                fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            }
            drop(read);
            let error = result.unwrap_err();
            match reason {
                "drain" => assert_eq!(error, "plugin_busy_drain_timeout"),
                "cas" => assert_eq!(error, "revision_conflict"),
                "write" => assert!(
                    error.starts_with("plugin_store_io:") && error.contains("(os error 13)"),
                    "{error}"
                ),
                "hello" => assert_eq!(error, "plugin.hello differs from approved manifest"),
                _ => unreachable!(),
            }
            assert!(!plugins.owns_pid(candidate_pid), "{reason}");
            assert!(old.generation.accepting(), "{reason}");
            assert!(old.generation.gate.try_write().is_ok(), "{reason}");
            assert!(Arc::ptr_eq(
                &plugins.plugins.lock().unwrap()["rollback"],
                &old
            ));
            assert_eq!(fs::read(root.join("trust.json")).unwrap(), durable);
            assert_eq!(
                plugins
                    .call_ext("ext.rollback.probe", Value::Null)
                    .await
                    .unwrap(),
                "first"
            );
        }
        plugins.unlink("rollback").await.unwrap();
    }

    #[tokio::test]
    async fn ut02_overlapping_plugin_roots_do_not_create_tighten_or_delete() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let f = Fixture::new(fixture_catalog()).await;
        let state = &f.host.paths.state_dir;
        let root = f.host.paths.plugin_store_dir();
        let nested = root.join("staging/missing");
        let alias = state.join("state-alias");
        symlink(state, &alias).unwrap();
        let dangling = state.join("dangling");
        symlink(state.join("nonexistent"), &dangling).unwrap();
        for manual in [
            &root,
            state,
            &nested,
            &alias.join("plugins/child"),
            &state.join("PLUGINS/child"),
            &dangling,
        ] {
            assert_eq!(
                Store::open(root.clone(), manual, f.host.host_id.clone())
                    .err()
                    .unwrap(),
                "store_path_conflict",
                "{manual:?}"
            );
            assert!(!root.exists());
        }

        let manual = state.join("manual");
        fs::create_dir(&manual).unwrap();
        fs::set_permissions(&manual, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&manual, &root).unwrap();
        assert_eq!(
            Store::open(root.clone(), &manual, f.host.host_id.clone())
                .err()
                .unwrap(),
            "store_path_conflict"
        );
        assert_eq!(
            fs::metadata(&manual).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(&manual).unwrap().count(), 0);
        fs::remove_file(&root).unwrap();
        let store = Store::open(root.clone(), &manual, f.host.host_id.clone()).unwrap();
        let orphan = store.stage().unwrap().simulate_crash();
        let trust = root.join("trust.json");
        fs::write(&trust, b"corrupt but not ours to move").unwrap();
        fs::remove_file(root.join("plugins.lock")).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(root.join("staging"), fs::Permissions::from_mode(0o755)).unwrap();
        let alias = state.join("store-alias");
        symlink(&root, &alias).unwrap();
        for manual in [
            &root,
            state,
            &nested,
            &alias,
            &alias.join("staging/missing"),
        ] {
            let plugins = PluginHost::empty();
            plugins.load_dir(manual, Arc::downgrade(&f.host)).await;
            assert_eq!(
                plugins.manual_plugins(manual).unwrap_err(),
                "store_path_conflict"
            );
            assert_eq!(
                plugins.trust_prepare(manual, "test").unwrap_err(),
                "store_path_conflict"
            );
            assert!(orphan.is_dir(), "{manual:?}");
            assert_eq!(fs::read(&trust).unwrap(), b"corrupt but not ours to move");
            assert!(!root.join("plugins.lock").exists());
            assert!(!nested.exists());
            for path in [&root, &root.join("staging")] {
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o755
                );
            }
        }
    }

    #[tokio::test]
    async fn ut02_runtime_overlap_blocks_discovery_staging_and_cleanup() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new(fixture_catalog()).await;
        let state = &f.host.paths.state_dir;
        let manual = state.join("manual");
        let real_manual = state.join("real-manual");
        fs::create_dir(&real_manual).unwrap();
        symlink(&real_manual, &manual).unwrap();
        let (plugins, _) = fixture_plugins(&f).await;
        let root = f.host.paths.plugin_store_dir();
        let store = plugins.store().unwrap();
        let active = store.stage().unwrap();
        let active_dir = active.package().parent().unwrap().to_owned();
        let count = || fs::read_dir(root.join("staging")).unwrap().count();
        let outward_alias = root.join("manual-outward-alias");
        symlink(&real_manual, &outward_alias).unwrap();
        for input in [&root, &root.join("staging/missing"), &outward_alias] {
            assert_eq!(
                plugins.manual_plugins(input).unwrap_err(),
                "store_path_conflict"
            );
            assert_eq!(
                plugins.trust_prepare(input, "test").unwrap_err(),
                "store_path_conflict"
            );
            assert_eq!(count(), 1);
        }
        fs::remove_file(&manual).unwrap();
        symlink(&root, &manual).unwrap();
        assert_eq!(
            plugins.manual_plugins(&real_manual).unwrap_err(),
            "store_path_conflict"
        );
        assert_eq!(
            plugins.trust_prepare(&real_manual, "test").unwrap_err(),
            "store_path_conflict"
        );
        assert_eq!(store.stage().err().unwrap(), "store_path_conflict");
        drop(active);
        assert!(active_dir.is_dir());
        assert_eq!(count(), 1);
        fs::remove_file(&manual).unwrap();
        symlink(&real_manual, &manual).unwrap();
        let cold = PluginHost::empty();
        cold.load_dir(&manual, Arc::downgrade(&f.host)).await;
        assert!(cold.store().is_ok());
        assert!(!active_dir.exists());
    }

    #[tokio::test]
    async fn ut02_canonical_snapshot_and_archive_golden_vectors() {
        let f = Fixture::new(fixture_catalog()).await;
        crate::plugin_store::assert_cold_start_vectors(&f.host.paths.state_dir);
    }

    #[tokio::test]
    async fn ut02_release_sidecar_and_cold_start_are_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new(fixture_catalog()).await;
        let (plugins, host) = fixture_plugins(&f).await;
        let probe = Probe::new(&f, "package", false, false);
        fs::write(probe.dir.join(".ddg-tree-meta.json"), "package-owned").unwrap();
        let paths = &f.host.paths;
        let root = paths.plugin_store_dir();
        let store = plugins.store().unwrap();
        let golden = store.stage().unwrap();
        let tree = store.freeze_manual(&probe.dir, &golden).unwrap();
        let digest = tree.package_tree_sha256;
        drop(golden);

        let asset = paths.state_dir.join("fixture.tar.gz");
        assert!(
            std::process::Command::new("tar")
                .env("COPYFILE_DISABLE", "1")
                .args([
                    "--format=ustar",
                    "-czf",
                    asset.to_str().unwrap(),
                    "-C",
                    probe.dir.to_str().unwrap(),
                    "plugin.json",
                    "probe.py",
                    ".ddg-tree-meta.json"
                ])
                .status()
                .unwrap()
                .success()
        );
        let bytes = fs::read(&asset).unwrap();
        let params = admin::ReleaseInstallParams {
            expected_host_id: f.host.host_id.clone(),
            expected_release_meta: admin::ReleaseMeta {
                repo: "synthetic/fixture".into(),
                release_id: 1,
                tag: "v1".into(),
                plugin_name: "package".into(),
                version: "1".into(),
            },
            asset_name: "fixture.tar.gz".into(),
            expected_asset_sha256: sha256(&bytes),
            expected_tree_sha256: digest.clone(),
            expected_old_state: store.read().unwrap().state("package"),
            asset_size: bytes.len() as u64,
        };
        let install =
            |params| plugins.release_install(params, std::io::Cursor::new(bytes.clone()), host.clone());
        let mut wrong_host = params.clone();
        wrong_host.expected_host_id = "not-this-host".into();
        assert_eq!(install(wrong_host).await.unwrap_err(), "host_id_mismatch");
        assert!(probe.hellos().is_empty());
        install(params.clone()).await.unwrap();
        assert_eq!(
            plugins
                .call_ext("ext.package.probe", Value::Null)
                .await
                .unwrap(),
            "first"
        );
        let installed = root.join("installed/package");
        let package = installed.join("releases").join(&digest);
        let sidecar = installed.join("meta").join(format!("{digest}.json"));
        assert_eq!(
            fs::read_to_string(package.join(".ddg-tree-meta.json")).unwrap(),
            "package-owned"
        );
        for dir in [&root, &installed, &package] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        for file in [root.join("trust.json"), root.join("plugins.lock"), sidecar] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let cold = PluginHost::empty();
        let manual_root = probe.dir.parent().unwrap();
        cold.load_dir(manual_root, host.clone()).await;
        assert_eq!(
            cold.call_ext("ext.package.probe", Value::Null)
                .await
                .unwrap(),
            "first"
        );
        assert_eq!(probe.hellos().len(), 2);
        let cold_instance = cold.plugins.lock().unwrap().remove("package").unwrap();
        cold_instance.stop().await;
        let original = fs::read(package.join("probe.py")).unwrap();
        let mut changed = original.clone();
        let byte = changed.windows(5).position(|w| w == b"first").unwrap();
        changed[byte] = b'F';
        fs::write(package.join("probe.py"), &changed).unwrap();
        let other = PluginHost::empty();
        other.load_dir(manual_root, host.clone()).await;
        assert!(other.discover_methods().is_empty());
        assert!(
            plugins
                .reload("package", host.clone())
                .await
                .unwrap_err()
                .starts_with("integrity_error")
        );
        let current = store.read().unwrap().state("package");
        let update = admin::ReleaseInstallParams {
            expected_old_state: current,
            ..params
        };
        assert!(
            install(update)
                .await
                .unwrap_err()
                .starts_with("integrity_error")
        );
        assert_eq!(fs::read(package.join("probe.py")).unwrap(), changed);
        assert_eq!(probe.hellos().len(), 2);
        assert_eq!(
            plugins
                .call_ext("ext.package.probe", Value::Null)
                .await
                .unwrap(),
            "first"
        );
        let last = plugins.plugins.lock().unwrap().remove("package").unwrap();
        last.stop().await;
        fs::write(package.join("probe.py"), &original).unwrap();

        let trust = root.join("trust.json");
        let actual = fs::read(&trust).unwrap();
        let orphan = store.stage().unwrap().simulate_crash();
        assert_eq!(
            Store::open(root.clone(), manual_root, "copied-host".into())
                .err()
                .unwrap(),
            "host_id_mismatch"
        );
        assert_eq!(fs::read(&trust).unwrap(), actual);
        assert!(orphan.exists());
        let mut corrupt: Value = serde_json::from_slice(&actual).unwrap();
        corrupt["entries"]["package"]["source"]["package_tree_sha256"] = json!("not-a-digest");
        let malformed_digest = serde_json::to_vec(&corrupt).unwrap();
        fs::write(&trust, &malformed_digest).unwrap();
        let recovered = PluginHost::empty();
        recovered.load_dir(manual_root, host).await;
        assert!(recovered.discover_methods().is_empty());
        assert!(
            recovered
                .store()
                .unwrap()
                .read()
                .unwrap()
                .entries
                .is_empty()
        );
        assert!(!orphan.exists());
        assert!(!trust.exists());
        let backed_up = fs::read_dir(&root)
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("trust.json.corrupt.")
            })
            .unwrap();
        assert_eq!(
            fs::read(backed_up.path()).unwrap(),
            malformed_digest
        );
        assert_eq!(probe.hellos().len(), 2);
    }

    #[test]
    fn parses_plugin_toml_manifest() {
        let toml = r#"
            # Sample backend plugin
            name = "demo"
            version = "0.1.0"
            protocol_version = 2
            command = ["python3", "./demo_plugin.py"]
            capabilities = ["host_read"]
            timeout_ms = 5000
        "#;
        let m = PluginManifest::parse(Some(toml.as_bytes()), None)
            .unwrap()
            .unwrap();
        assert_eq!(m.name, "demo");
        assert_eq!(m.command, vec!["python3", "./demo_plugin.py"]);
        assert_eq!(m.capabilities, vec![PluginCapability::HostRead]);
        assert_eq!(m.timeout_ms, 5000);
    }
}
