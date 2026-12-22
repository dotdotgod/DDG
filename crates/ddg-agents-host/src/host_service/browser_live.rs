use super::{HostService, HostState, browser_tabs, conflict, find_tab, icon_room, paths, running_close_target};
use ddg_agents_proto::{
    host::{BrowserAgentRequest, BrowserAgentResult, browser_live::*, browser_tabs::*, runtime_agent},
    rpc::{ErrorKind, RpcError},
    terminal::ForegroundHint,
};
use ddg_agents_transport::service_bridge::BrowserFrame;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{oneshot, watch},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};

mod annotation;
mod bundle;
mod stream;
use bundle::BrowserBundle;
pub(crate) use stream::BrowserStream;
use stream::{StreamScope, StreamSink};

const TIMEOUT: Duration = Duration::from_secs(6);
const MAX_REPLY: u64 = 8 * 1024 * 1024;
const MAX_SDP: usize = 32 * 1024;
const MAX_URL: usize = 2048;

type Authorization = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

async fn bounded_start(
    started_at: Instant,
    start: impl Future<Output = Result<(), RpcError>>,
) -> Result<(), RpcError> {
    if cfg!(ddg_host_browser_embedded) {
        // Leave response time inside the transport's 15-second inner RPC deadline.
        timeout_at(started_at + Duration::from_secs(14), start)
            .await
            .map_err(|_| unavailable())?
    } else {
        start.await
    }
}

#[derive(Clone)]
pub(crate) struct BrowserDelivery {
    epoch: tokio::sync::watch::Receiver<u64>,
    owner: Option<Authorization>,
    stream_ended: Option<watch::Receiver<()>>,
    agent: Option<(Grant, tokio::sync::watch::Receiver<u64>)>,
    observation: Option<(String, String)>, // session token and room for checked observation delivery
}

impl BrowserDelivery {
    pub(crate) fn current(&self, host: &HostService) -> bool {
        matches!(self.epoch.has_changed(), Ok(false))
            && self.owner.as_ref().is_none_or(|live| live())
            && self.stream_ended.as_ref().is_none_or(|end| matches!(end.has_changed(), Ok(false)))
            && self.agent.as_ref().is_none_or(|(grant, admission)| {
                if !matches!(admission.has_changed(), Ok(false)) { return false; }
                let st = host.lock();
                active(&st, grant) && self.observation.as_ref().is_none_or(|(token, room)| {
                    st.tokens.verify(token).is_ok_and(|caller| caller.session_id == grant.session_id
                        && caller.run_generation == grant.run_generation)
                        && find_tab(&st.catalog, &grant.session_id).is_ok_and(|(record, _)| record.id == *room)
                        && st.ops.check_room_delete(room).is_ok()
                })
            })
    }

