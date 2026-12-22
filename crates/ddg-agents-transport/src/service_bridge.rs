//! Browser-only bridge for explicitly approved TCP services.

use std::{
    collections::HashSet,
    env, io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::client::BrowserParent;
use crate::quic_service::{ApprovalLease, Service, ServiceTarget, approval_lost};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::{broadcast, mpsc, oneshot, watch},
    task::JoinSet,
    time::timeout,
};

mod pool;

const MAX_HANDSHAKE: usize = 256;
const MAX_CLIENTS: usize = 16;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

fn valid_id(id: &str) -> bool {
    let Some(uuid) = id.strip_prefix("svc_") else {
        return false;
    };
    uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, ch)| match i {
            8 | 13 | 18 | 23 => ch == b'-',
            14 => ch == b'4',
            19 => matches!(ch, b'8' | b'9' | b'a' | b'b'),
            _ => ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch),
        })
}

/// Validate an ordered selection against the current TCP service catalog.
pub fn validate_services(catalog: &[Service], ids: &[&str]) -> io::Result<Vec<Service>> {
    let mut seen_ids = HashSet::new();
    let mut ports = HashSet::new();
    ids.iter()
        .map(|&id| {
            if !valid_id(id) || !seen_ids.insert(id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected distinct svc_ UUIDv4 service IDs",
                ));
            }
            let mut matches = catalog.iter().filter(|s| s.service_id == id);
            let service = matches
                .next()
                .filter(|s| s.protocol == "tcp" && s.port != 0)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("no current TCP service with ID {id}"),
                    )
                })?;
            if matches.next().is_some() || !ports.insert(service.port) {
                return Err(io::Error::other("ambiguous service ID or TCP port"));
            }
            Ok(service.clone())
        })
        .collect()
}

fn bridge_token() -> io::Result<String> {
    #[cfg(unix)]
    {
        let mut bytes = [0; 32];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes)?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }
    #[cfg(not(unix))]
    Err(io::ErrorKind::Unsupported.into())
}

const BROWSER_DIR: &str = "ddg-plugin-browser";
const REMOTE_ENTRY: &str = "service-browser.mjs";
const LOCAL_ENTRY: &str = "local-browser.mjs";
const HOST_ENTRY: &str = "host-browser.mjs";
pub mod cef;
pub mod live;
// The complete set of shipped browser entries and relative imports.
const REMOTE_MODULES: &[&str] = &[
    LOCAL_ENTRY,
    "policy.mjs",
    "proxy.mjs",
    "runtime.mjs",
    "service-sdk.mjs",
    "embedded.mjs",
    HOST_ENTRY,
];

/// Resolve the installed browser. No current-directory, PATH or environment lookup.
pub fn resolve_bundled_browser() -> io::Result<(PathBuf, PathBuf)> {
    resolve_for_exe(&env::current_exe()?.canonicalize()?)
}

fn resolve_for_exe(exe: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let dir = exe.parent().ok_or(io::ErrorKind::NotFound)?;
    #[cfg(target_os = "macos")]
    if dir.ends_with("Contents/MacOS")
        && let Some(contents) = dir.parent()
        && contents
            .parent()
            .and_then(Path::extension)
            .is_some_and(|ext| ext == "app")
    {
        return resolve_bundle(&contents.join("Resources").join(BROWSER_DIR));
    }
    resolve_bundle(&dir.join(BROWSER_DIR))
}

fn resolve_bundle(expected: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let root = expected.canonicalize()?;
    if root != expected || !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "browser bundle directory escaped its install location",
        ));
    }
    let node = bundled_file(&root, "node")?;
    let entry = bundled_file(&root, REMOTE_ENTRY)?;
    for module in REMOTE_MODULES {
        bundled_file(&root, module)?;
    }
    for file in std::fs::read_dir(&root)? {
        let name = file?.file_name();
        if name != "node" && name != REMOTE_ENTRY && !REMOTE_MODULES.iter().any(|&module| name == module) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected Browser bundle entry"));
        }
    }
    Ok((node, entry))
}

fn bundled_file(root: &Path, name: &str) -> io::Result<PathBuf> {
    let expected = root.join(name);
    let file = expected.canonicalize()?;
    // Node resolves symlinks before loading relative imports; require the exact installed file.
    if file != expected || !file.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("invalid bundled browser file: {name}"),
        ));
    }
    Ok(file)
}

// Host view installs a latest-only mailbox so hide/resize cannot be lost behind input.
type HostViewRequests = Arc<Mutex<Option<watch::Sender<Arc<[u8]>>>>>;

/// A launch has its own bounded queue and a snapshot of its actual bridge access.
#[derive(Clone)]
pub struct BrowserControl {
    commands: mpsc::Sender<BrowserCommand>,
    view: mpsc::Sender<ViewControl>,
    pointer_authority: watch::Sender<Vec<u8>>,
    pointer_events: broadcast::Sender<BrowserPointerEvent>,
    pub state: watch::Receiver<BrowserState>,
    pub frames: watch::Receiver<BrowserFrameUpdate>,
    frame_slot: watch::Sender<BrowserFrameUpdate>,
    host_view_requests: HostViewRequests,
}

pub struct BrowserCommands {
    commands: mpsc::Receiver<BrowserCommand>,
    view: mpsc::Receiver<ViewControl>,
    pointer_authority: watch::Receiver<Vec<u8>>,
    pointer_events: broadcast::Sender<BrowserPointerEvent>,
    state: watch::Sender<BrowserState>,
    frames: watch::Sender<BrowserFrameUpdate>,
    host_view_requests: HostViewRequests,
}

#[derive(Clone, Default)]
pub struct BrowserFrameUpdate {
    pub invalidations: u64,
    pub frame: Option<Arc<BrowserFrame>>,
}

pub fn browser_control() -> (BrowserControl, BrowserCommands) {
    let (send, commands) = mpsc::channel(1);
    let (send_view, view) = mpsc::channel(16);
    let (set_pointer_authority, pointer_authority) = watch::channel(Vec::new());
    let (pointer_events, _) = broadcast::channel(16);
    let (frames, receive_frames) = watch::channel(BrowserFrameUpdate::default());
    let (publish, state) = watch::channel(BrowserState::default());
    let host_view_requests = HostViewRequests::default();
    (
        BrowserControl {
            commands: send,
            view: send_view,
            pointer_authority: set_pointer_authority,
            pointer_events: pointer_events.clone(),
            state,
            frames: receive_frames,
            frame_slot: frames.clone(),
            host_view_requests: host_view_requests.clone(),
        },
        BrowserCommands {
            commands,
            view,
            pointer_authority,
            pointer_events,
            state: publish,
            frames,
            host_view_requests,
        },
    )
}

impl BrowserControl {
    pub fn release_frame(&self, consumed: &Arc<BrowserFrame>) {
        self.frame_slot.send_if_modified(|update| {
            if update.frame.as_ref().is_some_and(|latest| Arc::ptr_eq(latest, consumed)) {
                update.frame = None;
            }
            false
        });
    }

    pub fn pointer_events(&self) -> broadcast::Receiver<BrowserPointerEvent> {
        self.pointer_events.subscribe()
    }

    pub fn view(&self, op: BrowserViewOp<'_>) -> io::Result<()> {
        // Revocation must bypass the bounded input queue, including a full queue.
        if matches!(op, BrowserViewOp::AgentGrant { .. } | BrowserViewOp::AgentStop) {
            return self.pointer_authority.send(encode_view(op)?)
                .map_err(|_| io::Error::other("Browser has closed"));
        }
        if matches!(op, BrowserViewOp::Stream { .. } | BrowserViewOp::Unstream)
            && let Some(host) = &*self.host_view_requests.lock().unwrap()
        {
            return host.send(encode_view(op)?.into())
                .map_err(|_| io::Error::other("Browser has closed"));
        }
        let expiry = matches!(op, BrowserViewOp::AgentRequest { .. })
            .then(|| tokio::time::Instant::now() + Duration::from_secs(1));
        self.view.try_send(ViewControl { bytes: encode_view(op)?, expiry }).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => io::Error::new(io::ErrorKind::WouldBlock, "Browser input is busy"),
            mpsc::error::TrySendError::Closed(_) => io::Error::other("Browser has closed"),
        })
    }

    /// The caller must explicitly approve this exact service in a trusted UI.
    pub fn approve(&self, service: Service) -> io::Result<()> {
        self.send(BrowserCommand::Approve(service))
    }

    pub fn revoke(&self, id: String) -> io::Result<()> {
        self.send(BrowserCommand::Revoke(id))
    }

    fn send(&self, command: BrowserCommand) -> io::Result<()> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    io::Error::other("Browser is busy; try again")
                }
                mpsc::error::TrySendError::Closed(_) => io::Error::other("Browser has closed"),
            })
    }
}

enum BrowserCommand {
    Approve(Service),
    Revoke(String),
}

#[derive(Default)]
pub struct BrowserState {
    pub ready: bool,
    pub grants: Vec<BrowserGrant>,
    pub pending: Option<Service>,
    pub error: Option<String>,
}

impl BrowserState {
    pub fn has_used(&self, service: &Service) -> bool {
        self.grants.iter().any(|grant| {
            grant.service.service_id == service.service_id || grant.service.port == service.port
        })
    }
}

pub struct BrowserGrant {
    pub service: Service,
    lease: ApprovalLease,
    pub revoking: bool,
}

