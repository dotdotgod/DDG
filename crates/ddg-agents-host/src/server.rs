//! Unix socket server for `ddg-host` speaking Plain NDJSON → 9B Binary
//! Framed mode, with per-client `terminal.sock` links for zero-parse stream
//! passthrough and native single-controller isolation.

use crate::admin::{self, Binding};
use crate::host_service::HostService;
use crate::hub::{self, Relay};
use crate::paths::{self, Paths};
use crate::term_conn::TermConn;
use crate::resume_policy::proxy_peer;
use ddg_agents_os::ipc::{self, AsyncStream};
use ddg_agents_proto::frame::{
    CONTROL_CHANNEL, Frame, FrameKind, HEADER_LEN, MAX_PAYLOAD, decode_credit, decode_header, encode_frame,
};
use ddg_agents_proto::host::{
    FEATURE_AGENT_RESUME_V1, FEATURE_AGENT_PRESETS_V1, FEATURE_DEFAULT_SIZE_FIT_V1,
    FEATURE_PARENT_CLOSE_CASCADE_V1, FEATURE_PARENT_CLOSE_V1, FEATURE_PLUGINS_V1, FEATURE_ROOM_DELETE_V1, RoomDeleteParams,
    FEATURE_ROOM_ICONS_V1, FEATURE_TAB_CREATE_NAME_V1,
    HostAgentPresetsDetectParams, HostHelloResult,
    MsgRecvParams, PluginActionRunParams, PluginBadgesGetParams, PluginInspectParams,
    PluginInspectResult, PluginListParams, PluginListResult, PluginOverlayCloseParams,
    PluginOverlayPromoteParams, PluginSubscribeParams, RelayAttachResult, RoomCreateParams,
    RoomRenameParams, RoomSetLayoutParams, TabAttachParams, TabAttachResult, TabClaimControlParams,
    TabCloseCascadeParams, TabCloseParams, TabCloseWithChildrenParams, TabCreateParams,
    TabMarkSeenParams, TabMoveParams, TabMsgSendParams,
    TabReleaseControlParams, TabRenameParams, TabRestartParams, TabScreenParams, TabSplitParams,
    TabWriteParams, SessionBindAgentParams, SessionUnbindAgentParams, TabResumeParams,
    ResumeHooksStatusParams, ResumeHooksInstallParams, ResumeHooksUninstallParams,
    TabSetResumeExcludedParams, ResumePolicyGetParams, ResumePolicySetParams,
    RecoverySnapshotParams, RecoveryStartParams, RecoveryCancelParams,
};
use ddg_agents_proto::openrpc::agents_host_openrpc;
use ddg_agents_proto::rpc::{ErrorKind, Request, Response, RpcError};
use ddg_agents_proto::terminal::{
    CloseReason, HelloParams, PROTOCOL_VERSION, PingResult, PtyAttachParams, PtyAttachResult,
    PtyClaimControlParams, PtyClaimControlResult, PtyReleaseControlParams, PtyReleaseControlResult,
    SessionInboxSubscribeParams, SessionInboxSubscribeResult, SessionRecvParams,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, mpsc};

mod attachment_rpc;
mod room_icon_rpc;
use room_icon_rpc::{
    ICON_OUTPUT_SLOTS, IconOutput, is_icon_method, response_id, start_icon_rpc, write_icon_reply,
};

pub struct HostPid(PathBuf);

impl HostPid {
    pub fn write(paths: &Paths) -> io::Result<Self> {
        let path = paths.pid_file();
        paths::write_atomic(&path, format!("{}\n", std::process::id()).as_bytes())?;
        Ok(Self(path))
    }
}

impl Drop for HostPid {
    fn drop(&mut self) {
        paths::remove_if_exists(&self.0);
    }
}

pub fn serve(restoring: bool) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let tokens = if restoring {
        Some(admin::read_snapshot(&mut input)?)
    } else {
        None
    };
    let paths = Paths::from_env()?;
    paths.create_dirs()?;
    #[cfg(windows)]
    if let Ok(_lock) =
        ddg_agents_os::lock::FileLock::try_lock_exclusive(&paths.state_dir.join("update.lock"))
        && let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let _ = ddg_agents_os::replace::gc_stale_tombstones(parent);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        use ddg_agents_os::lock::FileLock;
        let shutdown = ddg_agents_os::process::shutdown_signal()?;
        tokio::pin!(shutdown);
        let startup = if restoring {
            None
        } else {
            let start = match FileLock::try_lock_exclusive(&admin::start_lock(&paths)) {
                Ok(lock) => lock,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            };
            let lock = match FileLock::try_lock_exclusive(&paths.lock_file) {
                Ok(lock) => lock,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            };
            Some((start, lock))
        };
        let host = HostService::start(paths.clone(), Relay::from_env()?, tokens).await?;
        let mut binding = if let Some((_start, lock)) = startup {
            Some(Binding::with_lock(&paths, lock)?)
        } else {
            let mut output = io::stdout().lock();
            admin::await_bind(&mut input, &mut output)?;
            let binding = Binding::bind(&paths)?;
            host.start_attachments();
            admin::ready(&mut output)?;
            drop(output);
            if let Err(e) = host.flush_startup_catalog() {
                eprintln!("ddg-host: could not flush restored catalog: {e}");
            }
            Some(binding)
        };
        if !restoring {
            host.start_attachments();
        }
        drop(input);
        let plugins = host.plugins.clone();
        let weak = Arc::downgrade(&host);
        tokio::spawn(async move {
            // Keep startup mutations inside the handoff's drain boundary.
            let Some(host) = weak.upgrade() else { return };
            let _startup = host.reload_gate.read().await;
            plugins.load_dir(&paths.plugins_dir, weak).await;
        });
        Relay::start(&host);
        let prepared = admin::ReloadState::default();
        let mut admin_clients = tokio::task::JoinSet::new();
        loop {
            let sockets = binding.as_ref().expect("host binding");
            tokio::select! {
                accepted = sockets.public.accept() => {
                    let (stream, _) = accepted?;
                    let h = host.clone();
                    #[cfg(unix)]
                    tokio::spawn(async move {
                        let _ = handle_client(h, stream).await;
                    });
                    #[cfg(windows)]
                    {
                        let sockets = binding.as_mut().unwrap();
                        let closing = sockets.closing.subscribe();
                        sockets.clients.spawn(async move { let _ = handle_client(h, stream, closing).await; });
                        while sockets.clients.try_join_next().is_some() {}
                    }
                }
                accepted = sockets.admin.accept() => {
                    let (stream, _) = accepted?;
                    if admin_clients.len() < 8 {
                        admin_clients.spawn(admin::handle(host.clone(), stream, prepared.clone()));
                    }
                }
                completed = admin_clients.join_next(), if !admin_clients.is_empty() => {
                    if let Some(Ok(Some(update))) = completed
                        // Only the actual handoff needs exclusive ownership of listeners.
                        && admin::handle_update(&host, update, &prepared, &mut binding,
                            #[cfg(windows)]
                            &mut admin_clients,
                        ).await?
                    {
                        break;
                    }
                }
                _ = &mut shutdown => break,
                _ = host.stop.notified() => break,
            }
        }
        Ok(())
    })
}

struct ClientSession {
    conn_id: u64,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    next_channel: AtomicU32,
    closed: AtomicBool,
    token_seen: AtomicBool,
    operator_revoked: Notify,
    relay_seen: AtomicBool,
    icon_relay_revoked: Notify,
    attachment_rpc: Arc<tokio::sync::Semaphore>,
    plugin_channel: Mutex<Option<(u32, mpsc::Sender<u32>)>>,
    peer: Option<ipc::PeerCred>,
    /// Per-client connection to `ddg-terminal-server` so single-controller leases
    /// natively isolate every client connection!
    term: tokio::sync::Mutex<Option<Arc<TermConn>>>,
    /// Client channel → terminal-server channel for zero-parse passthrough.
    passthrough: Mutex<HashMap<u32, (Arc<TermConn>, u32)>>,
}

