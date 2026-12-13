//! Private operator socket. Token snapshots only travel over the spawned child's pipes.

use crate::{
    catalog_store::{LegacyCatalog, classify_for_startup},
    host_service::HostService,
    paths::Paths,
    term_conn::TermConn,
    token_store::{MAX_SNAPSHOT, TokenStore},
};
use ddg_agents_os::{
    ipc::{AsyncListener, AsyncStream, LocalListener, peer_credentials, peer_is_current_user},
    lock::FileLock,
};
use ddg_agents_proto::{
    rpc::{ErrorKind, Request, Response, RpcError},
    terminal::PtyListResult,
};
use serde_json::json;
use std::{
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
#[cfg(unix)]
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    process::Stdio,
};
#[cfg(unix)]
use tokio::process::Command;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::OwnedRwLockWriteGuard,
    time::{Instant, timeout},
};
use zeroize::Zeroizing;

const TIMEOUT: Duration = Duration::from_secs(2);
const PIPE_TIMEOUT: Duration = Duration::from_secs(10);
const WATCHDOG: Duration = Duration::from_secs(30);
const TOKENS_LOADED: &str = "tokens_loaded\n";
const BIND_NOW: &str = "bind_now\n";
const READY: &str = "ready\n";
const SOCKET_NAME: &str = "host-admin.sock";

pub fn path(paths: &Paths) -> std::path::PathBuf {
    paths.run_dir.join(SOCKET_NAME)
}

pub fn start_lock(paths: &Paths) -> std::path::PathBuf {
    paths.state_dir.join("host-start.lock")
}

pub struct Binding {
    pub public: AsyncListener,
    pub admin: AsyncListener,
    _pid: crate::server::HostPid,
    #[cfg(windows)]
    pub clients: tokio::task::JoinSet<()>,
    #[cfg(windows)]
    pub closing: tokio::sync::watch::Sender<bool>,
    _lock: FileLock,
}

impl Binding {
    pub fn bind(paths: &Paths) -> io::Result<Self> {
        let lock = FileLock::try_lock_exclusive(&paths.lock_file)?;
        Self::with_lock(paths, lock)
    }

    pub fn with_lock(paths: &Paths, lock: FileLock) -> io::Result<Self> {
        let bind = |path: &Path| {
            #[cfg(unix)]
            match ddg_agents_os::ipc::connect(path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "host socket in use",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            LocalListener::bind(path)?.into_tokio()
        };
        let admin = bind(&path(paths))?;
        let pid = crate::server::HostPid::write(paths)?;
        Ok(Self {
            public: bind(&paths.host_sock)?,
            admin,
            _pid: pid,
            #[cfg(windows)]
            clients: tokio::task::JoinSet::new(),
            #[cfg(windows)]
            closing: tokio::sync::watch::channel(false).0,
            _lock: lock,
        })
    }
}

pub type ReloadState = Arc<tokio::sync::Mutex<Option<Prepared>>>;

pub struct Prepared {
    _drain: OwnedRwLockWriteGuard<()>,
    _cloud: ddg_agents_cloud::control::Pause,
    _mesh: crate::mesh_supervisor::Pause,
    pub deadline: Instant,
}

pub fn draining() -> RpcError {
    RpcError::new(ErrorKind::Unavailable, "host is draining for reload", None)
}

fn denied() -> RpcError {
    RpcError::permission_denied("admin peer is not authorized")
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorKind::Internal, error.to_string(), None)
}

async fn authorize(host: &HostService, peer: ddg_agents_os::ipc::PeerCred) -> Result<(), RpcError> {
    let pid = peer.pid.ok_or_else(denied)?;
    if !peer_is_current_user(&peer) || host.plugins.owns_pid(pid) {
        return Err(denied());
    }
    // The ordinary watcher is paused during swap; query the currently bound Core.
    let term = TermConn::connect_existing(&host.paths, "ddg-host-admin")
        .await
        .map_err(|_| denied())?;
    let live = term.call::<PtyListResult>("pty.list", json!({})).await;
    term.close();
    if live
        .map_err(|_| denied())?
        .ptys
        .iter()
        .any(|pty| pty.pid == pid)
    {
        return Err(denied());
    }
    Ok(())
}