    // Ending a subscription drops queued frames, but does not revoke an in-flight authorized write.
    pub(crate) async fn invalidated(&mut self) {
        tokio::select! {
            _ = self.epoch.changed() => {},
            _ = async {
                if let Some((grant, admission)) = &mut self.agent {
                    tokio::select! {
                        _ = grant.foreground.changed() => {},
                        _ = admission.changed() => {},
                    }
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
}

#[derive(Default)]
pub(super) struct BrowserLive(HashMap<String, HashMap<String, LiveTab>>, BrowserBundle);

#[derive(Default)]
pub(super) struct BrowserLiveRuntime {
    state: tokio::sync::Mutex<BrowserLive>,
    admission: tokio::sync::watch::Sender<u64>,
}

impl BrowserLiveRuntime {
    pub(super) async fn lock(&self) -> tokio::sync::MutexGuard<'_, BrowserLive> {
        self.state.lock().await
    }
}

#[derive(Clone)]
struct Grant {
    session_id: String,
    run_generation: u64,
    runtime: (&'static str, u32),
    foreground: watch::Receiver<()>,
}

struct Resume {
    revision: u64,
    url: String,
}

#[derive(Default)]
enum Control {
    #[default]
    Detached,
    User,
    Private,
    Agent(Grant),
    Armed(Grant, Option<Resume>),
}

impl Control {
    fn mode(&self) -> BrowserLiveMode {
        match self {
            Self::Detached => BrowserLiveMode::Detached,
            Self::User => BrowserLiveMode::User,
            Self::Private => BrowserLiveMode::Private,
            Self::Agent(_) => BrowserLiveMode::Agent,
            Self::Armed(..) => BrowserLiveMode::Armed,
        }
    }
}

#[derive(Default)]
struct LiveTab {
    operator: Option<u64>,
    operator_live: Option<Authorization>,
    epoch: tokio::sync::watch::Sender<u64>,
    stream_epoch: watch::Sender<u64>, // Arm/disarm can stale RPC results without revoking viewing.
    private_view: bool,
    control: Control,
    worker: Option<Worker>,
    started: bool,
    rtc: bool,
    annotation_owner: Option<annotation::Owner>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerReply {
    #[serde(default)]
    error: Option<String>,
    view: Option<Value>,
    rtc: Option<bool>,
    sdp: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamRecord {
    stream: Value,
}

#[derive(Default)]
struct WorkerOutput {
    closed: bool,
    reply: Option<oneshot::Sender<WorkerReply>>,
    stream: Option<(Arc<StreamSink>, watch::Sender<()>)>,
}

struct Worker {
    child: Child,
    input: Option<ChildStdin>,
    output: Arc<Mutex<WorkerOutput>>,
    reader: JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.reader.abort();
        self.output.lock().unwrap().stream.take();
    }
}

impl Worker {
    async fn start(dir: &Path, node: PathBuf, entry: PathBuf) -> Result<Self, RpcError> {
        let profile = dir.join("profile");
        ddg_agents_os::fs::ensure_private_dir(&profile).map_err(|_| unavailable())?;
        let mut command = Command::new(node);
        if cfg!(ddg_host_browser_embedded) {
            command.env_clear().env("DDG_HOST_BROWSER_EMBEDDED", "1");
        }
        let mut child = command
            .arg(entry)
            .arg("--host")
            .arg(profile)
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| unavailable())?;
        let mut output = BufReader::new(child.stdout.take().ok_or_else(unavailable)?);
        if timeout(TIMEOUT, Self::read(&mut output))
            .await
            .ok()
            .and_then(Result::ok)
            != Some(json!({"ready":true}))
        {
            return Err(unavailable());
        }
        Ok(Self::with_output(child, output))
    }

    fn with_output(mut child: Child, mut stdout: BufReader<ChildStdout>) -> Self {
        let output = Arc::new(Mutex::new(WorkerOutput::default()));
        let shared = output.clone();
        let reader = tokio::spawn(async move {
            while let Ok(record) = Self::read(&mut stdout).await {
                if record.get("stream").is_some() {
                    if let Ok(record) = serde_json::from_value::<StreamRecord>(record) {
                        let sink = shared.lock().unwrap().stream.as_ref().map(|(sink, _)| sink.clone());
                        if let Some(sink) = sink {
                            sink.publish(record.stream);
                        }
                    }
                    continue;
                }
                let Ok(reply) = serde_json::from_value::<WorkerReply>(record) else { break };
                let Some(send) = shared.lock().unwrap().reply.take() else { break };
                let _ = send.send(reply);
            }
            let mut state = shared.lock().unwrap();
            state.closed = true;
            state.reply.take();
            state.stream.take();
        });
        Self { input: child.stdin.take(), child, output, reader }
    }

    fn running(&mut self) -> bool {
        !self.output.lock().unwrap().closed && matches!(self.child.try_wait(), Ok(None))
    }

    async fn read(output: &mut BufReader<ChildStdout>) -> io::Result<Value> {
        let mut line = Vec::new();
        output
            .take(MAX_REPLY)
            .read_until(b'\n', &mut line)
            .await?;
        if line.last() != Some(&b'\n') || line.len() as u64 == MAX_REPLY {
            return Err(io::ErrorKind::InvalidData.into());
        }
        serde_json::from_slice(&line).map_err(io::Error::other)
    }

    async fn exchange(&mut self, request: Value) -> io::Result<WorkerReply> {
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        let (send, receive) = oneshot::channel();
        {
            let mut state = self.output.lock().unwrap();
            if state.closed || state.reply.is_some() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            state.reply = Some(send);
        }
        self.input
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .write_all(&line)
            .await?;
        receive.await.map_err(io::Error::other)
    }

    async fn shutdown(mut self) {
        self.output.lock().unwrap().stream.take();
        self.input.take();
        if timeout(TIMEOUT, self.child.wait()).await.is_err() {
            let _ = self.child.kill().await;
        }
    }
}

impl LiveTab {
    async fn send(&mut self, request: Value, expected: ReplyKind) -> Result<WorkerReply, RpcError> {
        // A cancelled or partial exchange cannot leave this untagged stream reusable.
        let mut worker = self.worker.take().ok_or_else(unavailable)?;
        let result = timeout(TIMEOUT, worker.exchange(request)).await;
        if let Ok(Ok(reply)) = result {
            if reply.error.as_deref() == Some("unavailable") && reply.empty() {
                self.worker = Some(worker);
                return Err(unavailable());
            }
            if reply.error.is_none() && expected.matches(&reply) {
                self.worker = Some(worker);
                return Ok(reply);
            }
        }
        self.rtc = false;
        worker.shutdown().await;
        Err(unavailable())
    }

    async fn stop_stream(&mut self) {
        self.annotation_owner = None;
        let active = self.worker.as_ref().is_some_and(|worker| {
            worker.output.lock().unwrap().stream.take().is_some()
        });
        if active
            && self.send(json!({"view":{"op":"unstream"}}), ReplyKind::Ack).await.is_err()
            && let Some(worker) = self.worker.take()
        {
            self.rtc = false;
            worker.shutdown().await;
        }
    }

    async fn stop_view(&mut self) {
        self.stop_stream().await;
        self.stop_rtc().await;
    }

    async fn start_stream(
        &mut self,
        room_id: String,
        tab_id: String,
        view: Value,
        scope: StreamScope,
    ) -> Result<(WorkerReply, BrowserStream), RpcError> {
        let (sink, lifetime, stream) = StreamSink::new(
            scope, matches!(self.control, Control::Private), room_id, tab_id, BrowserDelivery {
                epoch: self.stream_epoch.subscribe(),
                ..self.delivery(None)
            },
        );
        let worker = self.worker.as_ref().ok_or_else(unavailable)?;
        worker.output.lock().unwrap().stream = Some((Arc::new(sink), lifetime));
        match self.send(json!({"view":view}), ReplyKind::Stream(scope)).await {
            Ok(reply) => Ok((reply, stream)),
            Err(error) => {
                if let Some(worker) = &self.worker {
                    worker.output.lock().unwrap().stream.take();
                    return Err(RpcError::new(ErrorKind::Unavailable, "browser worker rejected screencast (update the browser bundle if outdated)", None));
                }
                Err(error)
            }
        }
    }

    async fn stop_rtc(&mut self) {
        if std::mem::take(&mut self.rtc)
            && self.worker.is_some()
            && self
                .send(json!({"rtc":"stop"}), ReplyKind::Ack)
                .await
                .is_err()
            && let Some(worker) = self.worker.take()
        {
            worker.shutdown().await;
        }
    }

    async fn start(
        &mut self,
        dir: &Path,
        state_dir: &Path,
        bundle: &mut BrowserBundle,
        navigate: Option<&str>,
        authorize: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        if self.worker.as_mut().is_some_and(Worker::running) {
            return Ok(());
        }
        if let Some(worker) = self.worker.take() {
            worker.shutdown().await;
        }
        self.rtc = false;
        let (node, entry) = bundle.resolve(state_dir).await?;
        authorize()?;
        self.worker = Some(Worker::start(dir, node, entry).await?);
        self.started = true;
        if let Some(url) = navigate
            && let Err(error) = self
                .send(
                    json!({"view":{"op":"initialnavigate","url":url}}),
                    ReplyKind::Ack,
                )
                .await
        {
            if let Some(worker) = self.worker.take() {
                worker.shutdown().await;
            }
            return Err(error);
        }
        Ok(())
    }

    fn reply(&self, data: Option<WorkerReply>) -> BrowserLiveReply {
        let (mut view, rtc, sdp) = data.map_or((None, None, None), |r| (r.view, r.rtc, r.sdp));
        if matches!(self.control, Control::Private)
            && let Some(view) = &mut view
        {
            redact_view(view);
        }
        BrowserLiveReply {
            mode: self.control.mode(),
            view,
            rtc,
            sdp,
        }
    }
}

fn redact_view(view: &mut Value) {
    view["url"] = json!("");
    view["title"] = json!("");
    view["tabs"] = json!([]);
}

impl WorkerReply {
    fn empty(&self) -> bool {
        self.view.is_none() && self.rtc.is_none() && self.sdp.is_none()
    }

    fn observation(&self) -> Option<BrowserAgentResult> {
        if self.rtc.is_some() || self.sdp.is_some() { return None; }
        let fields = self.view.as_ref()?.as_object()?;
        if fields.len() != 1 { return None; }
        BrowserAgentResult::deserialize(fields.get("result")?).ok()
    }
}

enum ReplyKind {
    Ack,
    Stream(StreamScope),
    Unstream,
    Annotation { id: u64, revision: u64, kind: annotation::Kind },
    Observation,
    Frame {
        capture_id: Option<u64>,
        rtc: bool,
        size: Option<(u32, u32)>,
    },
    Offer,
}

impl ReplyKind {
    fn matches(&self, reply: &WorkerReply) -> bool {
        match *self {
            Self::Ack | Self::Stream(_) | Self::Unstream => reply.empty(),
            Self::Annotation { id, revision, kind } => annotation::worker_reply(reply, id, revision, kind).is_some(),
            Self::Observation => reply.observation().is_some(),
            Self::Offer => {
                reply.rtc.is_none()
                    && reply.view.is_none()
                    && reply.sdp.as_deref().is_some_and(valid_sdp)
            }
            Self::Frame {
                capture_id,
                rtc,
                size,
            } => {
                reply.sdp.is_none()
                    && reply
                        .view
                        .as_ref()
                        .and_then(|value| {
                            serde_json::from_value::<BrowserFrame>(value.clone()).ok()
                        })
                        .is_some_and(|frame| {
                            frame.capture_id == capture_id
                                && valid_size(frame.width, frame.height)
                                && size.is_none_or(|size| size == (frame.width, frame.height))
                                && valid_target(&frame.target)
                                && frame.tabs.len() <= MAX_BROWSER_TABS
                                && if size.is_none() {
                                    reply.rtc.is_none() && frame.jpeg.is_empty()
                                } else if reply.rtc == Some(true) {
                                    rtc && capture_id.is_some() && frame.jpeg.is_empty()
                                } else {
                                    reply.rtc.is_none() && !frame.jpeg.is_empty()
                                }
                        })
            }
        }
    }
}

fn unavailable() -> RpcError {
    RpcError::new(ErrorKind::Unavailable, "browser live unavailable", None)
}
fn denied() -> RpcError {
    RpcError::permission_denied("browser live control not granted")
}
fn invalid() -> RpcError {
    RpcError::invalid_params("invalid browser live parameters")
}
fn valid_sdp(sdp: &str) -> bool {
    sdp.starts_with("v=0\r\n") && sdp.len() <= MAX_SDP && !sdp.contains('\0')
}
fn valid_url(url: &str) -> bool {
    url.len() <= MAX_URL && browser_tabs::valid_url(url)
}

fn agent_process(st: &HostState, session: &str, generation: u64) -> Option<(&'static str, u32)> {
    let (_, tab) = find_tab(&st.catalog, session).ok()?;
    if !st.term.is_alive()
        || !running_close_target(tab)
        || tab.run_generation != generation
        || tab.plugin_origin.is_some()
        || super::busy(&st.ops, session)
    {
        return None;
    }
    let activity = st.activities.get(session)?;
    let key = runtime_agent(session, generation, Some(activity))?;
    Some((key, activity.foreground.as_ref()?.pid))
}

fn active(st: &HostState, grant: &Grant) -> bool {
    matches!(grant.foreground.has_changed(), Ok(false))
        && agent_process(st, &grant.session_id, grant.run_generation) == Some(grant.runtime)
}

impl HostState {
    pub(super) fn set_browser_foreground(&mut self, id: &str, foreground: Option<ForegroundHint>) -> bool {
        let Some(activity) = self.activities.get_mut(id) else {
            return false;
        };
        if activity.foreground == foreground {
            return false;
        }
        activity.foreground = foreground;
        let generation = activity.run_generation;
        self.revoke_browser_foreground(id, generation);
        true
    }

    pub(super) fn revoke_browser_foreground(&mut self, id: &str, generation: u64) {
        self.expire_browser_pointer_run(id, generation);
        // Closing the watch permanently cancels grants, even if this foreground returns.
        self.ops.browser_live_runs.remove(&(id.into(), generation));
    }
}

fn safe_resume_url(raw: &str) -> Option<url::Url> {
    if !valid_url(raw) || raw.contains(['?', '#', '%']) {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    let sensitive = [
        "auth", "login", "signin", "sign-in", "callback", "sso", "saml", "token", "session",
        "secret", "private", "password",
    ];
    let host = url.host_str()?.trim_end_matches('.');
    if host.split('.').chain(url.path().split('/')).any(|part| {
        let part = part.to_ascii_lowercase();
        sensitive.iter().any(|word| part.contains(word))
    }) {
        return None;
    }
    match url.host()? {
        url::Host::Domain(_) => {
            let (_, suffix) = host.rsplit_once('.')?;
            if [
                "local",
                "localhost",
                "internal",
                "lan",
                "home",
                "onion",
                "test",
                "invalid",
                "example",
            ]
            .contains(&suffix)
            {
                return None;
            }
        }
        url::Host::Ipv4(ip) if public_ip(ip.into()) => {}
        url::Host::Ipv6(ip) if public_ip(ip.into()) => {}
        _ => return None,
    }
    Some(url)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_link_local()
                || ip.is_loopback()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && (b == 0 && c == 0 || b == 88 && c == 99))
                || (a == 198 && matches!(b, 18 | 19))
                || ip == Ipv4Addr::BROADCAST)
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x3fff
        }
    }
}

async fn public_dns(url: &url::Url) -> bool {
    let Some(url::Host::Domain(domain)) = url.host() else {
        return true;
    };
    let port = url.port_or_known_default().unwrap_or(443);
    // Preflight only; an approved fresh GET is not a browser network sandbox.
    timeout(TIMEOUT, tokio::net::lookup_host((domain, port)))
        .await
        .is_ok_and(|result| {
            result.is_ok_and(|mut addrs| {
                addrs.next().is_some_and(|addr| public_ip(addr.ip()))
                    && addrs.all(|addr| public_ip(addr.ip()))
            })
        })
}

fn valid_target(target: &str) -> bool {
    (1..=64).contains(&target.len())
        && target.is_ascii()
        && !target.bytes().any(|b| b.is_ascii_control())
}

fn valid_size(w: u32, h: u32) -> bool {
    (32..=8192).contains(&w) && (32..=8192).contains(&h) && w * h <= 16_777_216
}

fn valid_capture_id(id: u64) -> bool {
    (1..1 << 53).contains(&id)
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum View {
    Stream {
        width: u32,
        height: u32,
        #[serde(rename = "captureId")]
        capture_id: u64,
    },
    Unstream,
    Frame {
        width: u32,
        height: u32,
        #[serde(rename = "captureId")]
        capture_id: Option<u64>,
    },
    Probe {
        width: u32,
        height: u32,
        #[serde(rename = "captureId")]
        capture_id: Option<u64>,
    },
    New,
    Select {
        target: String,
    },
    Close {
        target: String,
    },
    Navigate {
        target: String,
        url: String,
    },
    InitialNavigate {
        url: String,
    },
    Back {
        target: String,
    },
    Forward {
        target: String,
    },
    Reload {
        target: String,
    },
    Click {
        target: String,
        x: f32,
        y: f32,
    },
    Move {
        target: String,
        x: f32,
        y: f32,
    },
    Wheel {
        target: String,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Text {
        target: String,
        text: String,
    },
    Key {
        target: String,
        key: String,
        modifiers: u8,
    },
}

fn validate_view(value: &Value, rtc: bool) -> Result<ReplyKind, RpcError> {
    if serde_json::to_vec(&json!({"view":value}))
        .map_err(|_| invalid())?
        .len()
        + 1
        > 8192
    {
        return Err(invalid());
    }
    let view: View = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let point = |x, y| (0. ..8192.).contains(&x) && (0. ..8192.).contains(&y);
    match view {
        View::Stream { width, height, capture_id }
            if valid_size(width, height) && valid_capture_id(capture_id) =>
        {
            return Ok(ReplyKind::Stream(StreamScope { width, height, capture_id }));
        }
        View::Unstream => return Ok(ReplyKind::Unstream),
        View::Frame {
            width,
            height,
            capture_id,
        }
        | View::Probe {
            width,
            height,
            capture_id,
        } if valid_size(width, height)
            && capture_id.is_none_or(valid_capture_id) =>
        {
            return Ok(ReplyKind::Frame {
                capture_id,
                rtc,
                size: matches!(view, View::Frame { .. }).then_some((width, height)),
            });
        }
        View::New => {}
        View::InitialNavigate { url } if valid_url(&url) => {}
        View::Navigate { target, url } if valid_target(&target) && valid_url(&url) => {}
        View::Back { target }
        | View::Forward { target }
        | View::Reload { target }
        | View::Select { target }
        | View::Close { target }
            if valid_target(&target) => {}
        View::Click { target, x, y } | View::Move { target, x, y }
            if valid_target(&target) && point(x, y) => {}
        View::Wheel {
            target,
            x,
            y,
            dx,
            dy,
        } if valid_target(&target) && point(x, y) && dx.is_finite() && dy.is_finite() => {}
        View::Text { target, text } if valid_target(&target) && text.len() <= 4096 => {}
        View::Key {
            target,
            key,
            modifiers,
        } if valid_target(&target) && !key.is_empty() && key.len() <= 64 && modifiers <= 15 => {}
        _ => return Err(invalid()),
    }
    Ok(ReplyKind::Ack)
}

fn directory(root: &Path, room: &str, tab: &str) -> PathBuf {
    root.join("browser-live")
        .join(room)
        .join(format!("{:x}", Sha256::digest(tab.as_bytes())))
}

fn private_directory(dir: &Path) -> Result<(), RpcError> {
    let room = dir.parent().ok_or_else(unavailable)?;
    for p in [room.parent().ok_or_else(unavailable)?, room, dir] {
        ddg_agents_os::fs::ensure_private_dir(p).map_err(|_| unavailable())?;
    }
    Ok(())
}

fn private_marker(dir: &Path) -> Result<bool, RpcError> {
    match fs::symlink_metadata(dir.join("private")) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(unavailable()),
    }
}

fn saved_current(tab: &BrowserTab) -> Option<&str> {
    tab.history.get(tab.index).map(String::as_str)
}

impl HostService {
    pub(crate) fn browser_live_admission(&self) -> u64 {
        *self.browser_live.admission.borrow()
    }

    pub(super) fn supersede_live_agent(&self) {
        self.browser_live
            .admission
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    fn live_saved(&self, room: &str) -> Result<BrowserTabsState, RpcError> {
        let st = self.lock();
        icon_room(&st.catalog, room)?;
        st.ops.check_room_delete(room)?;
        browser_tabs::read(&self.browser_tabs_path(room))
    }

    fn bind_live_agent(&self, session_id: String, run_generation: u64) -> Result<Grant, RpcError> {
        let mut st = self.lock();
        let runtime = agent_process(&st, &session_id, run_generation).ok_or_else(denied)?;
        let foreground = st.ops.browser_live_runs
            .entry((session_id.clone(), run_generation))
            .or_insert_with(|| watch::channel(()).0)
            .subscribe();
        Ok(Grant { session_id, run_generation, runtime, foreground })
    }

    fn check_live_agent(&self, grant: &Grant) -> Result<(), RpcError> {
        if active(&self.lock(), grant) {
            Ok(())
        } else {
            Err(denied())
        }
    }

    pub(crate) async fn browser_live_op(
        &self,
        params: BrowserLiveParams,
        conn: u64,
        mesh: bool,
        authorize: impl Fn() -> Result<(), RpcError>,
        operator_live: Authorization,
    ) -> Result<(BrowserLiveReply, Option<BrowserDelivery>, Option<BrowserStream>), RpcError> {
        use BrowserLiveOp::*;
        let started_at = Instant::now();
        let BrowserLiveParams {
            room_id,
            tab_id,
            op,
        } = params;
        let mut state = self.browser_live.lock().await;
        authorize()?;
        let saved = self.live_saved(&room_id)?;
        let tab = saved
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .ok_or_else(denied)?;
        let state_dir = &self.paths.state_dir;
        let directory = directory(state_dir, &room_id, &tab_id);
        let BrowserLive(rooms, bundle) = &mut *state;
        let target = rooms.get(&room_id).and_then(|tabs| tabs.get(&tab_id));
        let rebind = target.is_some_and(|live| live.operator == Some(conn) && live.can_view())
            && matches!(&op, View { view } if matches!(validate_view(view, false), Ok(ReplyKind::Stream(_))));
        if rebind {
            for (room, tabs) in rooms.iter_mut() {
                for (id, live) in tabs {
                    if live.operator == Some(conn) && (room != &room_id || id != &tab_id) {
                        live.stop_stream().await;
                    }
                }
            }
        }
        let tabs = rooms.entry(room_id.clone()).or_default();
        if matches!(op, Arm { .. })
            && tabs
                .iter()
                .any(|(id, tab)| id != &tab_id
                    && matches!(&tab.control, Control::Armed(grant, _) if active(&self.lock(), grant)))
        {
            return Err(conflict("another browser handoff is armed in this room"));
        }
        let live = tabs.entry(tab_id.clone()).or_default();
        if live.operator.is_some_and(|owner| owner != conn) {
            return Err(denied());
        }
        if live.operator.is_none()
            && tab.location == BrowserTabLocation::ThisDevice
            && matches!(op, Disarm | Detach)
        {
            let mut reply = live.reply(None);
            reply.mode = BrowserLiveMode::Detached;
            return Ok((reply, None, None));
        }
        let mut data = None;
        let mut stream = None;
        let mut annotation_delivery = None;
        let mut detached = false;
        match op {
            Attach if tab.location == BrowserTabLocation::Host => {
                private_directory(&directory)?;
                if private_marker(&directory)? && !matches!(live.control, Control::Private) {
                    live.invalidate();
                    live.stop_view().await;
                    authorize()?;
                    live.control = Control::Private;
                }
                if matches!(live.control, Control::Agent(ref grant) if !active(&self.lock(), grant))
                {
                    live.control = Control::Detached;
                }
                if !live.worker.as_mut().is_some_and(Worker::running) {
                    bounded_start(started_at, async {
                        // A lost worker must not replay a signed-in/private page or an agent action.
                        let mut navigate = None;
                        if !matches!(live.control, Control::Private | Control::Agent(_))
                            && !live.started
                            && let Some(raw) = saved_current(tab)
                            && let Some(url) = safe_resume_url(raw)
                            && public_dns(&url).await
                        {
                            navigate = Some(raw);
                        }
                        authorize()?;
                        live.start(&directory, state_dir, bundle, navigate, &authorize)
                            .await
                    })
                    .await?;
                }
                live.operator = Some(conn);
                live.operator_live = Some(operator_live);
                if matches!(live.control, Control::Detached) {
                    live.control = Control::User;
                }
            }
            Arm {
                session_id,
                run_generation,
                this_device,
                resume_url,
            } => {
                let grant = self.bind_live_agent(session_id, run_generation)?;
                let resume = if this_device
                    && tab.location == BrowserTabLocation::ThisDevice
                    && matches!(live.control, Control::Detached | Control::Armed(..))
                {
                    let url = resume_url
                        .filter(|url| {
                            saved_current(tab) == Some(url.as_str())
                                && safe_resume_url(url).is_some()
                        })
                        .ok_or_else(|| {
                            conflict("select the saved public URL and re-arm after navigation")
                        })?;
                    if !public_dns(&safe_resume_url(&url).ok_or_else(invalid)?).await {
                        return Err(invalid());
                    }
                    Some(Resume {
                        revision: saved.revision,
                        url,
                    })
                } else if !this_device
                    && resume_url.is_none()
                    && tab.location == BrowserTabLocation::Host
                    && live.operator == Some(conn)
                    && matches!(live.control, Control::User | Control::Armed(_, None))
                {
                    live.stop_rtc().await;
                    if live.worker.is_none() {
                        return Err(unavailable());
                    }
                    None
                } else {
                    return Err(denied());
                };
                authorize()?;
                self.check_live_agent(&grant)?;
                live.invalidate_replies();
                live.operator = Some(conn);
                live.operator_live = Some(operator_live);
                live.control = Control::Armed(grant, resume);
            }
            op => {
                if live.operator != Some(conn)
                    && !(matches!(op, Close) && tab.location == BrowserTabLocation::Host)
                {
                    return Err(denied());
                }
                match op {
                    Detach => {
                        live.disconnect(true).await;
                        detached = true;
                    }
                    Close => {
                        live.invalidate();
                        live.rtc = false;
                        if let Some(worker) = live.worker.take() {
                            worker.shutdown().await;
                        }
                        live.operator = None;
                        live.operator_live = None;
                        live.private_view = false;
                        live.control = Control::Detached;
                        live.started = false;
                    }
                    User | Private => {
                        if tab.location != BrowserTabLocation::Host {
                            return Err(denied());
                        }
                        if matches!(op, User) && matches!(live.control, Control::User | Control::Armed(_, None)) {
                            live.invalidate_replies();
                            live.stop_rtc().await;
                        } else {
                            live.invalidate();
                            live.stop_view().await;
                        }
                        authorize()?;
                        private_directory(&directory)?;
                        let marker = directory.join("private");
                        if matches!(op, Private) {
                            paths::write_atomic(&marker, b"private\n")
                                .map_err(|_| unavailable())?;
                            live.control = Control::Private;
                            live.private_view = true;
                        } else {
                            match fs::remove_file(marker) {
                                Ok(()) => {}
                                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                                Err(_) => return Err(unavailable()),
                            }
                            live.control = Control::User;
                            live.private_view = false;
                        }
                        bounded_start(
                            started_at,
                            live.start(&directory, state_dir, bundle, None, &authorize),
                        )
                        .await?;
                    }
                    Agent {
                        session_id,
                        run_generation,
                    } => {
                        if !matches!(live.control, Control::User) {
                            return Err(denied());
                        }
                        let grant = self.bind_live_agent(session_id, run_generation)?;
                        live.invalidate();
                        live.stop_view().await;
                        authorize()?;
                        self.check_live_agent(&grant)?;
                        if live.worker.is_none() {
                            return Err(unavailable());
                        }
                        self.supersede_live_agent();
                        live.control = Control::Agent(grant);
                    }
                    Disarm if matches!(live.control, Control::Armed(..)) => {
                        live.invalidate_replies();
                        live.stop_rtc().await;
                        if tab.location == BrowserTabLocation::ThisDevice {
                            live.control = Control::Detached;
                            live.operator = None;
                            live.operator_live = None;
                        } else {
                            live.control = Control::User;
                        }
                    }
                    View { view } if live.can_view() => {
                        let kind = validate_view(&view, live.rtc && mesh)?;
                        authorize()?;
                        match kind {
                            ReplyKind::Stream(scope) => {
                                let (reply, subscription) = live.start_stream(room_id, tab_id, view, scope).await?;
                                data = Some(reply);
                                stream = Some(subscription);
                            }
                            ReplyKind::Unstream => live.stop_stream().await,
                            _ => data = Some(live.send(json!({"view":view}), kind).await?),
                        }
                    }
                    Annotation { session_id, run_generation, foreground_pid, capture_id, action }
                        if tab.location == BrowserTabLocation::Host && matches!(live.control, Control::User) =>
                    {
                        let (reply, guard) = self.live_annotation(live, &room_id, session_id, run_generation,
                            foreground_pid, capture_id, action, &authorize).await?;
                        data = Some(reply);
                        annotation_delivery = Some(guard);
                    }
                    Offer
                        if mesh && live.can_view() && !matches!(live.control, Control::Private) =>
                    {
                        live.invalidate();
                        live.stop_view().await;
                        authorize()?;
                        // Mark before I/O so a failed negotiation cannot leave an untracked peer.
                        live.rtc = true;
                        let reply = live.send(json!({"rtc":"offer"}), ReplyKind::Offer).await;
                        if reply.is_err() {
                            live.stop_rtc().await;
                        }
                        data = Some(reply?);
                    }
                    Answer { sdp } if mesh && live.rtc && live.can_view() && valid_sdp(&sdp) => {
                        authorize()?;
                        let reply = live
                            .send(json!({"rtc":"answer","sdp":sdp}), ReplyKind::Ack)
                            .await;
                        if reply.is_err() {
                            live.stop_rtc().await;
                        }
                        reply?;
                    }
                    Stop => {
                        live.invalidate();
                        live.stop_view().await;
                    }
                    _ => return Err(denied()),
                }
            }
        }
        authorize()?;
        let delivery = if let Some(stream) = &stream {
            // Serialize the start ack under hard authorization, not the outgoing frame slot's lifetime.
            Some(BrowserDelivery { stream_ended: None, ..stream.delivery.clone() })
        } else {
            annotation_delivery.or_else(|| data.as_ref().map(|_| live.delivery(None)))
        };
        let mut reply = live.reply(data);
        if detached {
            reply.mode = BrowserLiveMode::Detached;
        }
        Ok((reply, delivery, stream))
    }

    pub(crate) async fn browser_live_disconnect(&self, conn: u64, transfer: impl Fn() -> bool) {
        let mut state = self.browser_live.lock().await;
        let BrowserLive(rooms, bundle) = &mut *state;
        for (room, tabs) in rooms {
            for (tab_id, live) in tabs
                .iter_mut()
                .filter(|(_, live)| live.operator == Some(conn))
            {
                let previous = live.disconnect(transfer()).await;
                if let Control::Armed(grant, resume) = previous
                    && transfer()
                {
                    if let Some(resume) = resume {
                        let dir = directory(&self.paths.state_dir, room, tab_id);
                        let allowed = || {
                            self.check_promotion(room, tab_id, &grant, &resume, false, &transfer)
                        };
                        if let Some(url) = safe_resume_url(&resume.url)
                            && allowed().is_ok()
                            && public_dns(&url).await
                            && transfer()
                            && private_directory(&dir).is_ok()
                            && matches!(private_marker(&dir), Ok(false))
                            && bounded_start(
                                Instant::now(),
                                live.start(&dir, &self.paths.state_dir, bundle, None, allowed),
                            )
                            .await
                            .is_ok()
                        {
                            if allowed().is_ok()
                                && live
                                    .send(
                                        json!({"view":{"op":"initialnavigate","url":resume.url}}),
                                        ReplyKind::Ack,
                                    )
                                    .await
                                    .is_ok()
                                && self
                                    .check_promotion(room, tab_id, &grant, &resume, true, &transfer)
                                    .is_ok()
                            {
                                self.supersede_live_agent();
                                live.control = Control::Agent(grant);
                            } else if let Some(worker) = live.worker.take() {
                                worker.shutdown().await;
                            }
                        }
                    } else if live.worker.is_some() && self.check_live_agent(&grant).is_ok() {
                        self.supersede_live_agent();
                        live.control = Control::Agent(grant);
                    }
                }
            }
        }
    }

    fn check_promotion(
        &self,
        room: &str,
        tab_id: &str,
        grant: &Grant,
        resume: &Resume,
        commit: bool,
        authorize: impl Fn() -> bool,
    ) -> Result<(), RpcError> {
        let st = self.lock();
        icon_room(&st.catalog, room)?;
        st.ops.check_room_delete(room)?;
        if !authorize() || !active(&st, grant) {
            return Err(denied());
        }
        let path = self.browser_tabs_path(room);
        let mut saved = browser_tabs::read(&path)?;
        if saved.revision != resume.revision {
            return Err(conflict("browser tabs changed; re-arm handoff"));
        }
        let tab = saved
            .tabs
            .iter_mut()
            .find(|tab| {
                tab.id == tab_id
                    && tab.location == BrowserTabLocation::ThisDevice
                    && saved_current(tab) == Some(&resume.url)
            })
            .ok_or_else(denied)?;
        if commit {
            tab.location = BrowserTabLocation::Host;
            browser_tabs::save(
                &path,
                BrowserTabsSaveParams {
                    room_id: room.into(),
                    revision: resume.revision,
                    tabs: saved.tabs,
                },
                || {
                    if authorize() { Ok(()) } else { Err(denied()) }
                },
            )?;
        }
        Ok(())
    }

    pub(crate) async fn browser_live_agent(
        &self,
        params: BrowserLiveAgentParams,
        admission: u64,
        check_live: impl Fn() -> bool,
    ) -> Result<(BrowserLiveAgentReply, BrowserDelivery), RpcError> {
        let mut state = self.browser_live.lock().await;
        let saved = self.live_saved(&params.room_id)?;
        if !saved
            .tabs
            .iter()
            .any(|tab| tab.id == params.tab_id && tab.location == BrowserTabLocation::Host)
        {
            return Err(denied());
        }
        let live = state
            .0
            .get_mut(&params.room_id)
            .and_then(|room| room.get_mut(&params.tab_id))
            .ok_or_else(denied)?;
        let Control::Agent(grant) = &live.control else {
            return Err(denied());
        };
        let grant = grant.clone();
        let admission_epoch = self.browser_live.admission.subscribe();
        let agent_delivery = || (grant.clone(), admission_epoch.clone());
        let owner = live.operator_live.clone();
        let observation = params.action.observation();
        if observation.as_ref().is_some_and(|request| !request.valid()) { return Err(invalid()); }
        let check = || {
            let st = self.lock();
            let caller = st.tokens.verify(&params.session_token)?;
            if !check_live()
                || self.browser_live_admission() != admission
                || owner.as_ref().is_some_and(|live| !live())
                || caller.session_id != grant.session_id
                || caller.run_generation != grant.run_generation
                || !active(&st, &grant)
                || observation.is_some() && !find_tab(&st.catalog, &grant.session_id)
                    .is_ok_and(|(room, _)| room.id == params.room_id)
            {
                return Err(denied());
            }
            Ok(())
        };
        check()?;
        let width = 1024;
        let height = 768;
        let reply = live
            .send(
                json!({"view":{"op":"probe","width":width,"height":height}}),
                ReplyKind::Frame {
                    capture_id: None,
                    rtc: false,
                    size: None,
                },
            )
            .await?;
        check()?;
        let frame: BrowserFrame = serde_json::from_value(reply.view.ok_or_else(unavailable)?)
            .map_err(|_| unavailable())?;
        use BrowserLiveAgentAction::*;
        let target = &frame.target;
        if let Some(request) = &observation {
            check()?;
            let reply = live.send(json!({"observe":{"target":target,"request":request}}), ReplyKind::Observation).await?;
            check()?;
            let result = reply.observation().ok_or_else(unavailable)?
                .checked(matches!(request, BrowserAgentRequest::Screenshot {}));
            let guard = BrowserDelivery {
                observation: Some((params.session_token.clone(), params.room_id.clone())),
                ..live.delivery(Some(agent_delivery()))
            };
            return Ok((BrowserLiveAgentReply::Observation { result: json!(result) }, guard));
        }
        let view = match params.action {
            Probe => {
                return Ok((
                    BrowserLiveAgentReply::Probe {
                        origin: browser_tabs::valid_url(&frame.url)
                            .then(|| url::Url::parse(&frame.url).ok())
                            .flatten()
                            .map(|url| url.origin().ascii_serialization()),
                        width: frame.width,
                        height: frame.height,
                    },
                    live.delivery(Some(agent_delivery())),
                ));
            }
            Navigate { url } => json!({"op":"navigate","target":target,"url":url}),
            Click { x, y }
                if (0. ..frame.width as f32).contains(&x)
                    && (0. ..frame.height as f32).contains(&y) =>
            {
                json!({"op":"click","target":target,"x":x,"y":y})
            }
            Text { text } if (BrowserAgentRequest::Text { text: text.clone() }).valid() => {
                json!({"op":"text","target":target,"text":text})
            }
            Key { key } if (BrowserAgentRequest::Key { key: key.clone() }).valid() => {
                json!({"op":"key","target":target,"key":key,"modifiers":0})
            }
            Scroll { dx, dy } if (BrowserAgentRequest::Scroll { dx, dy }).valid() => {
                json!({"op":"wheel","target":target,"x":frame.width/2,"y":frame.height/2,"dx":dx,"dy":dy})
            }
            _ => return Err(invalid()),
        };
        let kind = validate_view(&view, false)?;
        check()?;
        live.send(json!({"view":view}), kind).await?;
        check()?;
        Ok((
            BrowserLiveAgentReply::Applied { applied: true },
            live.delivery(Some(agent_delivery())),
        ))
    }

    pub(crate) async fn browser_tabs_save_live(
        &self,
        params: BrowserTabsSaveParams,
        conn: u64,
        authorize: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<BrowserTabsState, RpcError> {
        let mut state = self.browser_live.lock().await;
        let room = params.room_id.clone();
        let previous = self.live_saved(&room)?;
        for old in &previous.tabs {
            let next = params.tabs.iter().find(|tab| tab.id == old.id);
            if next == Some(old) {
                continue;
            }
            if state
                .0
                .get(&room)
                .and_then(|tabs| tabs.get(&old.id))
                .is_some_and(|live| {
                    live.operator.map_or(
                        matches!(live.control, Control::Agent(_) | Control::Private),
                        |id| id != conn,
                    )
                })
                || (next.is_some()
                    && private_marker(&directory(&self.paths.state_dir, &room, &old.id))?)
            {
                return Err(denied());
            }
        }
        let saved = self.browser_tabs_save(params, authorize)?;
        let removed = previous.tabs.iter().filter(|old| {
            !saved.tabs.iter().any(|tab| {
                tab.id == old.id && tab.location == old.location && tab.profile == old.profile
            })
        });
        if let Some(tabs) = state.0.get_mut(&room) {
            for old in removed.clone() {
                if let Some(live) = tabs.get(&old.id) {
                    live.invalidate();
                }
            }
            for live in tabs.values_mut() {
                if let Control::Armed(_, resume) = &live.control {
                    if resume.is_some() {
                        live.invalidate();
                        live.operator = None;
                        live.operator_live = None;
                        live.control = Control::Detached;
                    } else {
                        live.invalidate_replies();
                        live.control = Control::User;
                    }
                    live.stop_rtc().await;
                }
            }
        }
        for old in removed {
            state.remove(self, &room, &old.id).await;
        }
        Ok(saved)
    }
}

impl BrowserLive {
    async fn remove(&mut self, host: &HostService, room: &str, tab: &str) {
        if let Some(mut live) = self.0.get_mut(room).and_then(|tabs| tabs.remove(tab)) {
            live.invalidate();
            if let Some(worker) = live.worker.take() {
                worker.shutdown().await;
            }
        }
        remove_directory(host, &directory(&host.paths.state_dir, room, tab));
    }

    pub(super) async fn remove_room(&mut self, host: &HostService, room: &str) {
        if let Some(tabs) = self.0.get(room) {
            for live in tabs.values() {
                live.invalidate();
            }
            let ids = tabs.keys().cloned().collect::<Vec<_>>();
            for tab in ids {
                self.remove(host, room, &tab).await;
            }
        }
        self.0.remove(room);
        remove_directory(host, &host.paths.state_dir.join("browser-live").join(room));
    }
}

fn remove_directory(host: &HostService, path: &Path) {
    if fs::remove_dir_all(path).is_err_and(|error| error.kind() != io::ErrorKind::NotFound) {
        host.audit("browser_live_cleanup_failed", "browser-live");
    }
}

impl LiveTab {
    fn can_view(&self) -> bool {
        matches!(self.control, Control::User | Control::Armed(_, None))
            || matches!(self.control, Control::Private) && self.private_view
    }

    fn invalidate(&self) {
        self.invalidate_replies();
        self.stream_epoch.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    fn invalidate_replies(&self) {
        self.epoch
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    fn delivery(
        &self,
        agent: Option<(Grant, tokio::sync::watch::Receiver<u64>)>,
    ) -> BrowserDelivery {
        BrowserDelivery {
            epoch: self.epoch.subscribe(),
            owner: self.operator_live.clone(),
            stream_ended: None,
            agent,
            observation: None,
        }
    }

    async fn disconnect(&mut self, preserve_agent: bool) -> Control {
        self.invalidate();
        self.stop_view().await;
        self.operator = None;
        self.operator_live = None;
        self.private_view = false;
        match self.control {
            Control::Private | Control::Agent(_)
                if preserve_agent || matches!(self.control, Control::Private) =>
            {
                Control::Detached
            }
            _ => std::mem::take(&mut self.control),
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests;