impl ClientSession {
    fn new(conn_id: u64, out_tx: mpsc::UnboundedSender<Vec<u8>>) -> Self {
        Self {
            conn_id,
            out_tx,
            next_channel: AtomicU32::new(1),
            closed: AtomicBool::new(false),
            token_seen: AtomicBool::new(false),
            operator_revoked: Notify::new(),
            relay_seen: AtomicBool::new(false),
            icon_relay_revoked: Notify::new(),
            attachment_rpc: Arc::new(tokio::sync::Semaphore::new(1)),
            plugin_channel: Mutex::new(None),
            peer: None,
            term: tokio::sync::Mutex::new(None),
            passthrough: Mutex::new(HashMap::new()),
        }
    }

    fn alloc_channel(&self) -> u32 {
        self.next_channel.fetch_add(1, Ordering::Relaxed)
    }

    fn parse_request(&self, host: &HostService, raw: &[u8]) -> serde_json::Result<Request> {
        let request: Request = serde_json::from_slice(raw)?;
        if request.params.get("session_token").is_some()
            && !self.token_seen.swap(true, Ordering::AcqRel)
        {
            self.operator_revoked.notify_waiters();
            host.attachments.invalidate_operator(self.conn_id);
            self.plugin_channel.lock().unwrap_or_else(|p| p.into_inner()).take();
            host.relay.detach(self.conn_id, None);
        }
        Ok(request)
    }

    async fn ensure_term(&self, host: &HostService) -> Result<Arc<TermConn>, RpcError> {
        let mut guard = self.term.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "client disconnected",
                None,
            ));
        }
        let control = host.term()?;
        if let Some(conn) = guard.as_ref()
            && conn.is_alive()
            && conn.hello.server_id == control.hello.server_id
            && conn.hello.boot_generation == control.hello.boot_generation
        {
            host.register_client_term_link(self.conn_id, conn.hello.conn_id);
            return Ok(conn.clone());
        }
        let conn = TermConn::connect(&host.paths, &format!("host-client-{}", self.conn_id))
            .await
            .map_err(|e| RpcError::new(ErrorKind::Unavailable, e.to_string(), None))?;
        if conn.hello.server_id != host.host_id
            || conn.hello.boot_generation != host.term()?.hello.boot_generation
        {
            return Err(RpcError::new(
                ErrorKind::Unavailable,
                "terminal generation changed",
                None,
            ));
        }
        host.register_client_term_link(self.conn_id, conn.hello.conn_id);
        if let Some(previous) = guard.replace(conn.clone()) {
            previous.close();
            host.attachments.invalidate_operator(self.conn_id);
        }
        Ok(conn)
    }
}

async fn handle_client(
    host: Arc<HostService>,
    stream: AsyncStream,
    #[cfg(windows)] mut closing: tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    let peer = ipc::peer_credentials(&stream).ok();
    let (read_half, mut write_half) = ipc::split(stream);
    let mut reader = BufReader::new(read_half);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut session = ClientSession::new(host.next_conn_id(), out_tx);
    session.peer = peer;
    let session = Arc::new(session);
    let mut line = Vec::new();

    // Phase 1: Plain NDJSON JSON-RPC 2.0 until `hello { framed: true }`.
    let negotiate = async {
        loop {
            if !read_plain_line(&mut reader, &mut line).await? {
                return Ok(false);
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let request = session.parse_request(&host, &line);
            let (resp, upgrade, after_reply) = dispatch_rpc(&host, &session, request, false).await;
            let out = format!("{}\n", serde_json::to_string(&resp).expect("serializable"));
            write_half.write_all(out.as_bytes()).await?;
            if let Some(go) = after_reply {
                let _ = go.send(());
            }
            if upgrade {
                return Ok::<_, io::Error>(true);
            }
        }
    };
    #[cfg(unix)]
    let upgraded = negotiate.await;
    #[cfg(windows)]
    let upgraded = tokio::select! {
        result = negotiate => result,
        _ = closing.wait_for(|close| *close) => Ok(false),
    };
    if !matches!(upgraded, Ok(true)) {
        if let Some(term) = session.term.lock().await.take() {
            term.close();
        }
        return upgraded.map(|_| ());
    }
    drop(line);

    // Phase 2: 9-byte binary framed mode.
    host.register_client(session.conn_id, session.out_tx.clone());
    if let Some(term) = session.term.lock().await.as_ref() {
        host.register_client_term_link(session.conn_id, term.hello.conn_id);
    }
    let (icon_tx, mut icon_rx) = mpsc::channel(ICON_OUTPUT_SLOTS);
    let icon_output_failed = Arc::new(Notify::new());
    let (attachment_tx, mut attachment_rx) = mpsc::channel(2);
    let writer = async {
        loop {
            tokio::select! {
                Some(frame) = out_rx.recv() => write_half.write_all(&frame).await?,
                Some(reply) = icon_rx.recv() => write_icon_reply(&session, &mut write_half, reply).await?,
                Some(reply) = attachment_rx.recv() => attachment_rpc::write_reply(&host, &session, &mut write_half, reply).await?,
                else => return Ok(()),
            }
        }
    };
    #[cfg(unix)]
    let closing = std::future::pending::<()>();
    #[cfg(windows)]
    let closing = async { let _ = closing.wait_for(|close| *close).await; };
    let read_res = tokio::select! {
        res = read_framed(&host, &session, &mut reader, &icon_tx, &attachment_tx, &icon_output_failed) => res,
        res = writer => res,
        _ = icon_output_failed.notified() => Ok(()),
        _ = closing => Ok(()),
    };
    drop(icon_rx);

    session.closed.store(true, Ordering::Release);
    session.plugin_channel.lock().unwrap_or_else(|p| p.into_inner()).take();
    session.operator_revoked.notify_waiters();
    host.attachments.invalidate_operator(session.conn_id);
    host.relay.detach(session.conn_id, None);
    host.disconnect_conn(session.conn_id);
    // Close the client link even if an in-flight receive is holding a reference to it.
    session
        .passthrough
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    if let Some(term) = session.term.lock().await.take() {
        term.close();
    }
    read_res
}

async fn read_plain_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> io::Result<bool> {
    line.clear();
    // Stop before accepting more than a framed request could carry, even
    // without a newline. Do not parse or dispatch a truncated request.
    let read = reader.take(MAX_PAYLOAD as u64 + 1).read_until(b'\n', line).await?;
    if read > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "plain RPC too large"));
    }
    Ok(read != 0)
}

async fn read_framed(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    reader: &mut BufReader<ipc::ReadHalf>,
    icon_tx: &mpsc::Sender<IconOutput>,
    attachment_tx: &mpsc::Sender<attachment_rpc::Reply>,
    icon_output_failed: &Arc<Notify>,
) -> io::Result<()> {
    let mut header = [0u8; HEADER_LEN];
    loop {
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let (channel, kind, len) = decode_header(&header).map_err(io::Error::other)?;
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload).await?;

        if channel == CONTROL_CHANNEL && kind == FrameKind::Data {
            let request = session.parse_request(host, &payload);
            let request = match request {
                Ok(req) if is_icon_method(&req.method) => {
                    start_icon_rpc(host, session, req, len, icon_tx, icon_output_failed);
                    continue;
                }
                Ok(req) if attachment_rpc::is_method(&req.method) => {
                    attachment_rpc::start(host, session, req, len, attachment_tx, icon_output_failed);
                    continue;
                }
                request => request,
            };
            let h = host.clone();
            let s = session.clone();
            tokio::spawn(async move {
                let (resp, _, after_reply) = dispatch_rpc(&h, &s, request, true).await;
                if let Ok(bytes) = serde_json::to_vec(&resp)
                    && let Ok(frame) = encode_frame(CONTROL_CHANNEL, FrameKind::Data, &bytes)
                    && s.out_tx.send(frame).is_ok()
                    && let Some(go) = after_reply
                {
                    let _ = go.send(());
                }
            });
            continue;
        }

        {
            let mut plugin = session.plugin_channel.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((ch, tx)) = plugin.as_ref()
                && *ch == channel
            {
                match kind {
                    FrameKind::Close => { plugin.take(); }
                    FrameKind::Credit => {
                        if let Ok(bytes) = decode_credit(&payload) {
                            let _ = tx.try_send(bytes);
                        }
                    }
                    _ => {} // Plugin snapshots are server-to-client only.
                }
                continue;
            }
        }
        let Some(Frame { payload, .. }) = host.relay.feed(
            session.conn_id,
            Frame {
                channel,
                kind,
                payload,
            },
        ) else {
            continue;
        };
        // Zero-parse 9B passthrough for attached PTY channels!
        let upstream = {
            let mut links = session
                .passthrough
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if kind == FrameKind::Close {
                links.remove(&channel)
            } else {
                links.get(&channel).cloned()
            }
        };
        if let Some((term, term_ch)) = upstream {
            let _ = term.send_frame(term_ch, kind, &payload);
            if kind == FrameKind::Close {
                term.detach_stream(term_ch);
            }
        } else if kind == FrameKind::Close {
            host.detach_sub_channel(session.conn_id, channel);
        }
    }
}