const HEADER_LIMIT: u64 = 16 * 1024;
const ASSET_LIMIT: u64 = 64 * 1024 * 1024;
const ASSET_IDLE: Duration = Duration::from_secs(10);
const ASSET_TOTAL: Duration = Duration::from_secs(120);
const BIND_HELPER: &str = "plugin_admin_bind";

pub struct UpdateRequest {
    stream: AsyncStream,
    request: Request,
}

pub async fn authorize_peer(
    host: &HostService,
    peer: Option<ddg_agents_os::ipc::PeerCred>,
) -> Result<(), RpcError> {
    let peer = peer.ok_or_else(denied)?;
    timeout(TIMEOUT, authorize(host, peer)).await.unwrap_or_else(|_| Err(denied()))
}

async fn header(reader: &mut BufReader<AsyncStream>) -> Option<Request> {
    let mut line = String::new();
    let n = timeout(TIMEOUT, (&mut *reader).take(HEADER_LIMIT).read_line(&mut line))
        .await.ok()?.ok()?;
    if n == 0 || !line.ends_with('\n') {
        return None;
    }
    let req: Request = serde_json::from_str(&line).ok()?;
    (req.jsonrpc == ddg_agents_proto::rpc::JSONRPC_VERSION).then_some(req)
}

async fn reply(stream: &mut AsyncStream, id: serde_json::Value, result: Result<serde_json::Value, RpcError>) {
    let response = match result {
        Ok(value) => Response::ok(id, value),
        Err(err) => Response::err(id, err),
    };
    let mut bytes = serde_json::to_vec(&response).expect("serializable");
    bytes.push(b'\n');
    let _ = timeout(TIMEOUT, stream.write_all(&bytes)).await;
}

pub async fn handle(host: Arc<HostService>, stream: AsyncStream, prepared: ReloadState, cloud: Arc<crate::cloud_worker::CloudManager>, mesh: Arc<crate::mesh_supervisor::MeshSupervisor>) -> Option<UpdateRequest> {
    let peer = peer_credentials(&stream).ok();
    let mut reader = BufReader::new(stream);
    let mut request = header(&mut reader).await?;
    if let Err(err) = authorize_peer(&host, peer).await {
        reply(reader.get_mut(), request.id, Err(err)).await;
        return None;
    }
    if request.method == BIND_HELPER {
        if request.params["expected_host_id"].as_str() != Some(&host.host_id) {
            reply(reader.get_mut(), request.id, Err(host_mismatch())).await;
            return None;
        }
        reply(reader.get_mut(), request.id, Ok(json!({"host_id": host.host_id}))).await;
        request = header(&mut reader).await?;
        if !helper_method_allowed(&request.method) {
            reply(reader.get_mut(), request.id, Err(denied())).await;
            return None;
        }
    }
    let result = match request.method.as_str() {
        "prepare_reload" => prepare_reload(&host, &prepared, &cloud, &mesh).await,
        method if method.starts_with("mesh.") => mesh.request(method, &request.params).await,
        "cloud.status" | "cloud.enroll_begin" | "cloud.enroll_complete" | "cloud.heartbeat_now" | "cloud.local_clear" => {
            cloud.request(&request.method, &request.params).await
        }
        "abort_reload" => {
            prepared.lock().await.take();
            Ok(json!({"ok": true}))
        }
        "execute_reload" => return Some(UpdateRequest { stream: reader.into_inner(), request }),
        _ => handle_plugin(&host, &mut reader, &request).await,
    };
    reply(reader.get_mut(), request.id, result).await;
    None
}

fn host_mismatch() -> RpcError {
    RpcError::with_code(ErrorKind::HostKeyMismatch, "host_id_mismatch",
        "admin daemon does not match the expected host ID", None)
}

