use super::*;
use crate::{NativeConnection, client::BrowserStreamSubscription};
use ddg_agents_proto::{
    host::browser_live::{BrowserLiveMode, BrowserLiveOp, BrowserLiveParams, BrowserLiveReply},
    rpc::RpcError,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};

#[derive(Clone)]
pub struct LiveTab {
    pub connection: NativeConnection,
    pub room_id: String,
    pub tab_id: String,
}

impl LiveTab {
    pub async fn call(&self, op: BrowserLiveOp) -> Result<BrowserLiveReply, RpcError> {
        self.connection
            .browser_live_rpc(BrowserLiveParams {
                room_id: self.room_id.clone(),
                tab_id: self.tab_id.clone(),
                op,
            })
            .await
    }
}

#[derive(Clone, Copy, Default)]
pub struct LiveStatus {
    pub mode: LiveMode,
    pub viewable: bool,
    pub busy: bool,
    pub rtc: bool,
    pub error: Option<&'static str>,
    pub completed: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LiveMode {
    #[default]
    Detached,
    User,
    Private,
    Agent,
    Armed,
}

impl From<BrowserLiveMode> for LiveMode {
    fn from(mode: BrowserLiveMode) -> Self { (&mode).into() }
}

impl From<&BrowserLiveMode> for LiveMode {
    fn from(mode: &BrowserLiveMode) -> Self {
        match mode {
            BrowserLiveMode::Detached => Self::Detached,
            BrowserLiveMode::User => Self::User,
            BrowserLiveMode::Private => Self::Private,
            BrowserLiveMode::Agent => Self::Agent,
            BrowserLiveMode::Armed => Self::Armed,
        }
    }
}

pub struct LiveControl {
    pub tab: LiveTab,
    pub status: watch::Receiver<LiveStatus>,
    operations: mpsc::Sender<(u64, BrowserLiveOp)>,
    sequence: u64,
}

impl LiveControl {
    pub fn submit(&mut self, op: BrowserLiveOp) -> Option<u64> {
        let next = self.sequence.checked_add(1)?;
        self.operations.try_send((next, op)).ok()?;
        self.sequence = next;
        Some(next)
    }
}

pub fn host_view(
    tab: LiveTab,
    mesh: bool,
    stop: oneshot::Receiver<()>,
    commands: BrowserCommands,
) -> (LiveControl, impl Future<Output = ()> + Send + 'static) {
    host_view_with_annotations(tab, mesh, stop, commands, false)
}

pub fn host_view_with_annotations(
    tab: LiveTab,
    mesh: bool,
    stop: oneshot::Receiver<()>,
    commands: BrowserCommands,
    annotation: bool,
) -> (LiveControl, impl Future<Output = ()> + Send + 'static) {
    let (tx, status) = watch::channel(LiveStatus {
        busy: true,
        ..Default::default()
    });
    let (operations, rx) = mpsc::channel(1);
    let (stream_tx, stream_requests) = watch::channel(Arc::<[u8]>::from([]));
    *commands.host_view_requests.lock().unwrap() = Some(stream_tx);
    let worker = run(tab.clone(), mesh, stop, commands, tx, rx, stream_requests, annotation);
    (
        LiveControl {
            tab,
            status,
            operations,
            sequence: 0,
        },
        worker,
    )
}

async fn run(
    tab: LiveTab,
    mesh: bool,
    stop: oneshot::Receiver<()>,
    mut commands: BrowserCommands,
    status: watch::Sender<LiveStatus>,
    mut ops: mpsc::Receiver<(u64, BrowserLiveOp)>,
    mut stream_requests: watch::Receiver<Arc<[u8]>>,
    annotation: bool,
) {
    let mut receiver = None;
    let mut stream: Option<BrowserStreamSubscription> = None;
    let result = tokio::select! {
        biased;
        _ = tab.connection.wait_disconnected() => false,
        _ = stop => true,
        result = async {
            let mut current = match tab.call(BrowserLiveOp::Attach).await {
                Ok(reply) => {
                    let mode = LiveMode::from(&reply.mode);
                    LiveStatus { mode, viewable: matches!(mode, LiveMode::User | LiveMode::Armed), ..Default::default() }
                }
                Err(_) => {
                    status.send_replace(LiveStatus { error: Some("Could not attach Host browser"), ..Default::default() });
                    return true;
                }
            };
            status.send_replace(current);
            loop {
                tokio::select! {
                    biased;
                    Some((sequence, op)) = ops.recv() => {
                        let rtc_op = matches!(op, BrowserLiveOp::Offer | BrowserLiveOp::Stop);
                        status.send_replace(LiveStatus { busy: true, viewable: false, error: None, ..current });
                        invalidate(&commands);
                        // Arm/Disarm can preserve Host view authority, so dropping the local
                        // subscription alone would leave the compositor sending hidden frames.
                        let stream_stopped = stop_stream(&tab, &mut stream).await;
                        while commands.view.try_recv().is_ok() {}
                        let was_rtc = current.rtc;
                        retire_receiver(&mut receiver).await;
                        current.rtc = false;
                        current.error = (!stream_stopped).then_some(STREAM_STOP_ERROR);
                        if matches!(op, BrowserLiveOp::Offer) {
                            if mesh && current.viewable && current.mode != LiveMode::Private {
                                receiver = RtcReceiver::spawn().ok();
                                if let Some(peer) = receiver.as_mut() && peer.connect(&tab).await.is_ok() {
                                    current.rtc = true;
                                } else {
                                    reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                                    current.error = Some("WebRTC unavailable; using inline frames");
                                }
                            }
                        } else {
                            // Host stops RTC before applying ownership changes. On a failed
                            // transition, stop explicitly rather than retaining a stale receiver.
                            let allow_private = matches!(op, BrowserLiveOp::Private)
                                || current.mode == LiveMode::Private && current.viewable;
                            match tab.call(op).await {
                                Ok(reply) => {
                                    current.mode = reply.mode.into();
                                    current.viewable = matches!(current.mode, LiveMode::User | LiveMode::Armed)
                                        || current.mode == LiveMode::Private && allow_private;
                                }
                                Err(_) if rtc_op => {
                                    current.error = Some("Could not stop WebRTC");
                                }
                                Err(_) => {
                                    current.viewable = false;
                                    current.error = Some("Host browser change was not acknowledged; take control again or retry");
                                    if was_rtc { let _ = tab.call(BrowserLiveOp::Stop).await; }
                                }
                            }
                        }
                        while commands.view.try_recv().is_ok() {}
                        current.completed = sequence;
                        status.send_replace(current);
                    }
                    Ok(()) = stream_requests.changed() => {
                        commands.frames.send_modify(|slot| slot.frame = None);
                        let command = stream_requests.borrow_and_update().clone();
                        let Some(view) = operator_view(&command) else { continue; };
                        if view["op"] == "unstream" {
                            if !stop_stream(&tab, &mut stream).await {
                                current.error = Some(STREAM_STOP_ERROR);
                                status.send_replace(current);
                            }
                            continue;
                        }
                        if !current.viewable { continue; }
                        let Ok(order) = tab.connection.lock_browser_stream().await else { continue; };
                        if !matches!(stream_requests.has_changed(), Ok(false)) || !ops.is_empty() { continue; }
                        let private = current.mode == LiveMode::Private;
                        let Some(scope) = stream_scope(&view) else { continue; };
                        let Ok(subscription) = tab.connection.register_browser_stream(&tab.room_id, &tab.tab_id, scope, private) else { continue; };
                        stream = Some(subscription);
                        // The subscription may already have one frame when the matching ack arrives.
                        // Do not read it until the ack authorizes this mode and exact start request.
                        match tab.call(BrowserLiveOp::View { view }).await {
                            Ok(reply) => {
                                let authorized = view_mode_matches(private, &reply.mode);
                                reconcile_mode(&mut current, &reply.mode, &commands, &status);
                                if !authorized || reply.view.is_some() || reply.rtc.is_some() || reply.sdp.is_some() {
                                    if let Some(subscription) = stream.take() {
                                        tab.connection.abandon_browser_stream(&order, subscription);
                                    }
                                    current.error = Some("Invalid Host Browser stream acknowledgement");
                                    status.send_replace(current);
                                } else if current.error == Some(STREAM_START_ERROR) {
                                    current.error = None;
                                    status.send_replace(current);
                                }
                            }
                            Err(_) => {
                                if let Some(subscription) = stream.take() {
                                    tab.connection.abandon_browser_stream(&order, subscription);
                                }
                                current.error = Some(STREAM_START_ERROR);
                                status.send_replace(current);
                            }
                        }
                    }
                    Some(record) = commands.view.recv() => {
                        if !current.viewable { continue; }
                        let Some(view) = operator_view(&record.bytes) else { continue; };
                        let call = tab.call(BrowserLiveOp::View { view: view.clone() });
                        tokio::pin!(call);
                        let reply = loop {
                            tokio::select! {
                                biased;
                                reply = &mut call => break reply,
                                frame = next_stream_frame(&mut stream), if stream.is_some() => {
                                    publish_stream_frame(frame, &mut stream, &tab, &ops, &stream_requests, &commands, annotation, current.mode);
                                }
                            }
                        };
                        if !ops.is_empty() { continue; }
                        let legacy_capture = matches!(view["op"].as_str(), Some("frame" | "probe"));
                        if !legacy_capture && let Ok(reply) = &reply {
                            reconcile_mode(&mut current, &reply.mode, &commands, &status);
                            if !current.viewable { stream.take(); }
                        }
                        // An immediately ready reply and continuous input must not starve the frame slot.
                        if stream.as_ref().is_some_and(|s| s.frames.has_changed().unwrap_or(true)) {
                            let frame = next_stream_frame(&mut stream).await;
                            publish_stream_frame(frame, &mut stream, &tab, &ops, &stream_requests, &commands, annotation, current.mode);
                        }
                        let Ok(mut reply) = reply else {
                            if !legacy_capture {
                                current.error = Some("Host browser action was not acknowledged; it was not retried");
                                status.send_replace(current);
                            }
                            if receiver.is_some() {
                                retire_receiver(&mut receiver).await;
                                let _ = tab.call(BrowserLiveOp::Stop).await;
                                current.rtc = false;
                                status.send_replace(current);
                            }
                            continue;
                        };
                        if !legacy_capture {
                            if reply.view.is_some() || reply.rtc.is_some() || reply.sdp.is_some() {
                                if reply.rtc.is_some() {
                                    reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                                }
                                current.error = Some("Invalid Host browser action acknowledgement; it was not retried");
                                status.send_replace(current);
                            }
                            continue;
                        }
                        if reply.rtc == Some(true) {
                            let Some(capture) = rtc_capture_id(&reply, &view) else {
                                reconcile_mode(&mut current, &reply.mode, &commands, &status);
                                reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                                continue;
                            };
                            if let Some(jpeg) = read_rtc(receiver.as_mut(), capture).await {
                                if let Some(frame) = reply.view.as_mut() { frame["jpeg"] = json!(jpeg); }
                            } else {
                                if !reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await
                                    || !ops.is_empty() || !current.viewable { continue; }
                                let Ok(inline) = tab.call(BrowserLiveOp::View { view: view.clone() }).await else { continue; };
                                if inline.rtc.is_some() {
                                    reconcile_mode(&mut current, &inline.mode, &commands, &status);
                                    reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                                    continue;
                                }
                                reply = inline;
                            }
                        } else if view["op"] == "frame" && receiver.as_mut().is_some_and(RtcReceiver::missed_frame) {
                            reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                        }
                        if ops.is_empty() && tab.connection.is_current()
                            && let Some(frame) = checked_frame(&mut reply, &view, current.mode == LiveMode::Private)
                        {
                            commands.frames.send_modify(|slot| slot.frame = Some(Arc::new(frame)));
                        }
                        reconcile_mode(&mut current, &reply.mode, &commands, &status);
                        if !current.viewable { stream.take(); }
                        if !current.viewable && receiver.is_some() {
                            reset_rtc(&tab, &mut receiver, &mut current, &commands, &status).await;
                        }
                    }
                    frame = next_stream_frame(&mut stream), if stream.is_some() => {
                        publish_stream_frame(frame, &mut stream, &tab, &ops, &stream_requests, &commands, annotation, current.mode);
                    }
                    else => return true,
                }
            }
        } => result,
    };
    invalidate(&commands);
    if !result {
        status.send_replace(LiveStatus {
            error: Some("Host browser disconnected"),
            ..Default::default()
        });
    }
    if result { stop_stream(&tab, &mut stream).await; }
    retire_receiver(&mut receiver).await;
    // Do not send Detach on shutdown: it would disarm the approved EOF handoff.
}

const STREAM_START_ERROR: &str = "Could not start Host Browser stream; an older Host needs an update";
const STREAM_STOP_ERROR: &str = "Could not stop Host Browser stream";

async fn stop_stream(tab: &LiveTab, stream: &mut Option<BrowserStreamSubscription>) -> bool {
    let Some(subscription) = stream.take() else { return true; };
    let Ok(_order) = tab.connection.lock_browser_stream().await else { return false; };
    let registered = subscription.registered();
    drop(subscription);
    !registered || tab.call(BrowserLiveOp::View { view: json!({"op":"unstream"}) }).await.is_ok()
}

fn publish_stream_frame(
    frame: Option<Arc<BrowserFrame>>,
    stream: &mut Option<BrowserStreamSubscription>,
    tab: &LiveTab,
    ops: &mpsc::Receiver<(u64, BrowserLiveOp)>,
    requests: &watch::Receiver<Arc<[u8]>>,
    commands: &BrowserCommands,
    annotation: bool,
    mode: LiveMode,
) {
    if let Some(frame) = frame {
        if tab.connection.is_current() && ops.is_empty() && matches!(requests.has_changed(), Ok(false)) {
            let frame = operator_stream_frame(frame, annotation, mode);
            commands.frames.send_modify(|slot| slot.frame = Some(frame));
        }
    } else {
        stream.take();
        invalidate(commands);
    }
}

fn operator_stream_frame(mut frame: Arc<BrowserFrame>, annotation: bool, mode: LiveMode) -> Arc<BrowserFrame> {
    if frame.annotation_revision.is_some() && !(annotation && mode == LiveMode::User) {
        Arc::make_mut(&mut frame).annotation_revision = None;
    }
    frame
}

fn stream_scope(view: &serde_json::Value) -> Option<(u32, u32, u64)> {
    Some((view["width"].as_u64()?.try_into().ok()?, view["height"].as_u64()?.try_into().ok()?, view["captureId"].as_u64()?))
}

async fn next_stream_frame(
    subscription: &mut Option<BrowserStreamSubscription>,
) -> Option<Arc<BrowserFrame>> {
    let subscription = subscription.as_mut()?;
    subscription.frames.changed().await.ok()?;
    let frame = subscription.frames.borrow_and_update().clone();
    subscription.registered().then_some(frame).flatten()
}

async fn reset_rtc(
    tab: &LiveTab,
    receiver: &mut Option<RtcReceiver>,
    current: &mut LiveStatus,
    commands: &BrowserCommands,
    status: &watch::Sender<LiveStatus>,
) -> bool {
    retire_receiver(receiver).await;
    current.rtc = false;
    current.error = Some("WebRTC frame unavailable; using inline frames");
    status.send_replace(*current);
    match tab.call(BrowserLiveOp::Stop).await {
        Ok(reply) => {
            reconcile_mode(current, &reply.mode, commands, status);
            true
        }
        Err(_) => false,
    }
}

async fn retire_receiver(receiver: &mut Option<RtcReceiver>) {
    if let Some(peer) = receiver.as_mut() {
        peer.input.take();
        if let Some(child) = peer.child.as_mut() {
            wait_receiver(child).await;
        }
        peer.child.take();
    }
    receiver.take();
}

async fn wait_receiver(child: &mut Child) {
    if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

fn invalidate(commands: &BrowserCommands) {
    commands.frames.send_modify(|slot| {
        slot.invalidations = slot.invalidations.wrapping_add(1);
        slot.frame = None;
    });
}

fn operator_view(bytes: &[u8]) -> Option<serde_json::Value> {
    let view = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("view")?
        .clone();
    matches!(
        view["op"].as_str()?,
        "stream"
            | "unstream"
            | "frame"
            | "probe"
            | "new"
            | "select"
            | "close"
            | "navigate"
            | "back"
            | "forward"
            | "reload"
            | "click"
            | "move"
            | "wheel"
            | "text"
            | "key"
    )
    .then_some(view)
}

fn reconcile_mode(
    current: &mut LiveStatus,
    reply: &BrowserLiveMode,
    commands: &BrowserCommands,
    status: &watch::Sender<LiveStatus>,
) {
    let mode = LiveMode::from(reply);
    if current.mode == mode {
        return;
    }
    if current.mode == LiveMode::Armed && mode == LiveMode::User {
        current.error = Some("Browser tabs changed. Review and re-arm handoff if needed.");
    } else {
        current.viewable = false;
        current.rtc = false;
        invalidate(commands);
    }
    current.mode = mode;
    status.send_replace(*current);
}

fn checked_frame(
    reply: &mut BrowserLiveReply,
    request: &serde_json::Value,
    private: bool,
) -> Option<BrowserFrame> {
    let probe = request["op"] == "probe";
    if !probe && request["op"] != "frame" {
        return None;
    }
    let frame: BrowserFrame = serde_json::from_value(reply.view.take()?).ok()?;
    if reply.sdp.is_some()
        || frame.capture_id != request["captureId"].as_u64()
        || frame.jpeg.is_empty() != probe
        || !view_mode_matches(private, &reply.mode)
    {
        return None;
    }
    check_browser_frame(redact_frame(frame, private, false))
}

fn view_mode_matches(private: bool, mode: &BrowserLiveMode) -> bool {
    matches!((private, mode), (true, BrowserLiveMode::Private) | (false, BrowserLiveMode::User | BrowserLiveMode::Armed))
}

pub(crate) fn checked_stream_frame(
    frame: BrowserFrame,
    (width, height, capture_id): (u32, u32, u64),
    private: bool,
) -> Option<BrowserFrame> {
    let jpeg = &frame.jpeg;
    if (frame.width, frame.height, frame.capture_id) != (width, height, Some(capture_id))
        || jpeg.len() < 8 || jpeg.len() > MAX_VIEW_JPEG || jpeg.len() % 4 != 0 || !jpeg.starts_with("/9j/")
        || !jpeg.get(jpeg.len() - 8..).and_then(|tail| ddg_agents_proto::id::decode_base64_bounded(tail, 6).ok())
            .is_some_and(|tail| tail.ends_with(&[0xff, 0xd9]))
    {
        return None;
    }
    check_browser_frame(frame).map(|frame| redact_frame(frame, private, true))
}

fn redact_frame(mut frame: BrowserFrame, private: bool, annotation: bool) -> BrowserFrame {
    frame.pointer_epoch = None;
    if private || !annotation { frame.annotation_revision = None; }
    if private {
        frame.url.clear();
        frame.title.clear();
        frame.tabs.clear();
    }
    frame
}

fn rtc_capture_id(reply: &BrowserLiveReply, view: &serde_json::Value) -> Option<u64> {
    if view["op"] != "frame"
        || reply.rtc != Some(true)
        || reply.sdp.is_some()
        || !matches!(reply.mode, BrowserLiveMode::User | BrowserLiveMode::Armed)
    {
        return None;
    }
    let id = view["captureId"]
        .as_u64()
        .filter(|id| valid_capture_id(*id))?;
    let frame = check_browser_frame(serde_json::from_value(reply.view.clone()?).ok()?)?;
    (frame.capture_id == Some(id) && frame.jpeg.is_empty()).then_some(id)
}

async fn read_rtc(receiver: Option<&mut RtcReceiver>, capture: u64) -> Option<String> {
    receiver?.read_frame(capture).await.ok()
}

struct RtcReceiver {
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    child: Option<Child>,
    last_rtc: tokio::time::Instant,
}

impl RtcReceiver {
    fn spawn() -> io::Result<Self> {
        let unavailable = || io::Error::other("WebRTC unavailable");
        let (node, entry) = resolve_bundled_browser()?;
        let mut child = browser_command(&node, &entry.with_file_name(HOST_ENTRY))
            .arg("--receiver")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().ok_or_else(unavailable)?),
            child: Some(child),
            last_rtc: tokio::time::Instant::now(),
        })
    }

    async fn connect(&mut self, tab: &LiveTab) -> io::Result<()> {
        let unavailable = || io::Error::other("WebRTC unavailable");
        if timeout(Duration::from_secs(6), self.read()).await?? != json!({"ready":true}) {
            return Err(unavailable());
        }
        let offer = tab
            .call(BrowserLiveOp::Offer)
            .await
            .map_err(|_| unavailable())?
            .sdp
            .filter(|s| valid_sdp(s))
            .ok_or_else(unavailable)?;
        let reply = timeout(
            Duration::from_secs(6),
            self.exchange(json!({"rtc":"accept","sdp":offer})),
        )
        .await??;
        let sdp = only_string(reply, "sdp")
            .filter(|s| valid_sdp(s))
            .ok_or_else(unavailable)?;
        tab.call(BrowserLiveOp::Answer { sdp })
            .await
            .map_err(|_| unavailable())?;
        self.last_rtc = tokio::time::Instant::now();
        Ok(())
    }

    async fn read_frame(&mut self, capture: u64) -> io::Result<String> {
        let response = timeout(
            Duration::from_secs(1),
            self.exchange(json!({"rtc":"read","captureId":capture})),
        )
        .await??;
        let jpeg = only_string(response, "jpeg")
            .filter(|jpeg| jpeg.starts_with("/9j/") && jpeg.len() <= MAX_VIEW_JPEG)
            .ok_or_else(|| io::Error::other("WebRTC frame unavailable"))?;
        self.last_rtc = tokio::time::Instant::now();
        Ok(jpeg)
    }

    fn missed_frame(&mut self) -> bool {
        self.last_rtc.elapsed() >= Duration::from_secs(3)
    }

    async fn read(&mut self) -> io::Result<serde_json::Value> {
        let mut line = Vec::new();
        let limit = (MAX_VIEW_JPEG + 256) as u64;
        (&mut self.output)
            .take(limit)
            .read_until(b'\n', &mut line)
            .await?;
        if line.last() != Some(&b'\n') || line.len() as u64 == limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    async fn exchange(&mut self, value: serde_json::Value) -> io::Result<serde_json::Value> {
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        self.input
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .write_all(&line)
            .await?;
        self.read().await
    }
}