fn parse_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    let value = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(value).map_err(|e| RpcError::invalid_params(e.to_string()))
}

async fn dispatch_rpc(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    request: serde_json::Result<Request>,
    is_framed: bool,
) -> (Response, bool, Option<tokio::sync::oneshot::Sender<()>>) {
    let req = match request {
        Ok(r) => r,
        Err(_) => {
            return (
                Response::err(Value::Null, RpcError::invalid_params("invalid RPC request")),
                false,
                None,
            );
        }
    };
    let id = if is_icon_method(&req.method) {
        response_id(&req.id)
    } else {
        req.id.clone()
    };
    let Ok(_op) = host.reload_gate.try_read() else {
        return (Response::err(id, admin::draining()), false, None);
    };
    let mut upgrade = false;
    let mut after_reply = None;

    let result: Result<Value, RpcError> = match req.method.as_str() {
        "hello" => match parse_params::<HelloParams>(req.params) {
            Ok(params) if params.protocol_version != PROTOCOL_VERSION => Err(RpcError::with_code(
                ErrorKind::InvalidParams,
                ddg_agents_proto::rpc::error_code::PROTOCOL_INCOMPATIBLE,
                format!("unsupported protocol_version {}, expected {}", params.protocol_version, PROTOCOL_VERSION),
                Some(json!({"remote_protocol": PROTOCOL_VERSION, "remote_version": env!("CARGO_PKG_VERSION")}).to_string()),
            )),
            Ok(p) => {
                upgrade = p.framed && !is_framed;
                let term = host.term().ok();
                let active_pty_count = match &term {
                    Some(term) => term.call::<ddg_agents_proto::terminal::PtyListResult>("pty.list", json!({})).await.ok().map(|r| r.ptys.len() as u32),
                    None => None,
                };
                let state_dir = host.paths.state_dir.clone();
                let rollback_version = tokio::task::spawn_blocking(move || crate::daemon_swap::rollback_version(&state_dir)).await.ok().flatten();
                let mut features = vec![
                    "credit_v1".into(),
                    "single_control_v1".into(),
                    "passthrough_v1".into(),
                    "agent_activity_v1".into(),
                    FEATURE_AGENT_PRESETS_V1.into(),
                    FEATURE_AGENT_RESUME_V1.into(),
                    FEATURE_PARENT_CLOSE_V1.into(),
                    FEATURE_PARENT_CLOSE_CASCADE_V1.into(),
                    FEATURE_ROOM_DELETE_V1.into(),
                    FEATURE_TAB_CREATE_NAME_V1.into(),
                    FEATURE_PLUGINS_V1.into(),
                    FEATURE_ROOM_ICONS_V1.into(),
                ];
                if term
                    .as_ref()
                    .is_some_and(|term| term.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1))
                {
                    features.push(FEATURE_DEFAULT_SIZE_FIT_V1.into());
                }
                if (p.framed || is_framed) && attachment_rpc::available(host, session).await {
                    features.push(ddg_agents_proto::host::FEATURE_SESSION_ATTACHMENTS_V1.into());
                }
                Ok(json!(HostHelloResult {
                    protocol_version: PROTOCOL_VERSION,
                    host_id: host.host_id.clone(),
                    boot_generation: host.boot_generation(),
                    conn_id: session.conn_id,
                    features,
                    app_version: Some(env!("CARGO_PKG_VERSION").into()),
                    platform: Some(crate::daemon_swap::platform()),
                    terminal_server_version: term.as_ref().and_then(|term| term.hello.app_version.clone()),
                    holder_protocol_version: term.as_ref().and_then(|term| term.hello.holder_protocol_version),
                    active_pty_count,
                    rollback_version,
                }))
            }
            Err(e) => Err(e),
        },
        "ping" => match host.term() {
            Ok(term) => term
                .call::<PingResult>("ping", json!({}))
                .await
                .map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "rpc.discover" => {
            let mut doc = agents_host_openrpc();
            if let Some(methods) = doc["methods"].as_array_mut() {
                methods.extend(host.plugins.discover_methods());
            }
            Ok(doc)
        }
        "host.agent_presets_detect" => {
            let revoked = session.operator_revoked.notified();
            let denied = || RpcError::permission_denied("preset detection requires an operator connection");
            if session.token_seen.load(Ordering::Acquire) || session.closed.load(Ordering::Acquire) {
                Err(denied())
            } else {
                match serde_json::from_value::<HostAgentPresetsDetectParams>(req.params) {
                    Ok(_) => tokio::select! {
                        biased;
                        _ = revoked => Err(denied()),
                        result = host.detect_agent_presets() => {
                            if session.token_seen.load(Ordering::Acquire) {
                                Err(denied())
                            } else {
                                Ok(json!(result))
                            }
                        }
                    },
                    Err(e) => Err(RpcError::invalid_params(e.to_string())),
                }
            }
        }
        "host.catalog_subscribe" => {
            if !is_framed {
                Err(RpcError::invalid_params(
                    "host.catalog_subscribe requires framed mode",
                ))
            } else {
                let ch = session.alloc_channel();
                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let (go_tx, go_rx) = tokio::sync::oneshot::channel();
                after_reply = Some(go_tx);
                let out_tx = session.out_tx.clone();
                tokio::spawn(async move {
                    if go_rx.await.is_err() {
                        return;
                    }
                    while let Some(bytes) = ev_rx.recv().await {
                        if let Ok(frame) = encode_frame(ch, FrameKind::Data, &bytes)
                            && out_tx.send(frame).is_err()
                        {
                            break;
                        }
                    }
                });
                Ok(json!(host.catalog_subscribe(session.conn_id, ch, ev_tx)))
            }
        }
        "host.plugin_subscribe" => {
            match handle_plugin_subscribe(host, session, req.params, is_framed).await {
                Ok((result, go)) => {
                    after_reply = Some(go);
                    Ok(result)
                }
                Err(err) => Err(err),
            }
        }
        method if attachment_rpc::is_method(method) => {
            attachment_rpc::plain_rejection(host, session)
        }
        "host.room_update" | "host.room_icon_get" => {
            Err(RpcError::invalid_params("room icon RPCs require framed mode"))
        }
        "host.room_create" => match parse_params::<RoomCreateParams>(req.params) {
            Ok(p) => host.room_create(p).await.map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.room_rename" => match parse_params::<RoomRenameParams>(req.params) {
            Ok(p) => host.room_rename(p).map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_rename" => {
            if session.token_seen.load(Ordering::Acquire) || session.closed.load(Ordering::Acquire) {
                Err(RpcError::permission_denied("tab rename requires an operator connection"))
            } else {
                parse_params::<TabRenameParams>(req.params)
                    .and_then(|p| host.tab_rename(p).map(|r| json!(r)))
            }
        }
        "host.room_set_layout" => parse_params::<RoomSetLayoutParams>(req.params)
            .and_then(|p| host.room_set_layout(p).map(|r| json!(r))),
        "host.tab_split" => match parse_params::<TabSplitParams>(req.params) {
            Ok(p) => {
                let scoped = host.lookup_tab_any(&p.anchor_tab_id)
                    .is_ok_and(|tab| tab.worktree_scope.is_some());
                if scoped && let Err(error) = authorize_worktree_operator(host, session).await {
                    Err(error)
                } else {
                    host.tab_split(p).await.map(|r| json!(r))
                }
            }
            Err(e) => Err(e),
        },
        "host.tab_create" => match parse_params::<TabCreateParams>(req.params) {
            Ok(p) if p.worktree_scope.is_some() => {
                match authorize_worktree_operator(host, session).await {
                    Ok(()) => host.tab_create(p).await.map(|r| json!(r)),
                    Err(error) => Err(error),
                }
            }
            Ok(p) if p.name.is_some()
                && (session.token_seen.load(Ordering::Acquire)
                    || session.closed.load(Ordering::Acquire)) =>
            {
                Err(RpcError::permission_denied("tab create with name requires an operator connection"))
            }
            Ok(p) => host.tab_create(p).await.map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_screen" => match parse_params::<TabScreenParams>(req.params) {
            Ok(p) => host.tab_screen(p).await.map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_write" => match parse_params::<TabWriteParams>(req.params) {
            Ok(p) => host.tab_write(p).await.map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_msg_send" => match parse_params::<TabMsgSendParams>(req.params) {
            Ok(p) => host.tab_msg_send(p).await.map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_move" => parse_params::<TabMoveParams>(req.params)
            .and_then(|p| host.tab_move(p).map(|r| json!(r))),
        "host.tab_mark_seen" => parse_params::<TabMarkSeenParams>(req.params)
            .and_then(|p| host.tab_mark_seen(p).map(|r| json!(r))),
        "host.tab_close" => match parse_params::<TabCloseParams>(req.params) {
            Ok(p) => host
                .tab_close_with_visibility(p, false)
                .await
                .map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.tab_close_with_children" | "host.tab_close_cascade" | "host.room_delete" => {
            if req.params.get("session_token").is_some()
                || session.token_seen.load(Ordering::Acquire)
                || session.relay_seen.load(Ordering::Acquire)
                || session.closed.load(Ordering::Acquire)
                || is_plugin_peer(host, session)
            {
                Err(RpcError::permission_denied(format!(
                    "{} requires an operator connection", req.method.trim_start_matches("host.")
                )))
            } else if req.method == "host.room_delete" {
                match parse_params::<RoomDeleteParams>(req.params) {
                    Ok(params) => host.room_delete(params).await.map(|result| json!(result)),
                    Err(error) => Err(error),
                }
            } else if req.method == "host.tab_close_cascade" {
                match parse_params::<TabCloseCascadeParams>(req.params) {
                    Ok(params) => host.tab_close_cascade(params).await.map(|result| json!(result)),
                    Err(error) => Err(error),
                }
            } else {
                match parse_params::<TabCloseWithChildrenParams>(req.params) {
                    Ok(params) => host.tab_close_with_children(params).await.map(|result| json!(result)),
                    Err(error) => Err(error),
                }
            }
        }
        "host.tab_restart" => match parse_params::<TabRestartParams>(req.params) {
            Ok(p) => host
                .tab_restart_with_visibility(p, false)
                .await
                .map(|r| json!(r)),
            Err(e) => Err(e),
        },
        "host.session_bind_agent" | "host.session_unbind_agent" => {
            if session.relay_seen.load(Ordering::Acquire) || is_plugin_peer(host, session) {
                Err(RpcError::permission_denied("agent binding requires a local session connection"))
            } else if !req.params["session_token"].is_string() {
                Err(RpcError::token_invalid("session token required"))
            } else if req.method == "host.session_bind_agent" {
                parse_resume_params::<SessionBindAgentParams>(req.params)
                    .and_then(|p| host.bind_agent(p).map(|r| json!(r)))
            } else {
                parse_resume_params::<SessionUnbindAgentParams>(req.params)
                    .and_then(|p| host.unbind_agent(p).map(|r| json!(r)))
            }
        }
        "host.tab_resume" | "host.tab_set_resume_excluded" | "host.resume_policy_get"
        | "host.resume_policy_set" | "host.recovery_snapshot" | "host.recovery_start"
        | "host.recovery_cancel" | "host.resume_hooks_status" | "host.resume_hooks_install"
        | "host.resume_hooks_uninstall" => dispatch_resume_operator(host, session, &req.method, req.params, is_framed).await,
        "host.tab_attach" => {
            if !is_framed {
                Err(RpcError::invalid_params(
                    "host.tab_attach requires framed mode",
                ))
            } else {
                match handle_tab_attach(host, session, req.params).await {
                    Ok((val, go_tx)) => {
                        after_reply = Some(go_tx);
                        Ok(val)
                    }
                    Err(e) => Err(e),
                }
            }
        }
        "host.tab_claim_control" => handle_tab_claim_control(host, session, req.params).await,
        "host.tab_release_control" => handle_tab_release_control(host, session, req.params).await,
        "host.msg_recv" => handle_msg_recv(host, session, req.params).await,
        "host.msg_subscribe" => {
            match handle_msg_subscribe(host, session, req.params, is_framed).await {
                Ok((val, go)) => {
                    after_reply = Some(go);
                    Ok(val)
                }
                Err(e) => Err(e),
            }
        }
        "host.relay_attach" => {
            let channel = session.alloc_channel();
            match host.relay.attach(
                session.conn_id,
                channel,
                session.out_tx.clone(),
                is_framed,
                || {
                    session.closed.load(Ordering::Acquire)
                        || session.token_seen.load(Ordering::Acquire)
                },
            ) {
                Ok(wire) => {
                    session.relay_seen.store(true, Ordering::Release);
                    session.icon_relay_revoked.notify_waiters();
                    session.operator_revoked.notify_waiters();
                    host.attachments.invalidate_operator(session.conn_id);
                    let (go, ready) = tokio::sync::oneshot::channel();
                    after_reply = Some(go);
                    tokio::spawn(wire.run(host.clone(), session.conn_id, ready));
                    Ok(json!(RelayAttachResult { channel }))
                }
                Err(error) => Err(error),
            }
        }
        method if crate::host_service::worktrees::operator_method(method) => {
            match authorize_worktree_operator(host, session).await {
                Ok(()) => host.worktree_rpc(method, req.params).await,
                Err(error) => Err(error),
            }
        }
        method if hub::allowed(method) || crate::host_service::worktrees::bridge_method(method).is_some() => {
            if (crate::host_service::worktrees::bridge_method(method).is_some()
                || (method == "host.session_create" && !req.params["worktree_scope"].is_null()))
                && is_plugin_peer(host, session)
            {
                Err(RpcError::permission_denied("plugins cannot use session worktree methods"))
            } else {
                host.session_rpc(method, req.params).await
            }
        },
        method if method.starts_with("ext.") || matches!(method,
            "host.plugin_list" | "host.plugin_inspect" | "host.plugin_badges_get"
            | "host.plugin_action_run" | "host.plugin_overlay_close" | "host.plugin_overlay_promote") =>
            dispatch_plugin(host, session, method, req.params).await,
        other => Err(RpcError::new(
            ErrorKind::NotFound,
            format!("unknown method {other:?}"),
            None,
        )),
    };

    let resp = match result {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::err(id, e),
    };
    (resp, upgrade, after_reply)
}

// Serde's diagnostic can include the caller's raw field names or values.
fn parse_resume_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    if !params.is_object() {
        return Err(RpcError::invalid_params("invalid resume parameters"));
    }
    serde_json::from_value(params).map_err(|_| RpcError::invalid_params("invalid resume parameters"))
}