pub fn plugin_error(message: String) -> RpcError {
    let code = message.split(':').next().unwrap_or_default();
    let kind = match code {
        "revision_conflict" | "manifest_changed" | "approval_required" => ErrorKind::Conflict,
        "plugin_not_found" | "stage_not_found" => ErrorKind::NotFound,
        "plugin_revoked" => ErrorKind::PermissionDenied,
        "host_id_mismatch" => return host_mismatch(),
        _ => ErrorKind::PluginUnavailable,
    };
    if code.contains(|c: char| !(c.is_ascii_lowercase() || c == '_')) {
        return RpcError::new(kind, message, None);
    }
    RpcError::with_code(kind, code.to_owned(), message, None)
}

async fn handle_plugin(
    host: &std::sync::Arc<HostService>,
    reader: &mut BufReader<AsyncStream>,
    request: &Request,
) -> Result<serde_json::Value, RpcError> {
    use ddg_agents_proto::plugin::admin::*;
    use serde_json::Value;
    fn parse<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, RpcError> {
        serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid_params(e.to_string()))
    }
    let params = &request.params;
    let plugins = &host.plugins;
    let weak = std::sync::Arc::downgrade(host);
    // A slow upload does not hold the daemon reload gate.
    let upload = if request.method == "admin.plugin_release_install" {
        let params: ReleaseInstallParams = parse(params)?;
        if params.expected_host_id != host.host_id {
            return Err(host_mismatch());
        }
        if !(1..=ASSET_LIMIT).contains(&params.asset_size) {
            return Err(RpcError::invalid_params("invalid plugin asset size"));
        }
        if !(params.asset_name.ends_with(".zip") || params.asset_name.ends_with(".tar.gz")) {
            return Err(RpcError::invalid_params("unsupported plugin asset format"));
        }
        let file = timeout(ASSET_TOTAL, receive_asset(reader, plugins, params.asset_size))
            .await.map_err(|_| RpcError::invalid_params("plugin upload timed out"))??;
        Some((params, file))
    } else {
        None
    };
    let _op = host.reload_gate.try_read().map_err(|_| draining())?;
    let result = match request.method.as_str() {
        "admin.plugin_release_install" => {
            let (params, file) = upload.expect("validated upload");
            plugins.release_install(params, file, weak).await
        }
        "admin.plugin_trust_prepare" => {
            let p: TrustPrepareParams = parse(params)?;
            let plugins = plugins.clone();
            let dir = host.paths.plugins_dir.clone();
            let prepared = tokio::task::spawn_blocking(move || plugins.trust_prepare(&dir, &p.name))
                .await.map_err(internal)?.map_err(plugin_error)?;
            return Ok(json!(prepared));
        }
        "admin.plugin_trust_commit" => plugins.trust_commit(parse(params)?, weak).await,
        "admin.plugin_link_prepare" => {
            let p: LinkPrepareParams = parse(params)?;
            return plugins.link_prepare(Path::new(&p.dir)).map(|x| json!(x)).map_err(plugin_error);
        }
        "admin.plugin_link_commit" => plugins.link_commit(parse(params)?, weak).await,
        "admin.plugin_stage_abort" => {
            let p: StageAbortParams = parse(params)?;
            plugins.stage_abort(&p.stage_id);
            Ok(())
        }
        "admin.plugin_inspect_readonly" => {
            let p: NameParams = parse(params)?;
            return plugins.inspect_readonly(&host.paths.plugins_dir, &host.host_id, &p.name)
                .map(|x| json!(x)).map_err(plugin_error);
        }
        "admin.plugin_unlink" | "admin.plugin_reload" | "admin.plugin_revoke" | "admin.plugin_uninstall" => {
            let p: NameParams = parse(params)?;
            match request.method.as_str() {
                "admin.plugin_unlink" => plugins.unlink(&p.name).await,
                "admin.plugin_reload" => plugins.reload(&p.name, weak).await,
                "admin.plugin_revoke" => plugins.revoke(&p.name).await,
                _ => plugins.uninstall(&p.name).await,
            }
        }
        _ => return Err(RpcError::not_found("unknown admin method")),
    };
    result.map(|()| json!({"ok": true})).map_err(plugin_error)
}

// Fields drop in order: close the Windows handle before removing the owned stage.
struct Asset {
    file: std::fs::File,
    stage: crate::plugin_store::Stage,
}

impl Read for Asset {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.file.read(buf) }
}