impl Drop for RtcReceiver {
    fn drop(&mut self) {
        self.input.take();
        if let Some(mut child) = self.child.take() {
            // Cancellation can drop a negotiation before it reaches normal shutdown.
            tokio::spawn(async move {
                wait_receiver(&mut child).await;
            });
        }
    }
}

fn valid_sdp(sdp: &str) -> bool {
    sdp.len() <= 32 * 1024 && sdp.starts_with("v=0\r\n") && !sdp.contains('\0')
}

fn only_string(mut value: serde_json::Value, key: &str) -> Option<String> {
    let object = value.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    match object.remove(key)? {
        serde_json::Value::String(string) => Some(string),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_bridge_only_forwards_operator_view_actions() {
        assert_eq!(
            operator_view(&encode_view(BrowserViewOp::New).unwrap()),
            Some(json!({"op":"new"}))
        );
        assert!(operator_view(&encode_view(BrowserViewOp::AgentStop).unwrap()).is_none());
    }

    #[test]
    fn rtc_fallback_requires_a_valid_correlated_frame_not_an_action() {
        let mut reply = BrowserLiveReply {
            mode: BrowserLiveMode::User,
            view: Some(json!({
                "jpeg":"", "width":640, "height":400, "target":"page", "url":"", "title":"",
                "tabs":[], "captureId":7,
            })),
            rtc: Some(true),
            sdp: None,
        };
        let frame = json!({"op":"frame","captureId":7});
        assert_eq!(rtc_capture_id(&reply, &frame), Some(7));
        assert_eq!(
            rtc_capture_id(&reply, &json!({"op":"frame","captureId":6})),
            None
        );
        assert_eq!(
            rtc_capture_id(&reply, &json!({"op":"click","captureId":7})),
            None
        );
        reply.view.as_mut().unwrap()["jpeg"] = json!("/9j/");
        assert_eq!(rtc_capture_id(&reply, &frame), None);
    }

    #[test]
    fn host_room_revision_reconciles_armed_mode_and_warns() {
        let (_, commands) = browser_control();
        let mut current = LiveStatus {
            mode: LiveMode::Armed,
            viewable: true,
            ..Default::default()
        };
        let (status, _rx) = watch::channel(current);
        reconcile_mode(&mut current, &BrowserLiveMode::User, &commands, &status);
        assert_eq!(status.borrow().mode, LiveMode::User);
        assert!(
            status.borrow().viewable
                && status
                    .borrow()
                    .error
                    .is_some_and(|error| error.contains("re-arm"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rtc_receiver_gets_eof_and_is_reaped() {
        let marker = env::temp_dir().join(format!("ddg-browser-eof-{}", uuid::Uuid::new_v4()));
        let mut child = Command::new("/bin/sh")
            .args(["-c", "if ! read -r line; then touch \"$1\"; fi", "receiver"])
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut receiver = Some(RtcReceiver {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child: Some(child),
            last_rtc: tokio::time::Instant::now(),
        });
        retire_receiver(&mut receiver).await;
        assert!(receiver.is_none());
        std::fs::remove_file(marker).expect("receiver must acknowledge EOF before being reaped");
    }

    #[test]
    fn remote_stream_revision_requires_negotiated_user_mode() {
        let frame = || serde_json::from_value(json!({
            "jpeg":"/9j/AA==", "width":640, "height":400, "target":"page", "url":"https://example.test/",
            "title":"page", "tabs":[], "captureId":7, "pointer_epoch":3, "annotation_revision":2,
        })).unwrap();
        let private = redact_frame(frame(), true, true);
        assert!(private.url.is_empty() && private.annotation_revision.is_none() && private.pointer_epoch.is_none());
        let public = Arc::new(redact_frame(frame(), false, true));
        assert!(public.pointer_epoch.is_none());
        assert_eq!(operator_stream_frame(public.clone(), true, LiveMode::User).annotation_revision, Some(2));
        for mode in [LiveMode::Private, LiveMode::Agent, LiveMode::Armed, LiveMode::Detached] {
            assert!(operator_stream_frame(public.clone(), true, mode).annotation_revision.is_none());
        }
        assert!(operator_stream_frame(public, false, LiveMode::User).annotation_revision.is_none());
        for op in ["annotationhit", "annotationcapture", "annotationcheck", "annotationreflow", "annotationconfirm"] {
            assert!(operator_view(&serde_json::to_vec(&json!({"view":{"op":op}})).unwrap()).is_none());
        }
    }

    #[test]
    fn private_frame_strips_metadata_and_rejects_old_capture() {
        let reply = || BrowserLiveReply {
            mode: BrowserLiveMode::Private,
            view: Some(json!({
                "jpeg":"/9j/", "width":640, "height":400, "target":"page", "url":"https://secret.example/", "title":"private login",
                "tabs":[{"target":"page","title":"secret"}], "captureId":7, "pointer_epoch":3, "annotation_revision":2,
            })),
            rtc: None,
            sdp: None,
        };
        assert!(checked_frame(&mut reply(), &json!({"op":"frame","captureId":6}), true).is_none());
        assert!(checked_frame(&mut reply(), &json!({"op":"frame","captureId":7}), false).is_none());
        let f = checked_frame(&mut reply(), &json!({"op":"frame","captureId":7}), true).unwrap();
        assert!(f.url.is_empty() && f.title.is_empty() && f.tabs.is_empty());
        assert!(f.pointer_epoch.is_none() && f.annotation_revision.is_none());
    }
}