async fn dispatch_resume_operator(
    host: &Arc<HostService>, session: &Arc<ClientSession>, method: &str, params: Value,
    framed: bool,
) -> Result<Value, RpcError> {
    let peer_host = Arc::downgrade(host);
    let peer_session = Arc::downgrade(session);
    let operator = move || peer_host.upgrade().zip(peer_session.upgrade()).is_some_and(|(host, session)| {
        plugin_operator(&session) && !session.relay_seen.load(Ordering::Acquire)
            && session.peer.is_some_and(|p| ipc::peer_is_current_user(&p)
                && p.pid.is_some_and(|pid| !host.plugins.owns_pid(pid)))
    });
    let denied = || RpcError::permission_denied("resume requires an operator connection");
    if params.get("session_token").is_some() || !operator() || is_plugin_peer(host, session) {
        return Err(denied());
    }
    authorize_plugin_operator(host, session).await.map_err(|_| denied())?;
    if !operator() { return Err(denied()); }
    match method {
        "host.tab_resume" => {
            let p = parse_resume_params::<TabResumeParams>(params)?;
            if p.trigger != ddg_agents_proto::host::ResumeTrigger::Manual && !framed { return Err(denied()); }
            host.resume_one(p, proxy_peer(session.peer), &operator, None).await.map(|r| json!(r))
        }
        "host.tab_set_resume_excluded" => host.set_resume_excluded(parse_resume_params::<TabSetResumeExcludedParams>(params)?)
            .map(|r| json!(r)),
        "host.resume_policy_get" => {
            let _: ResumePolicyGetParams = parse_resume_params(params)?;
            Ok(json!(host.resume_policy()))
        }
        "host.resume_policy_set" => {
            let params = parse_resume_params::<ResumePolicySetParams>(params)?;
            let host = host.clone();
            let session = session.clone();
            tokio::task::spawn_blocking(move || {
                let _guard = crate::resume_hooks::OPERATIONS.lock().unwrap();
                if !plugin_operator(&session) || session.relay_seen.load(Ordering::Acquire) {
                    return Err(denied());
                }
                host.set_resume_policy(params).map(|r| json!(r))
            }).await.map_err(|_| RpcError::new(ErrorKind::Internal, "resume policy operation failed", None))?
        }
        "host.resume_hooks_status" | "host.resume_hooks_install" | "host.resume_hooks_uninstall" => {
            let host = host.clone();
            let session = session.clone();
            let method = method.to_owned();
            tokio::task::spawn_blocking(move || {
                let _guard = crate::resume_hooks::OPERATIONS.lock().unwrap();
                if !plugin_operator(&session) || session.relay_seen.load(Ordering::Acquire)
                    || is_plugin_peer(&host, &session)
                {
                    return Err(denied());
                }
                match method.as_str() {
                    "host.resume_hooks_status" => {
                        let _: ResumeHooksStatusParams = parse_resume_params(params)?;
                        Ok(json!(host.resume_hooks_status()))
                    }
                    "host.resume_hooks_install" => host.resume_hooks_install(parse_resume_params::<ResumeHooksInstallParams>(params)?)
                        .map(|r| json!(r)),
                    _ => host.resume_hooks_uninstall(parse_resume_params::<ResumeHooksUninstallParams>(params)?)
                        .map(|r| json!(r)),
                }
            }).await.map_err(|_| RpcError::new(ErrorKind::Internal, "resume hook operation failed", None))?
        }
        "host.recovery_snapshot" => {
            let _: RecoverySnapshotParams = parse_resume_params(params)?;
            Ok(json!(host.recovery_snapshot()))
        }
        "host.recovery_start" => {
            if !framed { return Err(denied()); }
            host.recovery_start(parse_resume_params::<RecoveryStartParams>(params)?, proxy_peer(session.peer), operator)
                .map(|r| json!(r))
        }
        "host.recovery_cancel" => host.recovery_cancel(parse_resume_params::<RecoveryCancelParams>(params)?)
            .map(|r| json!(r)),
        _ => unreachable!(),
    }
}