impl std::io::Seek for Asset {
    fn seek(&mut self, pos: std::io::SeekFrom) -> io::Result<u64> { self.file.seek(pos) }
}

async fn receive_asset(
    reader: &mut BufReader<AsyncStream>,
    plugins: &Arc<crate::plugin_host::PluginHost>,
    mut remaining: u64,
) -> Result<Asset, RpcError> {
    let plugins = plugins.clone();
    let (mut asset, path) = tokio::task::spawn_blocking(move || {
        let stage = plugins.store().and_then(|store| store.stage()).map_err(plugin_error)?;
        let dir = stage.package();
        ddg_agents_os::fs::ensure_private_dir(&dir).map_err(internal)?;
        let path = dir.join("upload");
        let file = ddg_agents_os::fs::create_private_file(&path).map_err(internal)?;
        Ok::<_, RpcError>((Asset { file, stage }, path))
    }).await.map_err(internal)??;
    let mut buf = vec![0; 64 * 1024];
    while remaining > 0 {
        let cap = remaining.min(buf.len() as u64) as usize;
        let n = timeout(ASSET_IDLE, reader.read(&mut buf[..cap])).await
            .map_err(|_| RpcError::invalid_params("plugin upload idle timeout"))?
            .map_err(internal)?;
        if n == 0 {
            return Err(RpcError::invalid_params("truncated plugin upload"));
        }
        remaining -= n as u64;
        (asset, buf) = tokio::task::spawn_blocking(move || {
            asset.file.write_all(&buf[..n])?;
            Ok::<_, io::Error>((asset, buf))
        }).await.map_err(internal)?.map_err(internal)?;
    }
    drop(asset.file);
    let file = std::fs::File::open(path).map_err(internal)?;
    Ok(Asset { file, stage: asset.stage })
}

async fn prepare_reload(
    host: &HostService,
    prepared: &ReloadState,
    cloud: &crate::cloud_worker::CloudManager,
    mesh: &Arc<crate::mesh_supervisor::MeshSupervisor>,
) -> Result<serde_json::Value, RpcError> {
    let mut state = prepared.lock().await;
    if state.as_ref().is_some_and(|p| p.deadline > Instant::now()) {
        return Err(draining());
    }
    state.take();
    let deadline = Instant::now() + TIMEOUT;
    let mesh_pause = tokio::time::timeout_at(deadline, mesh.pause()).await
        .map_err(|_| draining())??;
    let cloud_pause = cloud.pause().await?;
    let drain = tokio::time::timeout_at(deadline, host.reload_gate.clone().write_owned())
        .await.map_err(|_| RpcError::new(ErrorKind::Unavailable, "host operations did not drain", None))?;
    classify_for_startup(&host.paths.catalog_file).map_err(|error| {
        if error.get_ref().is_some_and(|cause| cause.is::<LegacyCatalog>()) {
            RpcError::with_code(
                ErrorKind::Conflict,
                "legacy_migration_required",
                error.to_string(),
                None,
            )
        } else {
            internal(error)
        }
    })?;
    host.flush_catalog().map_err(internal)?;
    let deadline = Instant::now() + WATCHDOG;
    *state = Some(Prepared { _drain: drain, _cloud: cloud_pause, _mesh: mesh_pause, deadline });
    let weak = Arc::downgrade(prepared);
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        if let Some(prepared) = weak.upgrade() {
            let mut state = prepared.lock().await;
            if state.as_ref().is_some_and(|p| p.deadline <= Instant::now()) {
                state.take();
            }
        }
    });
    Ok(json!({"ok": true}))
}