impl BrowserGrant {
    pub fn active(&self) -> bool {
        !self.revoking && self.lease.has_changed().is_ok() && !*self.lease.borrow()
    }
}

/// Run one browser. The caller must obtain explicit consent before passing a fresh
/// remote consumer and must not retain any clones. Send or drop stop to shut down.
/// With no target, launch the local sibling with no bridge or approval leases.
pub async fn run_browser(
    target: Option<ServiceTarget>,
    services: Vec<Service>,
    node: PathBuf,
    entry: PathBuf,
    stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    let (_, commands) = browser_control();
    run_browser_controlled(target, services, node, entry, stop, commands).await
}

/// Native-only: the parent binding cannot be paired with a caller-specified executable.
pub async fn run_bundled_browser(
    target: Option<ServiceTarget>,
    services: Vec<Service>,
    stop: oneshot::Receiver<()>,
    control: BrowserCommands,
    parent: Option<BrowserParent>,
) -> io::Result<()> {
    let (node, entry) = resolve_bundled_browser().map_err(|error| {
        io::Error::new(error.kind(), format!("Bundled Browser unavailable: {error}"))
    })?;
    launch_browser(target, services, node, entry, stop, control, parent, true).await
}

/// Like run_browser, with per-launch commands but no Native parent authority.
pub async fn run_browser_controlled(
    target: Option<ServiceTarget>,
    services: Vec<Service>,
    node: PathBuf,
    entry: PathBuf,
    stop: oneshot::Receiver<()>,
    control: BrowserCommands,
) -> io::Result<()> {
    launch_browser(target, services, node, entry, stop, control, None, false).await
}

async fn launch_browser(
    mut target: Option<ServiceTarget>,
    services: Vec<Service>,
    node: PathBuf,
    entry: PathBuf,
    mut stop: oneshot::Receiver<()>,
    mut control: BrowserCommands,
    parent: Option<BrowserParent>,
    embedded: bool,
) -> io::Result<()> {
    let (entry, remote) = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        setup = async {
            let Some(target) = &target else {
                if !services.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "local browser takes no services"));
                }
                let root = entry.parent().ok_or(io::ErrorKind::InvalidInput)?;
                return Ok((if embedded { entry } else { bundled_file(root, LOCAL_ENTRY)? }, None));
            };
            let first = services.first().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "remote browser requires a service"))?;
            let ids: Vec<_> = services.iter().map(|s| s.service_id.as_str()).collect();
            validate_services(&services, &ids)?;
            let mut grants = Vec::with_capacity(services.len());
            for service in &services {
                let lease = target.approve_lease(&service.service_id).await.map_err(io::Error::other)?;
                grants.push(BrowserGrant { service: service.clone(), lease, revoking: false });
            }
            let token = bridge_token()?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let mut frame = serde_json::to_vec(&json!({
                "bridgePort": listener.local_addr()?.port(), "token": token,
                "services": services, "url": format!("http://127.0.0.1:{}/", first.port),
            }))?;
            frame.push(b'\n');
            control.state.send_modify(|state| state.grants = grants);
            Ok::<_, io::Error>((entry, Some((listener, token, frame))))
        } => setup?,
    };

    let (mut input, output, mut child, closed) = if embedded {
        let opened = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            opened = pool::open(&node, &entry,
                remote.as_ref().map(|(_, _, frame)| frame.as_slice())) => opened?,
        };
        (ProcessInput::Pooled(opened.0), Some(opened.1), None, Some(opened.2))
    } else {
        let mut child = browser_command(&node, &entry).spawn()?;
        let stdin = child.stdin.take().expect("piped browser stdin");
        (ProcessInput::Standalone(stdin), None, Some(child), None)
    };
    let frames = control.frames.clone();
    let pointer_events = control.pointer_events.clone();
    let mut clients = JoinSet::new();
    let mut approvals = JoinSet::new();
    let mut revocations = JoinSet::new();
    let result = tokio::select! {
        biased;
        _ = &mut stop => Ok(()),
        result = async {
            let relay = async {
                let event_relay = async {
                    if let Some(output) = output {
                        relay_browser(output, &frames, &pointer_events, parent.is_some(), target.is_none()).await?;
                    }
                    // C/E or shared loss, not bare event-channel EOF, decides the result.
                    std::future::pending::<io::Result<()>>().await
                };
                let controls = async {
                    if let (Some(target), Some((listener, token, frame))) = (&target, remote) {
                        if !embedded {
                            input.send_line(&frame, None).await?;
                        }
                        let state = control.state.subscribe();
                        control.state.send_modify(|state| state.ready = true);
                        tokio::try_join!(
                            serve_bridge(listener, &token, &state, target, &mut clients),
                            control_browser(&mut input, &mut control, &mut approvals, &mut revocations,
                                |service| approve_companion(target.clone(), service),
                                |id| revoke_service(target.clone(), id), embedded),
                        ).map(|_| ())
                    } else {
                        loop {
                            tokio::select! {
                                biased;
                                Ok(()) = control.pointer_authority.changed(), if embedded => {
                                    let frame = control.pointer_authority.borrow_and_update().clone();
                                    input.send_line(&frame, None).await?;
                                }
                                Some(frame) = control.view.recv(), if embedded => {
                                    frame.write(&mut input).await?;
                                }
                                else => std::future::pending::<()>().await,
                            }
                        }
                    }
                };
                tokio::try_join!(event_relay, controls).map(|_| ())
            };
            let status = async {
                if let Some(child) = &mut child {
                    browser_status(child.wait().await?)
                } else {
                    closed.expect("pool lane result").await.map_err(|_| io::Error::other("Bundled Browser pool disconnected. Reopen Browser."))?
                }
            };
            tokio::pin!(status);
            tokio::select! {
                biased;
                result = &mut status => result,
                result = relay => match result {
                    // A failed control send may see the pipe close before the supervisor reports why.
                    Err(error) if error.get_ref().is_some_and(|cause| cause.is::<pool::LaneEnded>()) => status.await,
                    result => result,
                },
            }
        } => result,
    };
    control.commands.close();
    control.view.close();
    control.state.send_modify(|state| {
        state.ready = false;
        state.pending = None;
    });
    approvals.shutdown().await;
    revocations.shutdown().await;
    clients.shutdown().await;
    // Once all tasks have released their clones, close leases before waiting for Node.
    drop(target.take());
    match input {
        ProcessInput::Standalone(input) => drop(input),
        ProcessInput::Pooled(input) => input.finish().await,
    }
    if let Some(mut child) = child {
        let cleanup = match timeout(Duration::from_secs(5), child.wait()).await {
            Ok(status) => status.map(|_| ()),
            Err(_) => child.kill().await,
        };
        result.and(cleanup)
    } else {
        result
    }
}

fn browser_command(node: &Path, entry: &Path) -> Command {
    let mut command = Command::new(node);
    command.arg(entry).env_clear().env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped()).kill_on_drop(true);
    for key in ["DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

enum ProcessInput {
    Standalone(tokio::process::ChildStdin),
    Pooled(pool::Input),
}

trait ControlInput {
    fn send_line(&mut self, line: &[u8], expiry: Option<tokio::time::Instant>)
        -> impl Future<Output = io::Result<()>> + Send;
}

impl<T: AsyncWrite + Unpin + Send> ControlInput for T {
    async fn send_line(&mut self, line: &[u8], expiry: Option<tokio::time::Instant>) -> io::Result<()> {
        if expiry.is_some_and(|expiry| tokio::time::Instant::now() >= expiry) { return Ok(()); }
        let deadline = expiry.unwrap_or_else(|| tokio::time::Instant::now() + HANDSHAKE_TIMEOUT);
        tokio::time::timeout_at(deadline, self.write_all(line)).await?
    }
}

impl ControlInput for ProcessInput {
    async fn send_line(&mut self, line: &[u8], expiry: Option<tokio::time::Instant>) -> io::Result<()> {
        match self {
            Self::Standalone(input) => input.send_line(line, expiry).await,
            Self::Pooled(input) => input.send(line, expiry).await,
        }
    }
}

fn browser_status(status: std::process::ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "browser process failed: {status}"
        )))
    }
}