async fn dispatch_plugin(
    host: &HostService, session: &ClientSession, method: &str, params: Value,
) -> Result<Value, RpcError> {
    authorize_plugin_operator(host, session).await?;
    let result = match method {
        "host.plugin_list" => {
            parse_params::<PluginListParams>(params)?;
            let plugins = host.plugins.inventory(&host.paths.plugins_dir)
                .map_err(admin::plugin_error)?;
            Ok(json!(PluginListResult { plugins }))
        }
        "host.plugin_inspect" => {
            let p = parse_params::<PluginInspectParams>(params)?;
            let plugin = host.plugins.inspect_readonly(&host.paths.plugins_dir, &host.host_id, &p.name)
                .map_err(admin::plugin_error)?.plugin
                .ok_or_else(|| RpcError::not_found("plugin not found"))?;
            Ok(json!(PluginInspectResult { plugin }))
        }
        "host.plugin_badges_get" => {
            parse_params::<PluginBadgesGetParams>(params)?;
            Ok(json!(host.plugin_badges_get()))
        }
        "host.plugin_action_run" => host.plugins.action_run(host, parse_params::<PluginActionRunParams>(params)?, || plugin_operator(session))
            .await.map(|r| json!(r)),
        "host.plugin_overlay_close" => host.plugin_overlay_close(parse_params::<PluginOverlayCloseParams>(params)?)
            .await.map(|r| json!(r)),
        "host.plugin_overlay_promote" => host.plugin_overlay_promote(parse_params::<PluginOverlayPromoteParams>(params)?)
            .map(|r| json!(r)),
        // A submitted v1 request must keep its in-flight slot until it finishes,
        // even if this client loses operator eligibility before the reply.
        _ => host.plugins.call_ext(method, params).await,
    };
    if plugin_operator(session) { result } else { Err(plugin_operator_denied()) }
}

fn is_plugin_peer(host: &HostService, session: &ClientSession) -> bool {
    session.peer.and_then(|peer| peer.pid).is_some_and(|pid| host.is_plugin_pid(pid))
}

async fn authorize_worktree_operator(host: &HostService, session: &ClientSession) -> Result<(), RpcError> {
    // Check Core's live PTYs as well, including spawns not yet published in the catalog.
    authorize_plugin_operator(host, session).await.map_err(|_| {
        RpcError::permission_denied("worktree operator method requires an operator connection")
    })
}

fn plugin_operator(session: &ClientSession) -> bool {
    !session.token_seen.load(Ordering::Acquire) && !session.closed.load(Ordering::Acquire)
}

fn plugin_operator_denied() -> RpcError {
    RpcError::permission_denied("plugin operations require a local operator connection")
}

async fn authorize_plugin_operator(host: &HostService, session: &ClientSession) -> Result<(), RpcError> {
    if !plugin_operator(session) {
        return Err(plugin_operator_denied());
    }
    admin::authorize_peer(host, session.peer).await?;
    if !plugin_operator(session) {
        return Err(plugin_operator_denied());
    }
    Ok(())
}