pub async fn handle_update(
    host: &HostService,
    update: UpdateRequest,
    prepared: &ReloadState,
    binding: &mut Option<Binding>,
    #[cfg(windows)] admin_clients: &mut tokio::task::JoinSet<Option<UpdateRequest>>,
) -> io::Result<bool> {
    let UpdateRequest { stream, request } = update;
    let stream = Some(stream);
    #[cfg(windows)]
    let mut stream = stream;
    let mut prepared = prepared.lock().await;
    if prepared.as_ref().is_some_and(|p| p.deadline <= Instant::now()) {
        prepared.take();
    }
    let result = if prepared.is_none() {
        Err(RpcError::invalid_params("reload is not prepared"))
    } else {
        let start = FileLock::try_lock_exclusive(&start_lock(&host.paths));
        let result = match &start {
            Ok(_) => execute(
                host,
                request.params["bin_path"].as_str(),
                binding,
                #[cfg(windows)]
                (&mut stream, &request.id, admin_clients),
            ).await,
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        };
        if binding.is_none() && result.is_err() {
            // Even after releasing the socket, keep the old state and restore its listeners.
            *binding = Some(Binding::bind(&host.paths)?);
        }
        if result.is_ok() {
            if let Some(guard) = prepared.as_mut() { guard._mesh.handed_off(); }
            host.clear_tokens();
        } else {
            prepared.take();
        }
        result.map(|()| json!({"ok": true})).map_err(internal)
    };
    let done = result.is_ok();
    // Loss of the coordinator socket cannot undo a committed handoff.
    if let Some(mut stream) = stream {
        reply(&mut stream, request.id, result).await;
    }
    Ok(done)
}

const HELPER_METHODS: &[(&str, &str)] = &[
    ("inspect-readonly", "admin.plugin_inspect_readonly"),
    ("release-install", "admin.plugin_release_install"),
    ("trust-prepare", "admin.plugin_trust_prepare"),
    ("trust-commit", "admin.plugin_trust_commit"),
    ("stage-abort", "admin.plugin_stage_abort"),
    ("reload", "admin.plugin_reload"),
    ("revoke", "admin.plugin_revoke"),
    ("uninstall", "admin.plugin_uninstall"),
];

fn helper_method_allowed(method: &str) -> bool {
    HELPER_METHODS.iter().any(|(_, rpc)| *rpc == method)
}

// Fixed command line; stdin is one NDJSON params object plus the optional exact-length body.
pub fn run_helper(args: &[String]) -> io::Result<()> {
    use std::io::{BufRead, BufReader as SyncReader};
    let error = crate::cli::error;
    let [operation, flag, expected_host_id] = args else {
        return Err(error(RpcError::invalid_params("usage: plugin-admin <operation> --expected-host-id <id>")));
    };
    let method = HELPER_METHODS.iter().find(|(op, _)| op == operation)
        .filter(|_| flag == "--expected-host-id" && !expected_host_id.is_empty())
        .map(|(_, method)| *method)
        .ok_or_else(|| error(RpcError::invalid_params("invalid plugin-admin operation or expected host ID")))?;
    let socket_path = ddg_agents_os::paths::run_dir()?.join(SOCKET_NAME);
    let mut socket = ddg_agents_os::ipc::connect(&socket_path).map_err(|e| {
        if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) {
            error(RpcError::with_code(ErrorKind::Unavailable, "host_not_running", "no running admin daemon", None))
        } else {
            e
        }
    })?;
    socket.set_read_timeout(Some(ASSET_TOTAL + ASSET_IDLE))?;
    socket.set_write_timeout(Some(ASSET_IDLE))?;
    fn send_request(socket: &mut impl Write, req: &Request) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(req)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > HEADER_LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "plugin-admin header too large"));
        }
        socket.write_all(&bytes)
    }
    fn read_response(socket: &mut impl Read, id: u64, limit: u64) -> io::Result<Response> {
        let mut line = String::new();
        SyncReader::new(socket).take(limit).read_line(&mut line)?;
        let response: Response = serde_json::from_str(&line)?;
        if !line.ends_with('\n') || response.id != id
            || response.jsonrpc != ddg_agents_proto::rpc::JSONRPC_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid plugin-admin response"));
        }
        Ok(response)
    }

    let mut input = io::stdin().lock();
    let mut line = String::new();
    (&mut input).take(HEADER_LIMIT).read_line(&mut line)?;
    if !line.ends_with('\n') {
        return Err(error(RpcError::invalid_params("missing or oversized plugin-admin params")));
    }
    let params: serde_json::Value = serde_json::from_str(&line)?;
    let body_size = if method == "admin.plugin_release_install" {
        let p: ddg_agents_proto::plugin::admin::ReleaseInstallParams = serde_json::from_value(params.clone())?;
        if &p.expected_host_id != expected_host_id {
            return Err(error(host_mismatch()));
        }
        if !(1..=ASSET_LIMIT).contains(&p.asset_size)
            || !(p.asset_name.ends_with(".zip") || p.asset_name.ends_with(".tar.gz")) {
            return Err(error(RpcError::invalid_params("invalid plugin asset length or format")));
        }
        p.asset_size
    } else {
        0
    };
    send_request(&mut socket, &Request::new(1, BIND_HELPER, json!({"expected_host_id": expected_host_id})))?;
    let bound = read_response(&mut socket, 1, HEADER_LIMIT)?;
    if let Some(err) = bound.error {
        return Err(error(err));
    }
    if bound.result.as_ref().and_then(|v| v["host_id"].as_str()) != Some(expected_host_id) {
        return Err(error(host_mismatch()));
    }

    send_request(&mut socket, &Request::new(2, method, params))?;
    if body_size != 0 && io::copy(&mut input.take(body_size), &mut socket)? != body_size {
        return Err(error(RpcError::invalid_params("truncated plugin upload")));
    }
    let response = read_response(&mut socket, 2, 4 * 1024 * 1024)?;
    if let Some(err) = response.error {
        return Err(error(err));
    }
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &response.result)?;
    writeln!(out)
}