fn current_service(catalog: &[Service], requested: &Service) -> io::Result<()> {
    let found = validate_services(catalog, &[&requested.service_id])?;
    if &found[0] != requested {
        return Err(io::Error::other(
            "Service changed since it was selected; reopen Browser",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum ControlRecord<'a> {
    Grant(&'a Service),
    Revoke(&'a str),
}

use ddg_agents_proto::host::{
    BROWSER_AGENT_MAX_RESULT, BROWSER_AGENT_MAX_SEQUENCE, BrowserAgentMode, BrowserAgentRequest,
    BrowserAgentResult,
};

const MAX_BROWSER_EVENT_LINE: usize = 12 * 1024 * 1024;
const MAX_VIEW_CONTROL: usize = 8192;
pub const MAX_VIEW_JPEG: usize = 4 * 1024 * 1024;

struct ViewControl {
    bytes: Vec<u8>,
    expiry: Option<tokio::time::Instant>,
}

impl ViewControl {
    async fn write(self, input: &mut impl ControlInput) -> io::Result<()> {
        input.send_line(&self.bytes, self.expiry).await
    }
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum BrowserViewOp<'a> {
    Stream { width: u32, height: u32, #[serde(rename = "captureId")] capture_id: u64 },
    Unstream,
    Frame { width: u32, height: u32, #[serde(rename = "captureId", skip_serializing_if = "Option::is_none")] capture_id: Option<u64> },
    Probe { width: u32, height: u32, #[serde(rename = "captureId", skip_serializing_if = "Option::is_none")] capture_id: Option<u64> },
    Select { target: &'a str },
    New,
    Close { target: &'a str },
    Navigate { target: &'a str, url: &'a str },
    InitialNavigate { url: &'a str },
    AnnotationLive { width: u32, height: u32, #[serde(rename = "captureId")] capture_id: u64 },
    AnnotationOverlay { pins: &'a [u8], hits: &'a [u64], active: bool },
    AnnotationHit { target: &'a str, id: u64, revision: u64, x: f32, y: f32, pin: u8 },
    AnnotationCapture { target: &'a str, id: u64, revision: u64, pins: &'a [u8] },
    AnnotationCheck { target: &'a str, id: u64, revision: u64 },
    AnnotationReflow { target: &'a str, id: u64, revision: u64, pins: &'a [u8], hits: &'a [u64] },
    Back { target: &'a str },
    Forward { target: &'a str },
    Reload { target: &'a str },
    Click { target: &'a str, x: f32, y: f32 },
    Move { target: &'a str, x: f32, y: f32 },
    AgentGrant { target: &'a str, origin: &'a str, grant: &'a str, epoch: u64, mode: BrowserAgentMode },
    AgentStop,
    AgentRequest { target: &'a str, origin: &'a str, grant: &'a str, sequence: u64, request: &'a BrowserAgentRequest },
    AgentMove { target: &'a str, origin: &'a str, grant: &'a str, sequence: u64, x: f32, y: f32 },
    AgentClick { target: &'a str, origin: &'a str, grant: &'a str, sequence: u64, x: f32, y: f32 },
    Wheel { target: &'a str, x: f32, y: f32, dx: f32, dy: f32 },
    Text { target: &'a str, text: &'a str },
    Key { target: &'a str, key: &'a str, modifiers: u8 },
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserFrame {
    pub target: String,
    pub url: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub jpeg: String,
    pub tabs: Vec<BrowserPage>,
    pub pointer_epoch: Option<u64>,
    pub annotation_revision: Option<u64>,
    #[serde(rename = "captureId")]
    pub capture_id: Option<u64>,
}

impl BrowserFrame {
    pub fn metadata(&self) -> Self {
        Self {
            target: self.target.clone(),
            url: self.url.clone(),
            title: self.title.clone(),
            width: self.width,
            height: self.height,
            jpeg: String::new(),
            tabs: self.tabs.clone(),
            pointer_epoch: self.pointer_epoch,
            annotation_revision: self.annotation_revision,
            capture_id: self.capture_id,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserPage {
    pub target: String,
    pub title: String,
}

fn valid_view_size(width: u32, height: u32) -> bool {
    (32..=8192).contains(&width) && (32..=8192).contains(&height) && width * height <= 16_777_216
}

/// The raster may be downsampled, but must preserve the logical viewport within rounding error.
pub fn valid_preview_dimensions((w, h): (u32, u32), (width, height): (u32, u32)) -> bool {
    if !valid_view_size(width, height) || !(1..=2560).contains(&w) || !(1..=2560).contains(&h)
        || w * h > 2_073_600 || w > width || h > height { return false; }
    // Cross-multiply the projected short-axis error to avoid floating-point rounding.
    (h * width).abs_diff(w * height) <= 2 * width.max(height)
}

fn valid_view_target(target: &str) -> bool {
    !target.is_empty() && target.len() <= 64 && target.is_ascii() && !target.bytes().any(|b| b.is_ascii_control())
}

fn browser_http_url(value: &str) -> Option<url::Url> {
    let url = url::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host().is_some()).then_some(url)
}

const MAX_SAFE_JS_INTEGER: u64 = BROWSER_AGENT_MAX_SEQUENCE;

fn valid_pointer_grant(grant: &str) -> bool {
    !grant.is_empty() && grant.len() <= 128
        && grant.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn encode_view(op: BrowserViewOp<'_>) -> io::Result<Vec<u8>> {
    use BrowserViewOp::*;
    let point = |x: f32, y: f32| x.is_finite() && y.is_finite() && x >= 0. && y >= 0.;
    let scope = |target, origin, grant| valid_view_target(target) && valid_pointer_grant(grant)
        && browser_http_url(origin).is_some_and(|url| url.origin().ascii_serialization() == origin);
    let navigation_url = |url: &str| url.len() <= 2048 && !url.chars().any(char::is_control)
        && browser_http_url(url).is_some_and(|url| url.username().is_empty() && url.password().is_none());
    let valid = match op {
        Frame { width, height, capture_id } | Probe { width, height, capture_id } =>
            valid_view_size(width, height) && capture_id.is_none_or(valid_capture_id),
        Stream { width, height, capture_id } | AnnotationLive { width, height, capture_id } =>
            valid_view_size(width, height) && valid_capture_id(capture_id),
        AnnotationOverlay { pins, hits, .. } => valid_ordered_annotation_pairs(pins, hits),
        Unstream | New | AgentStop => true,
        Select { target } | Close { target } | Back { target } | Forward { target }
        | Reload { target } | Text { target, .. } => valid_view_target(target),
        Navigate { target, url } => valid_view_target(target) && navigation_url(url),
        InitialNavigate { url } => navigation_url(url),
        AnnotationHit { target, id, revision, x, y, pin } => valid_view_target(target) && valid_capture_id(id) && valid_capture_id(revision)
            && point(x, y) && x < 8192. && y < 8192. && pin <= 8,
        AnnotationCapture { target, id, revision, pins } => valid_view_target(target) && valid_capture_id(id)
            && valid_capture_id(revision) && !pins.is_empty() && pins.len() <= 8
            && pins.iter().all(|pin| (1..=8).contains(pin))
            && pins.iter().collect::<HashSet<_>>().len() == pins.len(),
        AnnotationCheck { target, id, revision } => valid_view_target(target) && valid_capture_id(id)
            && valid_capture_id(revision),
        AnnotationReflow { target, id, revision, pins, hits } => valid_view_target(target) && valid_capture_id(id)
            && valid_capture_id(revision) && !pins.is_empty() && valid_ordered_annotation_pairs(pins, hits),
        Click { target, x, y } | Move { target, x, y } => valid_view_target(target) && point(x, y),
        AgentGrant { target, origin, grant, epoch, .. } => scope(target, origin, grant) && epoch <= MAX_SAFE_JS_INTEGER,
        AgentRequest { target, origin, grant, sequence, request } => {
            scope(target, origin, grant) && (1..=MAX_SAFE_JS_INTEGER).contains(&sequence) && request.valid()
        }
        AgentMove { target, origin, grant, sequence, x, y } | AgentClick { target, origin, grant, sequence, x, y } => {
            scope(target, origin, grant) && (1..=MAX_SAFE_JS_INTEGER).contains(&sequence) && point(x, y)
        }
        Wheel { target, x, y, dx, dy } => valid_view_target(target) && point(x, y) && dx.is_finite() && dy.is_finite(),
        Key { target, key, modifiers } => valid_view_target(target) && !key.is_empty() && modifiers <= 15,
    };
    if !valid {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid Browser view control"));
    }
    #[derive(Serialize)]
    struct Record<'a> { view: BrowserViewOp<'a> }
    let mut frame = serde_json::to_vec(&Record { view: op })?;
    frame.push(b'\n');
    if frame.len() > MAX_VIEW_CONTROL {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Browser view control exceeds 8192 bytes"));
    }
    Ok(frame)
}

fn valid_ordered_annotation_pairs(pins: &[u8], hits: &[u64]) -> bool {
    pins.len() <= 8 && pins.len() == hits.len() && pins.iter().all(|pin| (1..=8).contains(pin))
        && pins.windows(2).all(|pair| pair[0] < pair[1]) && hits.iter().copied().all(valid_capture_id)
}

fn valid_capture_id(id: u64) -> bool {
    (1..=MAX_SAFE_JS_INTEGER).contains(&id)
}

fn check_browser_frame(mut frame: BrowserFrame) -> Option<BrowserFrame> {
    if !valid_view_target(&frame.target) || !valid_view_size(frame.width, frame.height)
        || frame.pointer_epoch.is_some_and(|epoch| epoch > MAX_SAFE_JS_INTEGER)
        || frame.annotation_revision.is_some_and(|revision| !valid_capture_id(revision))
        || frame.capture_id.is_some_and(|id| !valid_capture_id(id))
        || frame.title.chars().count() > 96 || frame.tabs.len() > 12
        || frame.tabs.iter().any(|page| !valid_view_target(&page.target) || page.title.chars().count() > 96)
        || frame.jpeg.len() > MAX_VIEW_JPEG
        || !frame.jpeg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return None;
    }
    frame.url = browser_http_url(&frame.url).and_then(|mut url| {
        url.set_password(None).ok()?;
        url.set_username("").ok()?;
        (url.as_str().len() <= 2048).then(|| url.into())
    }).unwrap_or_default();
    Some(frame)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewRecord { view: BrowserFrame }

#[derive(Deserialize)]
#[serde(untagged)]
enum BrowserOutput {
    View(ViewRecord),
    Invalidated(ViewInvalidated),
    Pointer(PointerRecord),
    Agent(AgentRecord),
    Annotation(AnnotationRecord),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnotationRecord { annotation: AnnotationReply }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationReply {
    pub id: u64,
    pub revision: Option<u64>,
    pub hit: Option<AnnotationElement>,
    pub capture: Option<AnnotationCapture>,
    pub reflow: Option<Vec<Option<[i32; 4]>>>,
    #[serde(default, deserialize_with = "annotation_field")]
    pub failed_pin: Option<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationCapture {
    pub url: String,
    pub viewport: [u32; 2],
    pub scroll: [i32; 2],
    pub marks: Vec<AnnotationElement>,
    pub png: String,
    #[serde(default, deserialize_with = "annotation_field")]
    pub crops: Option<Vec<Option<String>>>,
}

fn annotation_field<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

const MAX_ANNOTATION_CROPS: usize = 4 * 1024 * 1024;

fn annotation_png_dimensions(png: &str) -> Option<(u32, u32)> {
    if !png.len().is_multiple_of(4) { return None; }
    let header = ddg_agents_proto::id::decode_base64_bounded(png.get(..32)?, 24).ok()?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") { return None; }
    Some((
        u32::from_be_bytes(header.get(16..20)?.try_into().ok()?),
        u32::from_be_bytes(header.get(20..24)?.try_into().ok()?),
    ))
}

fn annotation_png_base64(png: &str) -> bool {
    png.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

impl AnnotationCapture {
    /// Validate the PNG header and budget before allocating decoded image pixels.
    pub fn preview_dimensions(&self) -> Option<(u32, u32)> {
        if self.png.len() > MAX_VIEW_JPEG { return None; }
        let dimensions = annotation_png_dimensions(&self.png)?;
        let [w, h] = self.viewport;
        valid_preview_dimensions(dimensions, (w, h)).then_some(dimensions)
    }

    pub fn crop_dimensions(png: &str, bounds: [i32; 4]) -> Option<(u32, u32)> {
        if png.len() > MAX_ANNOTATION_CROPS || !valid_annotation_bounds(&bounds) { return None; }
        let (w, h) = annotation_png_dimensions(png)?;
        let [_, _, width, height] = bounds;
        let scale = (1024. / f64::from(width.max(height))).min(1.);
        let matches = |pixels, logical| {
            let expected = (f64::from(logical) * scale).round().max(1.);
            (1..=1026).contains(&pixels) && (f64::from(pixels) - expected).abs() <= 2.
        };
        (matches(w, width) && matches(h, height)).then_some((w, h))
    }

    fn valid_crops(&self) -> bool {
        let Some(crops) = &self.crops else { return true; };
        if crops.len() != self.marks.len()
            || crops.iter().flatten().map(String::len).sum::<usize>() > MAX_ANNOTATION_CROPS
            || !crops.iter().any(Option::is_some)
        {
            return false;
        }
        let [vw, vh] = self.viewport.map(|n| n as i32);
        crops.iter().zip(&self.marks).all(|(crop, mark)| {
            let [x, y, w, h] = mark.bounds;
            let offscreen = x >= vw || y >= vh || x + w <= 0 || y + h <= 0;
            match crop {
                Some(png) => offscreen && Self::crop_dimensions(png, mark.bounds).is_some()
                    && annotation_png_base64(png),
                None => !offscreen,
            }
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationElement {
    pub tag: String,
    pub id: String,
    pub classes: Vec<String>,
    pub selector: String,
    pub bounds: [i32; 4],
    pub html: String,
    pub styles: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn valid_annotation_bounds(bounds: &[i32; 4]) -> bool {
    let [_, _, w, h] = *bounds;
    w > 0 && h > 0 && bounds.iter().all(|n| (-16384..=16384).contains(n))
}

impl AnnotationElement {
    fn valid(&self) -> bool {
        let ident = |value: &str| !value.is_empty() && value.len() <= 48
            && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        let html = format!("<{}{}{}></{}>", self.tag,
            if self.id.is_empty() { String::new() } else { format!(" id=\"{}\"", self.id) },
            if self.classes.is_empty() { String::new() } else { format!(" class=\"{}\"", self.classes.join(" ")) },
            self.tag);
        ident(&self.tag) && (self.id.is_empty() || ident(&self.id))
            && self.classes.len() <= 12 && self.classes.iter().all(|value| ident(value)) && self.html == html
            && self.selector.len() <= 896
            && self.selector.split(" > ").all(|part| part.strip_suffix(')').and_then(|part| part.split_once(":nth-child("))
                .is_some_and(|(tag, index)| ident(tag) && index.parse::<u32>().is_ok_and(|i| (1..=2048).contains(&i))))
            && self.component.as_deref().is_none_or(ident)
            && self.source.as_deref().is_none_or(|file| file.len() <= 160
                && file.split('/').all(|part| !part.is_empty() && !matches!(part, "." | "..")
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))))
            && valid_annotation_bounds(&self.bounds)
            && self.styles.len() <= 20 && self.styles.iter().all(|(k,v)| k.len() <= 24 && k.bytes().all(|b| b.is_ascii_alphabetic())
                && !v.is_empty() && v.len() <= 160 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b" #,.%()\"'-".contains(&b)))
    }
}

impl AnnotationReply {
    pub fn valid(&self) -> bool {
        let payloads = [self.hit.is_some(), self.capture.is_some(), self.reflow.is_some(), self.failed_pin.is_some()]
            .into_iter().filter(|present| *present).count();
        valid_capture_id(self.id) && self.revision.is_none_or(valid_capture_id)
            && payloads <= usize::from(self.revision.is_some())
            && self.failed_pin.is_none_or(|pin| (1..=8).contains(&pin))
            && self.reflow.as_ref().is_none_or(|bounds| (1..=8).contains(&bounds.len())
                && bounds.iter().flatten().all(valid_annotation_bounds))
            && self.hit.as_ref().is_none_or(AnnotationElement::valid)
            && self.capture.as_ref().is_none_or(|capture| {
                capture.url.len() <= 2048 && browser_http_url(&capture.url).is_some_and(|url| {
                    url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none()
                }) && capture.preview_dimensions().is_some()
                    && !capture.marks.is_empty() && capture.marks.len() <= 8
                    && capture.marks.iter().all(AnnotationElement::valid)
                    && annotation_png_base64(&capture.png) && capture.valid_crops()
            })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointerRecord { pointer: BrowserPointerEvent }

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ViewInvalidated { view_invalidated: bool }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentRecord { agent: AgentResponse }

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentResponse {
    pub grant: String,
    pub sequence: u64,
    pub result: BrowserAgentResult,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum BrowserPointerEvent {
    Dispatched(PointerDispatch),
    Revoked(PointerRevocation),
    #[serde(skip)]
    Result(AgentResponse),
    #[serde(skip)]
    Annotation(Arc<AnnotationReply>),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerDispatch {
    pub grant: String,
    pub sequence: u64,
    pub dispatched: bool,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerRevocation {
    pub grant: String,
}

async fn relay_browser(
    output: impl AsyncRead + Unpin,
    frames: &watch::Sender<BrowserFrameUpdate>,
    pointer_events: &broadcast::Sender<BrowserPointerEvent>,
    agent_enabled: bool,
    local: bool,
) -> io::Result<()> {
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut output).take(MAX_BROWSER_EVENT_LINE as u64).read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid Browser event frame");
        if line.pop() != Some(b'\n') {
            return Err(invalid());
        }
        relay_browser_output(&line, frames, pointer_events, agent_enabled, local, false)?;
    }
}

fn relay_browser_output(
    line: &[u8],
    frames: &watch::Sender<BrowserFrameUpdate>,
    pointer_events: &broadcast::Sender<BrowserPointerEvent>,
    agent_enabled: bool,
    local: bool,
    cef: bool,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid Browser event frame");
    match serde_json::from_slice(line).map_err(|_| invalid())? {
        BrowserOutput::View(record) => {
            let invalid_view = || io::Error::new(io::ErrorKind::InvalidData, "Invalid Browser view frame");
            let frame = check_browser_frame(record.view).ok_or_else(invalid_view)?;
            if frame.annotation_revision.is_some() && (!local || (!cef && frame.jpeg.is_empty())) {
                return Err(invalid_view());
            }
            frames.send_modify(|update| update.frame = Some(Arc::new(frame)));
        }
        BrowserOutput::Invalidated(record) if record.view_invalidated => {
            frames.send_modify(|update| {
                update.invalidations = update.invalidations.wrapping_add(1);
                update.frame = None;
            });
        }
        BrowserOutput::Invalidated(_) => return Err(invalid()),
        BrowserOutput::Pointer(record) => {
            let valid = match &record.pointer {
                BrowserPointerEvent::Dispatched(event) => valid_pointer_grant(&event.grant)
                    && (1..=MAX_SAFE_JS_INTEGER).contains(&event.sequence),
                BrowserPointerEvent::Revoked(event) => valid_pointer_grant(&event.grant),
                BrowserPointerEvent::Result(_) | BrowserPointerEvent::Annotation(_) => false,
            };
            if !valid { return Err(invalid()); }
            let _ = pointer_events.send(record.pointer);
        }
        BrowserOutput::Agent(record) => {
            if !agent_enabled { return Err(invalid()); }
            let mut event = record.agent;
            if !valid_pointer_grant(&event.grant)
                || !(1..=MAX_SAFE_JS_INTEGER).contains(&event.sequence)
            {
                return Err(invalid());
            }
            if line.len() > BROWSER_AGENT_MAX_RESULT + 256
                || serde_json::to_vec(&event.result)?.len() > BROWSER_AGENT_MAX_RESULT
                || matches!(event.result, BrowserAgentResult::Error(_))
            {
                event.result = BrowserAgentResult::failure();
            }
            let _ = pointer_events.send(BrowserPointerEvent::Result(event));
        }
        BrowserOutput::Annotation(record) => {
            if !local || !record.annotation.valid() { return Err(invalid()); }
            let _ = pointer_events.send(BrowserPointerEvent::Annotation(Arc::new(record.annotation)));
        }
    }
    Ok(())
}

async fn write_control(
    input: &mut impl ControlInput,
    record: ControlRecord<'_>,
) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&record)?;
    frame.push(b'\n');
    if frame.len() > MAX_HANDSHAKE {
        return Err(io::Error::other("Browser control record too large"));
    }
    input.send_line(&frame, None).await
}

fn watch_grant(losses: &mut JoinSet<String>, grant: &BrowserGrant) {
    let (id, mut lease) = (grant.service.service_id.clone(), grant.lease.clone());
    losses.spawn(async move {
        approval_lost(&mut lease).await;
        id
    });
}

async fn approve_companion(target: ServiceTarget, service: Service) -> io::Result<BrowserGrant> {
    current_service(&target.list().await.map_err(io::Error::other)?, &service)?;
    let lease = target
        .approve_lease(&service.service_id)
        .await
        .map_err(io::Error::other)?;
    Ok(BrowserGrant {
        service,
        lease,
        revoking: false,
    })
}

async fn revoke_service(target: ServiceTarget, id: String) {
    // revoke drops the local approval before the RPC, closing the lease and
    // canceling all local streams even if the RPC fails.
    let _ = target.revoke(&id).await;
}

async fn control_browser<A, R>(
    input: &mut impl ControlInput,
    control: &mut BrowserCommands,
    approvals: &mut JoinSet<io::Result<BrowserGrant>>,
    revocations: &mut JoinSet<()>,
    approve: impl Fn(Service) -> A,
    revoke: impl Fn(String) -> R,
    embedded: bool,
) -> io::Result<()>
where
    A: Future<Output = io::Result<BrowserGrant>> + Send + 'static,
    R: Future<Output = ()> + Send + 'static,
{
    let mut losses = JoinSet::new();
    for grant in &control.state.borrow().grants {
        watch_grant(&mut losses, grant);
    }
    loop {
        tokio::select! {
            biased;
            Some(loss) = losses.join_next(), if !losses.is_empty() => {
                let id = loss.map_err(io::Error::other)?;
                write_control(input, ControlRecord::Revoke(&id)).await?;
                control.state.send_modify(|state| {
                    if let Some(grant) = state.grants.iter_mut().find(|g| g.service.service_id == id) {
                        grant.revoking = false;
                    }
                });
            }
            Some(result) = approvals.join_next(), if !approvals.is_empty() => {
                match result.map_err(io::Error::other)? {
                    Ok(grant) => {
                        // Make the lease available before Node can consume the record.
                        let service = grant.service.clone();
                        watch_grant(&mut losses, &grant);
                        control.state.send_modify(|state| state.grants.push(grant));
                        write_control(input, ControlRecord::Grant(&service)).await?;
                        control.state.send_modify(|state| state.pending = None);
                    }
                    Err(error) => control.state.send_modify(|state| {
                        state.pending = None;
                        state.error = Some(error.to_string());
                    }),
                }
            }
            Some(result) = revocations.join_next(), if !revocations.is_empty() => {
                result.map_err(io::Error::other)?;
            }
            Ok(()) = control.pointer_authority.changed(), if embedded => {
                let frame = control.pointer_authority.borrow_and_update().clone();
                input.send_line(&frame, None).await?;
            }
            Some(frame) = control.view.recv(), if embedded => {
                frame.write(input).await?;
            }
            Some(command) = control.commands.recv(), if !control.commands.is_closed() || !control.commands.is_empty() => {
                match command {
                    BrowserCommand::Approve(service) => {
                        if !approvals.is_empty() || control.state.borrow().has_used(&service) {
                            control.state.send_modify(|state| state.error = Some("Service is busy or its ID or port was already granted in this Browser".into()));
                            continue;
                        }
                        control.state.send_modify(|state| {
                            state.error = None;
                            state.pending = Some(service.clone());
                        });
                        approvals.spawn(approve(service));
                    }
                    BrowserCommand::Revoke(id) => {
                        let updated = control.state.send_if_modified(|state| {
                            let Some(grant) = state.grants.iter_mut().find(|g| g.service.service_id == id && g.active()) else { return false; };
                            grant.revoking = true;
                            true
                        });
                        if updated {
                            revocations.spawn(revoke(id));
                        }
                    }
                }
            }
            else => std::future::pending::<()>().await,
        }
    }
}

async fn serve_bridge(
    listener: TcpListener,
    token: &str,
    state: &watch::Receiver<BrowserState>,
    target: &ServiceTarget,
    clients: &mut JoinSet<()>,
) -> io::Result<()> {
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {},
            incoming = listener.accept() => {
                let (socket, _) = incoming?;
                if clients.len() >= MAX_CLIENTS { continue; }
                let (token, state, target) = (token.to_owned(), state.clone(), target.clone());
                clients.spawn(async move {
                    let lookup = |id: &str| state.borrow().grants.iter()
                        .find(|grant| grant.service.service_id == id && grant.active())
                        .map(|grant| grant.lease.clone());
                    let _ = bridge(socket, &token, lookup, async move |id: String| {
                        target.open_browser_stream(&id).await.map_err(io::Error::other)
                    }).await;
                });
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenRequest {
    token: String,
    service_id: String,
}

async fn handshake(
    socket: &mut TcpStream,
    token: &str,
    lookup: impl FnOnce(&str) -> Option<ApprovalLease>,
) -> io::Result<(String, ApprovalLease)> {
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    let mut bytes = Vec::with_capacity(MAX_HANDSHAKE);
    for _ in 0..MAX_HANDSHAKE {
        let byte = socket.read_u8().await?;
        if byte == b'\n' {
            let request: OpenRequest = serde_json::from_slice(&bytes).map_err(|_| denied())?;
            let equal = request.token.len() == token.len()
                && request
                    .token
                    .bytes()
                    .zip(token.bytes())
                    .fold(0, |difference, (a, b)| {
                        difference | std::hint::black_box(a ^ b)
                    })
                    == 0;
            if !equal {
                return Err(denied());
            }
            let lease = lookup(&request.service_id).ok_or_else(denied)?;
            return Ok((request.service_id, lease));
        }
        bytes.push(byte);
    }
    Err(denied())
}

async fn bridge<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: TcpStream,
    token: &str,
    lookup: impl FnOnce(&str) -> Option<ApprovalLease>,
    open: impl AsyncFnOnce(String) -> io::Result<S>,
) -> io::Result<()> {
    let (id, mut lease) =
        timeout(HANDSHAKE_TIMEOUT, handshake(&mut socket, token, lookup)).await??;
    tokio::select! {
        biased;
        _ = approval_lost(&mut lease) => Err(io::ErrorKind::PermissionDenied.into()),
        result = async {
            let mut remote = open(id).await?;
            timeout(HANDSHAKE_TIMEOUT, socket.write_u8(1)).await??;
            tokio::io::copy_bidirectional(&mut socket, &mut remote).await?;
            Ok(())
        } => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const ID: &str = "svc_12345678-1234-4abc-8123-123456789abc";
    const OTHER: &str = "svc_12345678-1234-4abc-8123-123456789def";
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn service(id: &str, port: u16) -> Service {
        Service {
            service_id: id.into(),
            protocol: "tcp".into(),
            port,
        }
    }

    #[test]
    fn browser_annotation_png_budget_is_separate_from_logical_viewport() {
        let mut capture = AnnotationCapture {
            url: "https://example.test/".into(), viewport: [3840, 2160], scroll: [0, 0],
            marks: vec![], png: "iVBORw0KGgoAAAANSUhEUgAAB4AAAAQ4".into(), // 1920x1080 IHDR
            crops: None,
        };
        assert_eq!(capture.preview_dimensions(), Some((1920, 1080)));
        capture.viewport = [1000, 800];
        assert_eq!(capture.preview_dimensions(), None);
        capture.viewport = [3840, 2160];
        for invalid in ["iVBORw0KGgo=", "iVBORw0KGgoAAAANSUhEUgAAB4AAAAQ7",
            "iVBORw0KGgoAAAANSUhEUgAAB9AAAARl", "iVBORw0KGgoAAAANSUhEUv////8AAAAK"] {
            capture.png = invalid.into();
            assert_eq!(capture.preview_dimensions(), None, "{invalid}");
        }
    }

    #[test]
    fn annotation_failure_requires_revision_and_excludes_other_payloads() {
        let valid = |value| serde_json::from_value::<AnnotationReply>(value).is_ok_and(|reply| reply.valid());
        assert!(valid(json!({"id":3,"revision":9,"failed_pin":7})));
        for invalid in [
            json!({"id":3,"failed_pin":7}),
            json!({"id":3,"revision":9,"failed_pin":0}),
            json!({"id":3,"revision":9,"failed_pin":9}),
            json!({"id":3,"revision":9,"failed_pin":null}),
            json!({"id":3,"revision":9,"failed_pin":7,"reflow":[null]}),
        ] {
            assert!(!valid(invalid));
        }
    }

    #[test]
    fn annotation_crops_require_aligned_offscreen_marks_and_bounded_pngs() {
        let mark = json!({"tag":"p","id":"","classes":[],"selector":"p:nth-child(1)",
            "bounds":[0,-20,20,20],"html":"<p></p>","styles":{}});
        let mut capture = json!({"url":"https://example.test/", "viewport":[320,200], "scroll":[0,100],
            "marks":[mark.clone(), mark], "png":"iVBORw0KGgoAAAANSUhEUgAAAUAAAADI"});
        capture["marks"][0]["bounds"] = json!([0,-19,20,20]); // one visible logical pixel
        let valid = |capture| serde_json::from_value::<AnnotationReply>(json!({"id":3,"revision":9,"capture":capture}))
            .is_ok_and(|reply| reply.valid());
        let png = "iVBORw0KGgoAAAANSUhEUgAAABQAAAAU"; // 20x20 IHDR
        assert!(valid(capture.clone()), "remote metadata may omit crops");
        capture["crops"] = json!([null, png]);
        assert!(valid(capture.clone()));
        for invalid in [
            json!(null), json!([]), json!([null, null]), json!([png]), json!([png, null]),
            json!([null, "iVBORw0KGgoAAAANSUhEUgAAAUAAAADI"]),
            json!([null, format!("{png}!!!!")]),
            json!([null, format!("{png}{}", "A".repeat(MAX_ANNOTATION_CROPS))]),
        ] {
            capture["crops"] = invalid;
            assert!(!valid(capture.clone()));
        }
        capture["marks"][0]["bounds"] = json!([0,-20,20,20]);
        let half = format!("{png}{}", "A".repeat(MAX_ANNOTATION_CROPS / 2 - png.len()));
        capture["crops"] = json!([half, half]);
        assert!(valid(capture.clone()));
        capture["crops"][0] = json!(format!("{half}AAAA"));
        assert!(!valid(capture));
        assert_eq!(AnnotationCapture::crop_dimensions("iVBORw0KGgoAAAANSUhEUgAABAAAAAIA", [0,200,2048,1024]), Some((1024, 512)));
        assert_eq!(AnnotationCapture::crop_dimensions("iVBORw0KGgoAAAANSUhEUgAABAMAAAIA", [0,200,2048,1024]), None);
        assert_eq!(AnnotationCapture::crop_dimensions("iVBORw0KGgoAAAANSUhEUgAABAAAAAAE", [0,200,3000,5]), Some((1024, 4)));
    }

    #[test]
    fn exact_current_tcp_catalog_only() {
        let a = service(ID, 8080);
        let b = service(OTHER, 8081);
        assert_eq!(
            validate_services(&[a.clone(), b.clone()], &[OTHER, ID]).unwrap(),
            [b.clone(), a.clone()]
        );
        for (catalog, ids) in [
            (vec![a.clone()], vec![OTHER]),
            (vec![service(ID, 0)], vec![ID]),
            (
                vec![a.clone()],
                vec!["svc_12345678-1234-1abc-8123-123456789abc"],
            ),
            (
                vec![a.clone()],
                vec!["svc_12345678-1234-4abc-1123-123456789abc"],
            ),
            (vec![a.clone()], vec![ID, ID]),
            (vec![a.clone(), a.clone()], vec![ID]),
            (vec![a.clone(), service(OTHER, 8080)], vec![ID, OTHER]),
            (
                vec![Service {
                    protocol: "udp".into(),
                    ..a
                }],
                vec![ID],
            ),
        ] {
            assert!(validate_services(&catalog, &ids).is_err());
        }
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir = env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(uuid::Uuid::new_v4().to_string());
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn bundled_paths_reject_root_node_entry_and_import_escapes() {
        use std::{fs, os::unix::fs::symlink};
        let fixture = Fixture::new();
        let exe = fixture.0.join("ddg");
        let bundle = fixture.0.join(BROWSER_DIR);
        let external = fixture.0.join("outside");
        fs::create_dir(&external).unwrap();
        symlink(&external, &bundle).unwrap();
        assert!(resolve_for_exe(&exe).is_err());
        fs::remove_file(&bundle).unwrap();
        fs::create_dir(&bundle).unwrap();
        let names = [
            "node", "service-browser.mjs", "local-browser.mjs", "host-browser.mjs", "policy.mjs",
            "proxy.mjs", "runtime.mjs", "service-sdk.mjs", "embedded.mjs",
        ];
        for name in names {
            fs::write(bundle.join(name), "").unwrap();
        }
        assert_eq!(
            resolve_for_exe(&exe).unwrap(),
            (bundle.join("node"), bundle.join(REMOTE_ENTRY))
        );
        for name in names {
            let file = bundle.join(name);
            fs::remove_file(&file).unwrap();
            assert_eq!(
                resolve_for_exe(&exe).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "missing {name}"
            );
            fs::write(external.join(name), "").unwrap();
            symlink(external.join(name), &file).unwrap();
            assert!(resolve_for_exe(&exe).is_err(), "escaped {name}");
            fs::remove_file(&file).unwrap();
            fs::write(&file, "").unwrap();
        }
        let local = bundle.join("local-browser.mjs");
        fs::remove_file(&local).unwrap();
        symlink("service-browser.mjs", &local).unwrap();
        assert!(resolve_for_exe(&exe).is_err());
        fs::remove_file(&local).unwrap();
        fs::write(&local, "").unwrap();
        fs::write(bundle.join("extra.mjs"), "").unwrap();
        assert!(resolve_for_exe(&exe).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_stop_send_or_drop_closes_child_stdin_and_waits_for_exit() {
        let fixture = Fixture::new();
        let local = fixture.0.join(LOCAL_ENTRY);
        std::fs::write(
            &local,
            b"echo ready > \"$0.ready\"\nif read -r line; then exit 1; fi\necho eof > \"$0.eof\"\n",
        )
        .unwrap();
        let ready = local.with_extension("mjs.ready");
        let eof = local.with_extension("mjs.eof");
        for send in [true, false] {
            let (cancel, stop) = oneshot::channel();
            let browser = run_browser(
                None,
                vec![],
                "/bin/sh".into(),
                fixture.0.join(REMOTE_ENTRY),
                stop,
            );
            let wait_and_cancel = async {
                while !ready.is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                if send {
                    cancel.send(()).unwrap();
                } else {
                    drop(cancel);
                }
            };
            let (result, ()) = timeout(Duration::from_secs(4), async {
                tokio::join!(browser, wait_and_cancel)
            })
            .await
            .unwrap();
            result.unwrap();
            assert_eq!(std::fs::read_to_string(&eof).unwrap(), "eof\n");
            std::fs::remove_file(&ready).unwrap();
            std::fs::remove_file(&eof).unwrap();
        }
    }

    #[tokio::test]
    async fn browser_can_be_cancelled_before_startup() {
        let (cancel, stop) = oneshot::channel();
        drop(cancel);
        // Neither path exists: cancellation takes precedence over startup errors.
        run_browser(
            None,
            vec![],
            "missing-node".into(),
            "missing-entry".into(),
            stop,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn bridge_rejects_invalid_frames_and_waits_for_upstream_before_ack() {
        timeout(Duration::from_secs(4), async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (_approval, lease) = tokio::sync::watch::channel(false);
            let leases = HashMap::from([(ID.to_owned(), lease)]);
            let request = json!({"token": TOKEN, "serviceId": ID});
            for bad in [
                json!({"token":"wrong","serviceId":ID}).to_string(),
                json!({"token":TOKEN,"serviceId":OTHER}).to_string(),
                json!({"token":TOKEN,"serviceId":ID,"port":8080}).to_string(),
                "not-json".into(),
                " ".repeat(MAX_HANDSHAKE),
            ] {
                let mut caller = TcpStream::connect(addr).await.unwrap();
                let (socket, _) = listener.accept().await.unwrap();
                caller
                    .write_all(format!("{bad}\n").as_bytes())
                    .await
                    .unwrap();
                let result = bridge::<TcpStream>(
                    socket,
                    TOKEN,
                    |id| leases.get(id).cloned(),
                    async |_| panic!("opened malformed request"),
                )
                .await;
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
                assert!(!matches!(caller.read_u8().await, Ok(1)));
            }
            let mut caller = TcpStream::connect(addr).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let (upstream, mut peer) = tokio::io::duplex(64);
            let (ready, proof) = tokio::sync::oneshot::channel();
            let relay = bridge(
                socket,
                TOKEN,
                |id| leases.get(id).cloned(),
                async move |id| {
                    assert_eq!(id, ID);
                    proof.await.unwrap();
                    Ok(upstream)
                },
            );
            let peer = async move {
                caller
                    .write_all(format!("{request}\nping").as_bytes())
                    .await
                    .unwrap();
                assert!(
                    timeout(Duration::from_millis(20), caller.read_u8())
                        .await
                        .is_err()
                );
                ready.send(()).unwrap();
                assert_eq!(caller.read_u8().await.unwrap(), 1);
                let mut bytes = [0; 4];
                peer.read_exact(&mut bytes).await.unwrap();
                assert_eq!(&bytes, b"ping");
                peer.write_all(b"pong").await.unwrap();
                caller.read_exact(&mut bytes).await.unwrap();
                assert_eq!(&bytes, b"pong");
            };
            let (result, ()) = tokio::join!(relay, peer);
            result.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn companion_requires_exact_fresh_tcp_identity() {
        let selected = service(ID, 8080);
        assert!(current_service(std::slice::from_ref(&selected), &selected).is_ok());
        for catalog in [
            vec![],
            vec![service(ID, 8081)],
            vec![service(OTHER, 8080)],
            vec![selected.clone(), selected.clone()],
        ] {
            assert!(current_service(&catalog, &selected).is_err());
        }
    }

    #[test]
    fn service_view_controls_are_exact_and_use_a_separate_byte_limit() {
        use BrowserViewOp::*;
        let frame = encode_view(Frame { width: 320, height: 200, capture_id: None }).unwrap();
        assert_eq!(frame, b"{\"view\":{\"op\":\"frame\",\"width\":320,\"height\":200}}\n");
        assert!(encode_view(Click { target: "page", x: f32::NAN, y: 0. }).is_err());
        let origin = "http://localhost:3000";
        let grant = "test-grant";
        for (op, command) in [
            ("agentmove", AgentMove { target: "page", origin, grant, sequence: 1, x: 4.5, y: 8. }),
            ("agentclick", AgentClick { target: "page", origin, grant, sequence: 1, x: 4.5, y: 8. }),
        ] {
            let record: serde_json::Value = serde_json::from_slice(&encode_view(command).unwrap()).unwrap();
            assert_eq!(record, json!({ "view": { "op": op, "target": "page", "origin": origin, "grant": grant, "sequence": 1, "x": 4.5, "y": 8.0 } }));
        }
        let grant_record: serde_json::Value = serde_json::from_slice(&encode_view(AgentGrant {
            target: "page", origin, grant, epoch: 7, mode: BrowserAgentMode::Observe,
        }).unwrap()).unwrap();
        assert_eq!(grant_record, json!({"view":{"op":"agentgrant","target":"page","origin":origin,"grant":grant,"epoch":7,"mode":"observe"}}));
        let request = BrowserAgentRequest::Scroll { dx: -4096, dy: 4096 };
        let request_record: serde_json::Value = serde_json::from_slice(&encode_view(AgentRequest {
            target: "page", origin, grant, sequence: 2, request: &request,
        }).unwrap()).unwrap();
        assert_eq!(request_record, json!({"view":{"op":"agentrequest","target":"page","origin":origin,"grant":grant,"sequence":2,
            "request":{"kind":"scroll","dx":-4096,"dy":4096}}}));
        for sequence in [0, MAX_SAFE_JS_INTEGER + 1] {
            assert!(encode_view(AgentRequest { target: "page", origin, grant, sequence, request: &request }).is_err());
        }
        for origin in ["http://localhost:3000/path", "http://u@localhost", "https://example.org:443", "file:///", "null"] {
            assert!(encode_view(AgentGrant { target: "page", origin, grant, epoch: 0, mode: BrowserAgentMode::Control }).is_err());
        }
        assert!(encode_view(AgentClick { target: "page", origin, grant, sequence: 1, x: f32::NAN, y: 0. }).is_err());
        assert!(encode_view(Key { target: "page", key: "Enter", modifiers: 16 }).is_err());
        for url in ["https://user:password@example.com", "file:///tmp/test", "javascript:alert(1)"] {
            assert!(encode_view(Navigate { target: "page", url }).is_err());
        }
        let prefix = encode_view(Text { target: "page", text: "" }).unwrap().len();
        let max = "x".repeat(MAX_VIEW_CONTROL - prefix);
        assert_eq!(encode_view(Text { target: "page", text: &max }).unwrap().len(), MAX_VIEW_CONTROL);
        assert!(encode_view(Text { target: "page", text: &(max + "x") }).is_err());
    }

    #[test]
    fn service_view_pointer_stop_bypasses_full_input_queue() {
        let (control, mut commands) = browser_control();
        for _ in 0..16 { control.view(BrowserViewOp::New).unwrap(); }
        assert_eq!(control.view(BrowserViewOp::New).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        control.view(BrowserViewOp::AgentGrant {
            target: "page", origin: "https://example.org", grant: "test", epoch: 1, mode: BrowserAgentMode::Control,
        }).unwrap();
        control.view(BrowserViewOp::AgentStop).unwrap();
        assert!(commands.pointer_authority.has_changed().unwrap());
        assert_eq!(&**commands.pointer_authority.borrow_and_update(), b"{\"view\":{\"op\":\"agentstop\"}}\n");
        drop(commands);
        assert_ne!(control.view(BrowserViewOp::New).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn service_stream_commands_require_exact_dimensions_and_safe_capture_id() {
        use BrowserViewOp::*;
        let stream = |width, height, capture_id| encode_view(Stream { width, height, capture_id });
        assert_eq!(stream(640, 480, MAX_SAFE_JS_INTEGER).unwrap(),
            b"{\"view\":{\"op\":\"stream\",\"width\":640,\"height\":480,\"captureId\":9007199254740991}}\n");
        assert_eq!(encode_view(Unstream).unwrap(), b"{\"view\":{\"op\":\"unstream\"}}\n");
        for (width, height, id) in [(31, 480, 1), (8192, 2049, 1), (640, 480, 0), (640, 480, MAX_SAFE_JS_INTEGER + 1)] {
            assert_eq!(stream(width, height, id).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }

    fn view_record() -> serde_json::Value {
        json!({"view":{"target":"page", "url":"https://user:password@example.com/path", "title":"Example",
            "width":320, "height":200, "jpeg":"/9j/2Q==", "tabs":[{"target":"page","title":"Example"}]}})
    }

    #[test]
    fn service_view_dimensions_use_the_same_bounds_in_both_directions() {
        for (width, height, valid) in [
            (32, 32, true),
            (8192, 2048, true),
            (2048, 8192, true),
            (4096, 4096, true),
            (31, 200, false),
            (320, 31, false),
            (8193, 200, false),
            (320, 8193, false),
            (8192, 2049, false),
            (u32::MAX, u32::MAX, false),
        ] {
            let mut record = view_record();
            record["view"]["width"] = json!(width);
            record["view"]["height"] = json!(height);
            let frame = serde_json::from_value::<ViewRecord>(record).unwrap().view;
            assert_eq!(check_browser_frame(frame).is_some(), valid, "received {width}x{height}");
            assert_eq!(encode_view(BrowserViewOp::Frame { width, height, capture_id: None }).is_ok(), valid, "requested {width}x{height}");
        }
    }

    #[tokio::test]
    async fn browser_annotation_records_are_local_only_and_revisions_are_bounded() {
        let op = |revision| BrowserViewOp::AnnotationHit { target: "page", id: 1, revision, x: 12., y: 24., pin: 8 };
        assert!(encode_view(op(1)).is_ok());
        assert!(encode_view(op(0)).is_err());
        let raw = b"{\"annotation\":{\"id\":1,\"revision\":2}}\n";
        let (frames, _) = watch::channel(BrowserFrameUpdate::default());
        let (events, mut receive) = broadcast::channel(2);
        assert!(relay_browser(&raw[..], &frames, &events, true, false).await.is_err());
        relay_browser(&raw[..], &frames, &events, false, true).await.unwrap();
        assert!(matches!(receive.try_recv().unwrap(), BrowserPointerEvent::Annotation(reply) if reply.revision == Some(2)));
    }

    #[test]
    fn annotation_reflow_validates_wire_order_ids_and_bounds() {
        let op = |pins, hits| BrowserViewOp::AnnotationReflow { target: "page", id: 9, revision: 2, pins, hits };
        let bytes = encode_view(op(&[1, 8], &[3, 4])).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            json!({"view":{"op":"annotationreflow","target":"page","id":9,"revision":2,"pins":[1,8],"hits":[3,4]}}));
        assert!(encode_view(op(&[8, 1], &[3, 4])).is_err());
        assert!(encode_view(op(&[1, 1], &[3, 4])).is_err());
        assert!(encode_view(op(&[1, 8], &[3])).is_err());
        assert!(encode_view(op(&[1], &[0])).is_err());
        let valid = |value| serde_json::from_value::<AnnotationReply>(value).unwrap().valid();
        assert!(valid(json!({"id":9,"revision":2,"reflow":[[0,-10,123,30],null]})));
        for value in [
            json!({"id":9,"reflow":[null]}),
            json!({"id":9,"revision":2,"reflow":[]}),
            json!({"id":9,"revision":2,"reflow":[[0,0,0,30]]}),
            json!({"id":9,"revision":2,"reflow":[[0,0,16385,30]]}),
            json!({"id":9,"revision":2,"reflow":[null],"capture":{"viewport":[0,0],"scroll":[0,0],"url":"","png":"","marks":[]}}),
        ] {
            assert!(!valid(value));
        }
    }

    #[tokio::test]
    async fn service_view_stdout_multiplexes_frames_and_pointer_events() {
        let records = [view_record(),
            json!({"pointer":{"grant":"test","sequence":3,"dispatched":true}}),
            json!({"pointer":{"grant":"test"}}), view_record()]
            .iter().map(|record| format!("{record}\n")).collect::<String>();
        let (frames, mut receive) = watch::channel(BrowserFrameUpdate::default());
        let (events, mut pointer) = broadcast::channel(2);
        relay_browser(records.as_bytes(), &frames, &events, true, false).await.unwrap();
        assert!(receive.has_changed().unwrap());
        let frame = receive.borrow_and_update().frame.clone().unwrap();
        assert_eq!(frame.url, "https://example.com/path");
        assert_eq!(frame.target, "page");
        assert!(matches!(pointer.try_recv().unwrap(), BrowserPointerEvent::Dispatched(event)
            if event.grant == "test" && event.sequence == 3 && event.dispatched));
        assert!(matches!(pointer.try_recv().unwrap(), BrowserPointerEvent::Revoked(event) if event.grant == "test"));
    }

    #[tokio::test]
    async fn service_view_agent_reply_limits_and_deadline() {
        let grant = "test";
        let records = [json!({"data":"x".repeat(BROWSER_AGENT_MAX_RESULT - 11)}),
            json!({"data":"x".repeat(BROWSER_AGENT_MAX_RESULT - 10)}), json!({"error":"unsafe detail"})]
            .into_iter().map(|result| format!("{}\n", json!({"agent":{"grant":grant,"sequence":7,"result":result}})))
            .collect::<String>();
        let (frames, _) = watch::channel(BrowserFrameUpdate::default());
        let (events, mut rx) = broadcast::channel(3);
        assert!(relay_browser(records.as_bytes(), &frames, &events, false, false).await.is_err());
        relay_browser(records.as_bytes(), &frames, &events, true, false).await.unwrap();
        let next = |rx: &mut broadcast::Receiver<_>| match rx.try_recv().unwrap() {
            BrowserPointerEvent::Result(result) if result.sequence == 7 && result.grant == grant => result.result,
            _ => panic!("expected agent response"),
        };
        assert!(matches!(next(&mut rx), BrowserAgentResult::Data(_)));
        for _ in 0..2 {
            assert_eq!(json!(next(&mut rx)), json!({"error":"Browser request failed."}));
        }
        let mut output = Vec::new();
        ViewControl { bytes: b"must not run".to_vec(), expiry: Some(tokio::time::Instant::now()) }
            .write(&mut output).await.unwrap();
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn service_view_stdout_rejects_wrong_shape_or_bounds() {
        for (field, value) in [
            ("target", json!("t".repeat(65))), ("title", json!("x".repeat(97))),
            ("width", json!(31)), ("height", json!(200.5)), ("pointer_epoch", json!(MAX_SAFE_JS_INTEGER + 1)),
            ("tabs", json!(vec![json!({"target":"page","title":""}); 13])),
            ("jpeg", json!("x".repeat(MAX_VIEW_JPEG + 1))), ("extra", json!(true)),
        ] {
            let mut record = view_record();
            record["view"][field] = value;
            let line = format!("{record}\n");
            let (frames, receive) = watch::channel(BrowserFrameUpdate::default());
            let (events, _) = broadcast::channel(1);
            assert!(relay_browser(line.as_bytes(), &frames, &events, false, false).await.is_err());
            assert!(receive.borrow().frame.is_none());
        }
    }

    #[tokio::test]
    async fn service_controls_grant_then_revoke_and_never_reuse_pins() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        const REPLACEMENT: &str = "svc_12345678-1234-4abc-8123-123456789123";

        timeout(Duration::from_secs(2), async {
            let (control, mut commands) = browser_control();
            let (a, lease_a) = watch::channel(false);
            let (b, lease_b) = watch::channel(false);
            commands.state.send_modify(|state| state.grants.push(BrowserGrant {
                service: service(ID, 8080), lease: lease_a, revoking: false,
            }));
            let (mut input, child) = tokio::io::duplex(64);
            let mut lines = BufReader::new(child).lines();
            let mut state = control.state.clone();
            let mut approvals = JoinSet::new();
            let mut revocations = JoinSet::new();
            let step = async {
                control.approve(service(OTHER, 8081)).unwrap();
                let line = lines.next_line().await.unwrap().unwrap();
                assert_eq!(line, r#"{"grant":{"serviceId":"svc_12345678-1234-4abc-8123-123456789def","protocol":"tcp","port":8081}}"#);
                control.revoke(ID.into()).unwrap();
                assert_eq!(lines.next_line().await.unwrap().unwrap(), json!({"revoke": ID}).to_string());
                assert!(!state.borrow().grants[0].active());
                assert!(state.borrow().grants[1].active());
                for retry in [service(ID, 8082), service(REPLACEMENT, 8080)] {
                    state.borrow_and_update();
                    control.approve(retry).unwrap();
                    state.wait_for(|s| s.error.is_some()).await.unwrap();
                    assert!(timeout(Duration::from_millis(20), lines.next_line()).await.is_err());
                }
                b.send_replace(true);
                assert_eq!(lines.next_line().await.unwrap().unwrap(), json!({"revoke": OTHER}).to_string());
                assert!(timeout(Duration::from_millis(20), lines.next_line()).await.is_err());
            };
            tokio::select! {
                result = control_browser(&mut input, &mut commands, &mut approvals, &mut revocations,
                    |service| {
                        assert_eq!(service.service_id, OTHER);
                        let lease = lease_b.clone();
                        async move { Ok(BrowserGrant { service, lease, revoking: false }) }
                    },
                    |id| {
                        assert_eq!(id, ID);
                        a.send_replace(true);
                        async {}
                    }, false) => panic!("control ended: {result:?}"),
                () = step => {},
            }
            drop(input);
            assert!(lines.next_line().await.unwrap().is_none());
        }).await.unwrap();
    }

    #[tokio::test]
    async fn approval_loss_cancels_pending_and_active_bridge_without_losing_sibling() {
        timeout(Duration::from_secs(2), async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (a, lease_a) = tokio::sync::watch::channel(false);
            let (_b, lease_b) = tokio::sync::watch::channel(false);
            let leases = HashMap::from([(ID.to_owned(), lease_a), (OTHER.to_owned(), lease_b)]);
            let mut tasks = JoinSet::new();
            let mut callers = Vec::new();
            let mut peers = Vec::new();
            let (started, pending_started) = oneshot::channel();
            let mut started = Some(started);
            for (id, wait_forever) in [(ID, false), (OTHER, false), (ID, true)] {
                let mut caller = TcpStream::connect(addr).await.unwrap();
                let (socket, _) = listener.accept().await.unwrap();
                let (remote, peer) = tokio::io::duplex(32);
                let leases = leases.clone();
                let started = if wait_forever { started.take() } else { None };
                tasks.spawn(async move {
                    bridge(
                        socket,
                        TOKEN,
                        |id| leases.get(id).cloned(),
                        async move |_| {
                            if let Some(started) = started {
                                started.send(()).unwrap();
                                std::future::pending::<()>().await;
                            }
                            Ok(remote)
                        },
                    )
                    .await
                });
                caller
                    .write_all(format!("{}\n", json!({"token":TOKEN,"serviceId":id})).as_bytes())
                    .await
                    .unwrap();
                if !wait_forever {
                    assert_eq!(caller.read_u8().await.unwrap(), 1);
                }
                callers.push(caller);
                peers.push(peer);
            }
            pending_started.await.unwrap();
            a.send_replace(true);
            for i in [0, 2] {
                assert_eq!(
                    tasks
                        .join_next()
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::PermissionDenied
                );
                assert_eq!(callers[i].read(&mut [0]).await.unwrap(), 0);
                assert_eq!(peers[i].read(&mut [0]).await.unwrap(), 0);
            }
            peers[1].write_all(b"!").await.unwrap();
            assert_eq!(callers[1].read_u8().await.unwrap(), b'!');

            let mut caller = TcpStream::connect(addr).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            caller
                .write_all(format!("{}\n", json!({"token":TOKEN,"serviceId":ID})).as_bytes())
                .await
                .unwrap();
            let result = bridge::<TcpStream>(
                socket,
                TOKEN,
                |id| leases.get(id).cloned(),
                async |_| panic!("revoked open"),
            )
            .await;
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            tasks.shutdown().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires local Node and sibling ddg-plugin-browser checkout"]
    async fn node_service_sdk_uses_real_bridge_with_mock_upstream() {
        timeout(Duration::from_secs(8), async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ddg-plugin-browser/service-sdk.mjs").canonicalize().unwrap();
            let mut node = Command::new("node")
                .args(["--input-type=module", "-e", r#"
                    import { pathToFileURL } from 'node:url';
                    import { once } from 'node:events';
                    const { createServiceBridge } = await import(pathToFileURL(process.argv[1]));
                    let input = '';
                    for await (const chunk of process.stdin) { input += chunk; if (input.endsWith('\n')) break; }
                    const bridge = createServiceBridge(JSON.parse(input));
                    try {
                        const socket = await bridge.sdk.connect({serviceId: bridge.sdk.list()[0].serviceId});
                        const reply = once(socket, 'data');
                        socket.write('ping');
                        if ((await reply)[0].toString() !== 'pong') throw Error('wrong bytes');
                    } finally { bridge.close(); }
                "#])
                .arg(sdk).stdin(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
            let mut input = node.stdin.take().unwrap();
            input.write_all(format!("{}\n", json!({"bridgePort":port,"token":TOKEN,"services":[service(ID, 8080)]})).as_bytes()).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let (_approval, lease) = tokio::sync::watch::channel(false);
            let leases = HashMap::from([(ID.to_owned(), lease)]);
            let (upstream, mut peer) = tokio::io::duplex(64);
            let tunnel = bridge(socket, TOKEN, |id| leases.get(id).cloned(), async move |id| { assert_eq!(id, ID); Ok(upstream) });
            let peer = async move {
                let mut bytes = [0; 4];
                peer.read_exact(&mut bytes).await.unwrap();
                assert_eq!(&bytes, b"ping");
                peer.write_all(b"pong").await.unwrap();
            };
            let (result, (), status) = tokio::join!(tunnel, peer, node.wait());
            result.unwrap();
            assert!(status.unwrap().success());
            drop(input);
        }).await.unwrap();
    }
}