async fn handle_plugin_subscribe(
    host: &HostService,
    session: &Arc<ClientSession>,
    params: Value,
    is_framed: bool,
) -> Result<(Value, tokio::sync::oneshot::Sender<()>), RpcError> {
    authorize_plugin_operator(host, session).await?;
    if !is_framed {
        return Err(RpcError::invalid_params("host.plugin_subscribe requires framed mode"));
    }
    parse_params::<PluginSubscribeParams>(params)?;
    let (tx, mut credits) = mpsc::channel(1);
    let channel = session.alloc_channel();
    {
        let mut plugin = session.plugin_channel.lock().unwrap_or_else(|p| p.into_inner());
        if !plugin_operator(session) {
            return Err(plugin_operator_denied());
        }
        if plugin.is_some() {
            return Err(RpcError::new(ErrorKind::Conflict, "plugin stream already attached", None));
        }
        *plugin = Some((channel, tx));
    }
    let (snapshot, mut updates) = host.plugin_subscribe(channel);
    let session = Arc::downgrade(session);
    let (go, ready) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if ready.await.is_ok() {
            'stream: loop {
                let changed = tokio::select! {
                    changed = updates.changed() => changed.is_ok(),
                    credit = credits.recv() => {
                        if credit.is_none() { break; }
                        continue;
                    }
                };
                if !changed { break; }
                let Some(snapshot) = updates.borrow_and_update().clone() else { continue };
                let Ok(bytes) = serde_json::to_vec(&*snapshot) else { break };
                let Ok(frame) = encode_frame(channel, FrameKind::Data, &bytes) else { break };
                {
                    let Some(session) = session.upgrade() else { return };
                    let stream = session.plugin_channel.lock().unwrap_or_else(|p| p.into_inner());
                    if stream.as_ref().is_none_or(|(ch, _)| *ch != channel) || !plugin_operator(&session)
                        || session.out_tx.send(frame).is_err()
                    {
                        break;
                    }
                }
                // One complete snapshot in flight; latest state coalesces while the client is slow.
                loop {
                    match credits.recv().await {
                        Some(n) if n as usize == bytes.len() => break,
                        Some(_) => continue,
                        None => break 'stream,
                    }
                }
            }
        }
        if let Some(session) = session.upgrade() {
            let mut stream = session.plugin_channel.lock().unwrap_or_else(|p| p.into_inner());
            let registered = stream.as_ref().is_some_and(|(ch, _)| *ch == channel);
            if registered {
                stream.take();
            }
            if (registered || session.token_seen.load(Ordering::Acquire))
                && let Ok(frame) = encode_frame(channel, FrameKind::Close, &[])
            {
                let _ = session.out_tx.send(frame);
            }
        }
    });
    Ok((json!(snapshot), go))
}

async fn handle_tab_attach(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    params: Value,
) -> Result<(Value, tokio::sync::oneshot::Sender<()>), RpcError> {
    let p: TabAttachParams = parse_params(params)?;
    let term = session.ensure_term(host).await?;
    let tab = host.lookup_tab_any(&p.tab_id)?;
    let pty_id = tab
        .pty_id
        .ok_or_else(|| RpcError::session_not_running("tab is not running"))?;
    let client_ch = session.alloc_channel();

    let (sink_tx, sink_rx) = mpsc::unbounded_channel::<Frame>();
    let attached: PtyAttachResult = term
        .call_into_stream(
            "pty.attach",
            json!(PtyAttachParams {
                pty_id,
                want_control: p.want_control,
                cols: p.cols,
                rows: p.rows,
                history_lines: p.history_lines,
                fit_initial_readonly: !p.want_control
                    && p.fit_initial_readonly
                    && term.supports_feature(FEATURE_DEFAULT_SIZE_FIT_V1),
            }),
            sink_tx,
        )
        .await?;
    let go_tx = forward_stream(session, (term, attached.channel), client_ch, sink_rx);
    Ok((
        json!(TabAttachResult {
            channel: client_ch,
            run_generation: tab.run_generation,
            mode: attached.mode,
            control_epoch: attached.control_epoch,
            cols: attached.cols,
            rows: attached.rows,
            runtime: tab.runtime,
        }),
        go_tx,
    ))
}

fn authenticate_inbox(host: &HostService, params: &Value) -> Result<(), RpcError> {
    host.authenticate_local(params)?;
    if params
        .get("host_id")
        .is_some_and(|id| !id.is_null() && id != &host.host_id && id != "local")
    {
        return Err(RpcError::invalid_params(
            "inbox methods only address the local host",
        ));
    }
    Ok(())
}

async fn handle_msg_recv(
    host: &HostService,
    session: &ClientSession,
    params: Value,
) -> Result<Value, RpcError> {
    authenticate_inbox(host, &params)?;
    let term = session.ensure_term(host).await?;
    let caller = host.authenticate_local(&params)?;
    let p: MsgRecvParams = parse_params(params)?;
    term.call_value(
        "session.recv",
        json!(SessionRecvParams {
            session_id: caller.session_id,
            max_messages: p.max_messages,
            wait_ms: p.wait_ms,
        }),
    )
    .await
}

async fn handle_msg_subscribe(
    host: &HostService,
    session: &Arc<ClientSession>,
    params: Value,
    is_framed: bool,
) -> Result<(Value, tokio::sync::oneshot::Sender<()>), RpcError> {
    authenticate_inbox(host, &params)?;
    if !is_framed {
        return Err(RpcError::invalid_params(
            "host.msg_subscribe requires framed mode",
        ));
    }
    let term = session.ensure_term(host).await?;
    let caller = host.authenticate_local(&params)?;
    let (tx, rx) = mpsc::unbounded_channel();
    let upstream: SessionInboxSubscribeResult = term
        .call_into_stream(
            "session.inbox_subscribe",
            json!(SessionInboxSubscribeParams {
                session_id: caller.session_id
            }),
            tx,
        )
        .await?;
    let channel = session.alloc_channel();
    let go = forward_stream(session, (term, upstream.channel), channel, rx);
    Ok((json!(SessionInboxSubscribeResult { channel }), go))
}

fn forward_stream(
    session: &Arc<ClientSession>,
    upstream: (Arc<TermConn>, u32),
    channel: u32,
    mut rx: mpsc::UnboundedReceiver<Frame>,
) -> tokio::sync::oneshot::Sender<()> {
    session
        .passthrough
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(channel, upstream);
    let session = Arc::downgrade(session);
    let (go, ready) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = ready.await;
        while let Some(frame) = rx.recv().await {
            let Some(client) = session.upgrade() else {
                return;
            };
            if let Ok(bytes) = encode_frame(channel, frame.kind, &frame.payload) {
                let _ = client.out_tx.send(bytes);
            }
            if frame.kind == FrameKind::Close {
                client
                    .passthrough
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&channel);
                return;
            }
        }
        if let Some(client) = session.upgrade()
            && client
                .passthrough
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&channel)
                .is_some()
            && let Ok(bytes) = encode_frame(
                channel,
                FrameKind::Close,
                &serde_json::to_vec(&CloseReason::ServerStopped).expect("serializable"),
            )
        {
            let _ = client.out_tx.send(bytes);
        }
    });
    go
}

async fn handle_tab_claim_control(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: TabClaimControlParams = parse_params(params)?;
    let term = session.ensure_term(host).await?;
    let pty_id = host
        .lookup_tab_any(&p.tab_id)?
        .pty_id
        .ok_or_else(|| RpcError::session_not_running("tab is not running"))?;
    let res: PtyClaimControlResult = term
        .call(
            "pty.claim_control",
            json!(PtyClaimControlParams {
                pty_id,
                force: p.force,
            }),
        )
        .await?;
    Ok(json!(res))
}