fn executable(path: Option<&str>) -> io::Result<&Path> {
    let path = path
        .map(Path::new)
        .ok_or_else(|| io::Error::other("missing bin_path"))?;
    let metadata = path.metadata()?;
    #[cfg(unix)]
    let permitted =
        metadata.uid() == unsafe { libc::geteuid() } && metadata.permissions().mode() & 0o111 != 0;
    #[cfg(windows)]
    let permitted = ddg_agents_os::fs::is_current_user_file(path)?;
    let name = format!("ddg-host{}", std::env::consts::EXE_SUFFIX);
    if path.canonicalize()? != path
        || path
            .file_name()
            .is_none_or(|filename| filename != name.as_str())
        || !metadata.is_file()
        || !permitted
    {
        return Err(io::Error::other(
            "bin_path must be a canonical, user-owned ddg-host executable",
        ));
    }
    Ok(path)
}

async fn execute(
    host: &HostService,
    path: Option<&str>,
    binding: &mut Option<Binding>,
    #[cfg(windows)] response: (
        &mut Option<AsyncStream>,
        &serde_json::Value,
        &mut tokio::task::JoinSet<Option<UpdateRequest>>,
    ),
) -> io::Result<()> {
    let path = executable(path)?;
    let snapshot = host.token_snapshot()?;
    #[cfg(unix)]
    let (mut child, mut input, mut output) = {
        let mut cmd = Command::new(path);
        cmd.args(["serve", "--restore-tokens-pipe"])
            .env_remove("DDG_SESSION_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        ddg_agents_os::process::configure_detached(cmd.as_std_mut());
        let mut child = cmd.spawn()?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        (child, input, output)
    };
    #[cfg(windows)]
    let (child, mut input, mut output) = {
        let (child, input, output) =
            ddg_agents_os::process::spawn_handoff(path, &["serve", "--restore-tokens-pipe"])?;
        (
            child,
            tokio::fs::File::from_std(input),
            tokio::fs::File::from_std(output),
        )
    };
    let result = timeout(PIPE_TIMEOUT, async {
        input
            .write_all(&(snapshot.len() as u32).to_be_bytes())
            .await?;
        input.write_all(&snapshot).await?;
        #[cfg(windows)]
        input.flush().await?;
        drop(snapshot);
        let mut phase = Handoff::Loading;
        phase.advance(&expect_marker(&mut output, TOKENS_LOADED).await?)?;
        #[cfg(windows)]
        {
            // FIRST_PIPE_INSTANCE requires all old instances to close. The
            // coordinator verifies the successor PID and health after this ack.
            let mut pipe = response.0.take().expect("admin connection");
            let mut ack =
                serde_json::to_vec(&Response::ok(response.1.clone(), json!({"ok": true})))?;
            ack.push(b'\n');
            pipe.write_all(&ack).await?;
            if pipe.read(&mut [0]).await? != 0 {
                return Err(io::Error::other(
                    "unexpected data after handoff acknowledgement",
                ));
            }
            drop(pipe);
            response.2.abort_all();
            while response.2.join_next().await.is_some() {}
            if let Some(sockets) = binding.as_mut() {
                sockets.closing.send_replace(true);
                while sockets.clients.join_next().await.is_some() {}
            }
        }
        drop(binding.take());
        input.write_all(BIND_NOW.as_bytes()).await?;
        #[cfg(windows)]
        input.flush().await?;
        phase.advance(&expect_marker(&mut output, READY).await?)?;
        Ok(())
    })
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "host reload timed out",
        ))
    });
    if result.is_err() {
        #[cfg(windows)]
        if let Some(sockets) = binding.as_mut() {
            sockets.closing.send_replace(false);
        }
        drop(input);
        #[cfg(unix)]
        child.kill().await?;
        #[cfg(windows)]
        {
            let _ = child.kill();
            tokio::task::spawn_blocking(move || child.wait()).await??;
        }
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
enum Handoff {
    Loading,
    Binding,
    Ready,
}

impl Handoff {
    fn advance(&mut self, marker: &[u8]) -> io::Result<()> {
        *self = match (&*self, marker) {
            (Self::Loading, bytes) if bytes == TOKENS_LOADED.as_bytes() => Self::Binding,
            (Self::Binding, bytes) if bytes == READY.as_bytes() => Self::Ready,
            _ => return Err(io::Error::other("invalid token handoff acknowledgement")),
        };
        Ok(())
    }
}

async fn expect_marker(
    pipe: &mut (impl AsyncReadExt + Unpin),
    marker: &str,
) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; marker.len()];
    pipe.read_exact(&mut bytes).await?;
    Ok(bytes)
}