async fn handle_tab_release_control(
    host: &Arc<HostService>,
    session: &Arc<ClientSession>,
    params: Value,
) -> Result<Value, RpcError> {
    let p: TabReleaseControlParams = parse_params(params)?;
    let term = session.ensure_term(host).await?;
    let pty_id = host
        .lookup_tab_any(&p.tab_id)?
        .pty_id
        .ok_or_else(|| RpcError::session_not_running("tab is not running"))?;
    let res: PtyReleaseControlResult = term
        .call(
            "pty.release_control",
            json!(PtyReleaseControlParams { pty_id }),
        )
        .await?;
    Ok(json!(res))
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn ut_host_01_operator_advertises_and_probes_fixed_presets() {
    use crate::host_service::tests::{Fixture, fixture_catalog};

    let mut f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let call = |method: &str, params| {
        dispatch_rpc(&host, &client, Ok(Request::new(1, method, params)), true)
    };

    let (hello, _) = tokio::join!(
        call(
            "hello",
            json!(HelloParams {
                protocol_version: PROTOCOL_VERSION,
                framed: true,
                client_id: None,
            })
        ),
        async {
            let req = f.expect("pty.list").await;
            f.reply(req, json!({"ptys": []})).await;
        },
    );
    let hello: HostHelloResult = serde_json::from_value(hello.0.result.unwrap()).unwrap();
    assert!(
        hello
            .features
            .iter()
            .any(|feature| feature == "agent_presets_v1")
    );

    let method = "host.agent_presets_detect";
    let (reply, _) = tokio::join!(call(method, json!({})), async {
        let req = f.expect("pty.probe_bins").await;
        assert_eq!(req.params, json!({}));
        f.reply(
            req,
            json!({"items": [
                {"bin": "agy", "status": "found"},
                {"bin": "pi", "status": "not_found"},
                {"bin": "claude", "status": "unknown"},
                {"bin": "codex", "status": "found"},
                {"bin": "/not/a/preset", "status": "found"},
            ]}),
        )
        .await;
    });
    let expected = json!({"items": [
        {"id": "pi", "status": "not_found"},
        {"id": "antigravity", "status": "found"},
        {"id": "codex", "status": "found"},
        {"id": "opencode", "status": "unknown"},
        {"id": "claude-code", "status": "unknown"},
    ]});
    assert_eq!(reply.0.result.unwrap(), expected);

    let (old, _) = tokio::join!(call(method, json!({})), async {
        let req = f.expect("pty.probe_bins").await;
        f.respond(Response::err(req.id, RpcError::not_found("unknown method")))
            .await;
    });
    let mut unknown = expected;
    for item in unknown["items"].as_array_mut().unwrap() {
        item["status"] = json!("unknown");
    }
    assert_eq!(old.0.result.unwrap(), unknown);
    host.term().unwrap().close();
    assert_eq!(call(method, json!({})).await.0.result.unwrap(), unknown);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn readonly_fit_omits_new_fields_for_legacy_terminal_server() {
    use crate::host_service::tests::{Fixture, fixture_catalog};

    let catalog = fixture_catalog();
    let child = catalog.rooms[1].tabs[0].id.clone();
    let mut f = Fixture::new(catalog).await;
    let host = f.host.clone();
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    *client.term.lock().await = Some(host.term().unwrap());
    let call = |method: &str, params| {
        dispatch_rpc(&host, &client, Ok(Request::new(1, method, params)), true)
    };
    let (hello, _) = tokio::join!(
        call("hello", json!({"protocol_version": PROTOCOL_VERSION})),
        async {
            let req = f.expect("pty.list").await;
            f.reply(req, json!({"ptys": []})).await;
        },
    );
    let hello: HostHelloResult = serde_json::from_value(hello.0.result.unwrap()).unwrap();
    assert!(!hello.features.iter().any(|f| f == FEATURE_DEFAULT_SIZE_FIT_V1));

    let (created, _) = tokio::join!(
        call("host.tab_create", json!({"cols": 80, "rows": 24, "default_size": true})),
        async {
            let req = f.expect("pty.spawn").await;
            assert!(req.params.get("default_size").is_none());
            f.reply(req, json!({"pty_id": 23, "pid": 123})).await;
        },
    );
    assert!(created.0.result.is_some());

    let (attached, _) = tokio::join!(
        call("host.tab_attach", json!({
            "tab_id": child, "want_control": false, "fit_initial_readonly": true,
            "cols": 124, "rows": 38,
        })),
        async {
            let req = f.expect("pty.attach").await;
            assert!(req.params.get("fit_initial_readonly").is_none());
            f.reply(req, json!({
                "channel": 1, "mode": "readonly", "control_epoch": 0, "cols": 80, "rows": 24,
            })).await;
        },
    );
    assert!(attached.0.result.is_some());
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn ut_host_02_operator_requires_empty_object_and_never_allows_token_connections() {
    use crate::host_service::tests::{Fixture, fixture_catalog};

    let f = Fixture::new(fixture_catalog()).await;
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let check = |raw: &[u8]| {
        let req = client.parse_request(&f.host, raw);
        dispatch_rpc(&f.host, &client, req, true)
    };
    let method = "host.agent_presets_detect";
    for params in [json!({"bins": ["pi"]}), json!([]), Value::Null] {
        let request = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
        assert_eq!(
            check(&request).await.0.error.unwrap().data.kind,
            ErrorKind::InvalidParams
        );
    }
    let omitted = br#"{"jsonrpc":"2.0","id":1,"method":"host.agent_presets_detect"}"#;
    assert_eq!(
        check(omitted).await.0.error.unwrap().data.kind,
        ErrorKind::InvalidParams
    );

    for params in [
        json!({"session_token": "sent-on-this-connection"}),
        json!({}),
    ] {
        let request = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
        assert_eq!(
            check(&request).await.0.error.unwrap().data.kind,
            ErrorKind::PermissionDenied
        );
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn ut_host_02_token_seen_cancels_an_inflight_detection() {
    use crate::host_service::tests::{Fixture, fixture_catalog};
    use std::time::Duration;

    let mut f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let detect = || {
        dispatch_rpc(
            &host,
            &client,
            Ok(Request::new(1, "host.agent_presets_detect", json!({}))),
            true,
        )
    };
    let (denied, _) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(detect(), async {
            f.expect("pty.probe_bins").await;
            client.parse_request(&host, br#"{"jsonrpc":"2.0","id":2,"method":"host.session_list","params":{"session_token":"seen"}}"#).unwrap();
        })
    }).await.unwrap();
    assert_eq!(
        denied.0.error.unwrap().data.kind,
        ErrorKind::PermissionDenied
    );

    // Another operator can use the slot immediately, before the old Core request times out.
    let other = Arc::new(ClientSession::new(2, mpsc::unbounded_channel().0));
    let (reply, _) = tokio::join!(
        dispatch_rpc(
            &host,
            &other,
            Ok(Request::new(3, "host.agent_presets_detect", json!({}))),
            true
        ),
        async {
            let req = f.expect("pty.probe_bins").await;
            f.reply(req, json!({"items": [{"bin": "pi", "status": "found"}]}))
                .await;
        }
    );
    assert_eq!(reply.0.result.unwrap()["items"][0]["status"], "found");
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn tab_rename_dispatch_is_operator_only() {
    use crate::host_service::tests::{Fixture, fixture_catalog};

    let catalog = fixture_catalog();
    let tab_id = catalog.rooms[0].tabs[0].id.clone();
    let f = Fixture::new(catalog).await;
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let send = |method: &str, params| {
        let raw = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
        let req = client.parse_request(&f.host, &raw);
        dispatch_rpc(&f.host, &client, req, true)
    };
    assert_eq!(
        send("host.tab_rename", json!({"tab_id": tab_id, "name": "alias"}))
            .await.0.result.unwrap()["tab"]["name"],
        "alias"
    );
    let response = send("host.session_call", json!({
        "method": "host.tab_rename", "params": {"tab_id": tab_id, "name": "forbidden"},
        "session_token": "token",
    })).await.0;
    assert!(response.error.is_some());
    let response = send("host.tab_rename", json!({"tab_id": tab_id, "name": "forbidden"})).await.0;
    assert_eq!(response.error.unwrap().data.kind, ErrorKind::PermissionDenied);
    assert_eq!(f.host.lookup_tab_any(&tab_id).unwrap().name.as_deref(), Some("alias"));
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn parent_close_dispatch_requires_an_operator_even_on_cache_hit() {
    for (method, field) in [("host.tab_close_with_children", "children"), ("host.tab_close_cascade", "descendants"), ("host.room_delete", "descendants")] {
        check_close_dispatch_requires_operator(method, field).await;
    }
}

#[cfg(all(test, unix))]
async fn check_close_dispatch_requires_operator(method: &'static str, field: &str) {
    use crate::host_service::tests::{Fixture, fixture_catalog};
    use ddg_agents_proto::plugin::PluginTabOrigin;

    let mut catalog = fixture_catalog();
    let tab_id = catalog.rooms[0].tabs[0].id.clone();
    catalog.rooms[1].tabs[0].plugin_origin = Some(PluginTabOrigin::ReverseRpc {
        plugin_name: "test".into(),
        source_digest: "a".repeat(64),
    });
    let room_id = catalog.rooms[0].id.clone();
    let mut f = Fixture::new(catalog).await;
    let args = if method == "host.room_delete" {
        json!({"host_id": "test", "room_id": room_id, "expected_tab_ids": [tab_id], "request_id": "close"})
    } else {
        json!({"host_id": "test", "parent": {"tab_id": tab_id, "run_generation": 1}, "request_id": "close"})
    };
    let operator = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let host = f.host.clone();
    let request = Request::new(1, method, args.clone());
    let close =
        tokio::spawn(async move { dispatch_rpc(&host, &operator, Ok(request), true).await.0 });
    let kill = f.expect("pty.kill").await;
    assert_eq!(kill.params["pty_id"], 10);
    f.reply(kill, json!({})).await;
    assert_eq!(
        close.await.unwrap().result.unwrap(),
        if method == "host.room_delete" {
            json!({"room_id": room_id, "deleted": true, "closed_tab_ids": [tab_id], "failed_tabs": [], "descendants": []})
        } else {
            json!({"removed_room": true, (field): []})
        }
    );

    for mode in ["token parameter", "token seen", "relay", "closed", "plugin"] {
        let mut session = ClientSession::new(2, mpsc::unbounded_channel().0);
        let mut params = args.clone();
        match mode {
            "token parameter" => params["session_token"] = Value::Null,
            "token seen" => session.token_seen.store(true, Ordering::Release),
            "relay" => session.relay_seen.store(true, Ordering::Release),
            "closed" => session.closed.store(true, Ordering::Release),
            "plugin" => {
                session.peer = Some(ipc::PeerCred {
                    uid: 0,
                    pid: Some(111),
                })
            }
            _ => unreachable!(),
        }
        let error = dispatch_rpc(
            &f.host,
            &Arc::new(session),
            Ok(Request::new(2, method, params)),
            true,
        )
        .await
        .0
        .error
        .unwrap();
        assert_eq!(error.data.kind, ErrorKind::PermissionDenied, "{mode}");
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn named_tab_create_requires_an_operator_even_on_cache_hit() {
    use crate::host_service::tests::{Fixture, fixture_catalog};
    use std::time::Duration;

    let mut f = Fixture::new(fixture_catalog()).await;
    let host = f.host.clone();
    let client = Arc::new(ClientSession::new(1, mpsc::unbounded_channel().0));
    let send = |method: &str, params| {
        let raw = serde_json::to_vec(&Request::new(1, method, params)).unwrap();
        let req = client.parse_request(&host, &raw);
        dispatch_rpc(&host, &client, req, true)
    };
    let (hello, _) = tokio::join!(
        send("hello", json!({"protocol_version": PROTOCOL_VERSION})),
        async {
            let req = f.expect("pty.list").await;
            f.reply(req, json!({"ptys": []})).await;
        }
    );
    let hello: HostHelloResult = serde_json::from_value(hello.0.result.unwrap()).unwrap();
    assert!(hello.features.iter().any(|feature| feature == FEATURE_TAB_CREATE_NAME_V1));
    assert!(!hello.features.iter().any(|feature| feature == FEATURE_DEFAULT_SIZE_FIT_V1));

    let alias = "한".repeat(80);
    let params = json!({
        "room_id": "rm_00000000000000000000000001", "cols": 80, "rows": 24,
        "request_id": "named", "name": format!("\u{202e}\n{alias}overflow"),
    });
    let (created, _) = tokio::join!(
        send("host.tab_create", params.clone()),
        async {
            let req = f.expect("pty.spawn").await;
            f.reply(req, json!({"pty_id": 21, "pid": 121})).await;
        }
    );
    let created = created.0.result.unwrap();
    assert_eq!(created["tab"]["name"], alias);
    let mut modified = params.clone();
    modified["name"] = json!("   ");
    let replay = tokio::time::timeout(Duration::from_secs(1), send("host.tab_create", modified.clone()))
        .await.unwrap().0;
    assert_eq!(replay.result.unwrap(), created);

    let invalid = send("host.session_list", json!({"session_token":"invalid-test-token"})).await.0;
    assert_eq!(invalid.error.unwrap().data.code.as_deref(), Some("token_invalid"));
    let denied = send("host.tab_create", modified.clone()).await.0;
    assert_eq!(denied.error.unwrap().data.kind, ErrorKind::PermissionDenied);

    let closed = Arc::new(ClientSession::new(2, mpsc::unbounded_channel().0));
    closed.closed.store(true, Ordering::Release);
    let denied = dispatch_rpc(&host, &closed, Ok(Request::new(1, "host.tab_create", modified)), true).await.0;
    assert_eq!(denied.error.unwrap().data.kind, ErrorKind::PermissionDenied);

    let (unnamed, _) = tokio::join!(
        send("host.tab_create", json!({"background":true,"cols":80,"rows":24,"name":null})),
        async {
            let req = f.expect("pty.spawn").await;
            f.reply(req, json!({"pty_id": 22, "pid": 122})).await;
        }
    );
    assert!(unnamed.0.result.unwrap()["tab"].get("name").is_none());
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn activity_and_seen_wait_for_catalog_subscription_reply() {
    use crate::host_service::tests::{Fixture, fixture_catalog};
    use ddg_agents_proto::rpc::Notification;
    use ddg_agents_proto::terminal::PtyEvent;

    let catalog = fixture_catalog();
    let parent = catalog.rooms[0].tabs[0].id.clone();
    let child = catalog.rooms[1].tabs[0].id.clone();
    let f = Fixture::new(catalog).await;
    let (tx, mut outgoing) = mpsc::unbounded_channel();
    let client = Arc::new(ClientSession::new(1, tx));
    let call = |method: &str, params| {
        dispatch_rpc(&f.host, &client, Ok(Request::new(1, method, params)), true)
    };
    let (reply, _, after_reply) = call("host.catalog_subscribe", json!({})).await;
    let snapshot = reply.result.as_ref().unwrap();
    let channel = snapshot["channel"].as_u64().unwrap() as u32;
    let before = snapshot["activities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["tab_id"] == child)
        .unwrap();
    assert_eq!(before["activity_seq"], 0);
    f.event(PtyEvent::ExternalInput {
        session_id: child.clone(),
        pty_id: 11,
        run_generation: 1,
        byte_len: 1,
        from_session_id: parent,
        from_host_id: "test".into(),
        is_remote: false,
    })
    .await;
    let (seen, _, _) = call(
        "host.tab_mark_seen",
        json!({"tab_id":child,"run_generation":1,"seen_seq":1}),
    )
    .await;
    assert_eq!(seen.result.unwrap()["seen_seq"], 1);
    tokio::task::yield_now().await;
    assert!(outgoing.try_recv().is_err());
    client
        .out_tx
        .send(
            encode_frame(
                CONTROL_CHANNEL,
                FrameKind::Data,
                &serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
    after_reply.unwrap().send(()).unwrap();
    for (ch, method, expected_seen) in [
        (CONTROL_CHANNEL, "", 0),
        (channel, "host.tab_activity_changed", 0),
        (channel, "host.tab_seen_changed", 1),
    ] {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        let (channel, kind, _) = decode_header(frame[..HEADER_LEN].try_into().unwrap()).unwrap();
        assert_eq!((channel, kind), (ch, FrameKind::Data));
        if ch != CONTROL_CHANNEL {
            let note: Notification = serde_json::from_slice(&frame[HEADER_LEN..]).unwrap();
            assert_eq!(note.method, method);
            assert_eq!(note.params["tab_id"], child);
            assert_eq!(note.params["activity_seq"], 1);
            assert_eq!(note.params["seen_seq"], expected_seen);
        }
    }
}