pub fn read_snapshot(input: &mut impl Read) -> io::Result<TokenStore> {
    #[cfg(windows)]
    if !ddg_agents_os::process::stdio_is_pipe() {
        return Err(io::Error::other("token restore requires anonymous pipes"));
    }
    #[cfg(unix)]
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0
            || (unsafe { stat.assume_init() }.st_mode & libc::S_IFMT) != libc::S_IFIFO
        {
            return Err(io::Error::other("token restore requires anonymous pipes"));
        }
    }
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > MAX_SNAPSHOT {
        return Err(io::Error::other("invalid token snapshot length"));
    }
    let mut bytes = Zeroizing::new(vec![0; size]);
    input.read_exact(&mut bytes)?;
    TokenStore::restore(&bytes)
}

pub fn await_bind(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    output.write_all(TOKENS_LOADED.as_bytes())?;
    output.flush()?;
    let mut marker = [0; BIND_NOW.len()];
    input.read_exact(&mut marker)?;
    if marker != BIND_NOW.as_bytes() {
        return Err(io::Error::other("invalid bind_now marker"));
    }
    Ok(())
}

pub fn ready(output: &mut impl Write) -> io::Result<()> {
    output.write_all(READY.as_bytes())?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_admin_is_never_forwarded_by_plugin_helper() {
        for method in ["cloud.status", "cloud.enroll_begin", "cloud.enroll_complete", "cloud.heartbeat_now", "cloud.local_clear"] {
            assert!(!helper_method_allowed(method));
        }
    }

    #[test]
    fn handoff_cannot_bind_or_commit_out_of_order() {
        let mut phase = Handoff::Loading;
        assert!(phase.advance(READY.as_bytes()).is_err());
        assert_eq!(phase, Handoff::Loading);
        phase.advance(TOKENS_LOADED.as_bytes()).unwrap();
        assert!(phase.advance(b"error\n").is_err());
        assert_eq!(phase, Handoff::Binding);
        let mut output = Vec::new();
        assert!(await_bind(&mut b"wrong___\n".as_slice(), &mut output).is_err());
        assert_eq!(output, TOKENS_LOADED.as_bytes());
        await_bind(&mut BIND_NOW.as_bytes(), &mut output).unwrap();
        phase.advance(READY.as_bytes()).unwrap();
        assert_eq!(phase, Handoff::Ready);
    }
}
