use super::*;
use ddg_agents_transport::service_bridge::{BrowserCommands, cef::{self, CefBridge}};
use tokio::sync::mpsc::error::{TryRecvError, TrySendError};

const ACTIVE_PUMP_INTERVAL: Duration = Duration::from_millis(2);
const IDLE_PUMP_INTERVAL: Duration = Duration::from_millis(30);
const PROBE_INTERVAL: Duration = Duration::from_millis(500);
const PUMP_MESSAGES: usize = 8;
const CEF_TARGET: &str = "cef-page";

type Capture = (u64, Instant, (u32, u32));

#[derive(Default)]
pub(super) struct Tools {
    dormant: Option<(BrowserCommands, tokio::runtime::Handle)>,
    bridge: Option<CefBridge>,
    pump: Option<Task<()>>,
    pending_reply: Option<Vec<u8>>,
    snapshot: Option<Capture>,
    resize_capture: Option<Instant>,
    pub(super) annotation_frame: Option<Arc<BrowserFrame>>,
    annotation_page: Option<agent_pointer::ConsentPage>,
    overlay: Option<(Vec<u8>, Vec<u64>, bool)>,
    next_probe: Option<Instant>,
}

fn forward_reply(bridge: &CefBridge, pending: &mut Option<Vec<u8>>, reply: Vec<u8>) -> Option<bool> {
    match bridge.replies.try_send(reply) {
        Ok(()) => Some(true),
        Err(TrySendError::Full(reply)) => { *pending = Some(reply); Some(false) }
        Err(TrySendError::Closed(_)) => None,
    }
}

fn invalidating_event(reply: &[u8], annotating: bool) -> Option<&'static str> {
    #[derive(serde::Deserialize)]
    struct Event<'a> { method: Option<&'a str>, params: Option<FrameParams> }
    #[derive(serde::Deserialize)]
    struct FrameParams { frame: Option<Frame> }
    #[derive(serde::Deserialize)]
    struct Frame { #[serde(rename = "parentId")] parent: Option<serde::de::IgnoredAny> }
    let event = serde_json::from_slice::<Event<'_>>(reply).ok()?;
    match event.method {
        Some("Page.frameNavigated") if event.params.and_then(|params| params.frame)
            .is_none_or(|frame| frame.parent.is_none()) => Some("the browser document changed"),
        Some("Page.navigatedWithinDocument") => Some("the page location changed"),
        Some("Runtime.executionContextsCleared") => Some("the browser execution context changed"),
        // CEF screenshots emit synthetic resizes. Annotation still checks actual viewport geometry.
        Some("Page.frameResized") if !annotating => Some("the browser reported a resize"),
        _ => None,
    }
}

fn drain_cef(
    view: &cef_view::CefView, tools: &mut Tools, annotating: bool,
    invalidated: &mut Option<&'static str>,
) -> Option<bool> {
    let bridge = tools.bridge.as_ref()?;
    if bridge.commands.is_closed() || bridge.replies.is_closed() { return None; }
    let pending = &mut tools.pending_reply;
    if let Some(reply) = pending.take() && !forward_reply(bridge, pending, reply)? { return Some(false); }
    for _ in 0..PUMP_MESSAGES {
        let Some(reply) = view.take_cdp().ok()? else { return Some(true) };
        if invalidated.is_none() { *invalidated = invalidating_event(&reply, annotating); }
        if !forward_reply(bridge, pending, reply)? { return Some(false); }
    }
    // Don't dispatch queued input if more state changes may already be waiting.
    Some(false)
}

fn matches_capture(frame: &BrowserFrame, capture: Option<Capture>) -> bool {
    capture.is_some_and(|(id, _, size)| frame.target == CEF_TARGET
        && frame.capture_id == Some(id) && (frame.width, frame.height) == size)
}

fn matches_live_annotation(frame: &BrowserFrame, capture: Option<Capture>) -> bool {
    frame.jpeg.is_empty() && frame.annotation_revision.is_some() && matches_capture(frame, capture)
}

impl BrowserView {
    pub(super) fn discard_cef_snapshot(&mut self) {
        let Some(fast) = self.fast.as_mut() else { return };
        let tools = &mut fast.tools;
        if tools.annotation_page.take().is_some() {
            tools.overlay = Some((Vec::new(), Vec::new(), false));
        }
        tools.snapshot = None;
        tools.resize_capture = None;
        tools.annotation_frame = None;
        if let Some(view) = &mut fast.page.view { view.set_inspecting(false); }
        self.flush_cef_overlay();
    }

    pub(super) fn set_cef_overlay(&mut self, pins: Vec<u8>, hits: Vec<u64>) -> bool {
        let Some(fast) = self.fast.as_mut() else { return false };
        fast.tools.overlay = Some((pins, hits, true));
        self.flush_cef_overlay();
        self.fast.as_ref().is_some_and(|fast| fast.tools.overlay.is_none())
    }

    fn flush_cef_overlay(&mut self) {
        let can_sync = self.cef_overlay_can_sync();
        let Some(fast) = self.fast.as_mut() else { return };
        let Some((pins, hits, active)) = fast.tools.overlay.as_ref() else { return };
        if !*active || can_sync && fast.tools.annotation_page.is_some() {
            match self.control.view(BrowserViewOp::AnnotationOverlay { pins, hits, active: *active }) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                _ => {}
            }
        }
        fast.tools.overlay = None;
    }

    pub(crate) fn prepare_cef_tools(&mut self, commands: BrowserCommands, runtime: tokio::runtime::Handle) {
        if let Some(fast) = self.fast.as_mut() { fast.tools.dormant = Some((commands, runtime)); }
    }

    pub(super) fn ensure_cef_tools(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let fast = self.fast.as_mut().ok_or("No local browser page.")?;
        if !fast.visible || fast.page.view.is_none() || !fast.viewport_size.is_some_and(valid_logical_viewport) || fast.page.navigation.2 {
            return Err("Open a local HTTP(S) page before enabling tools.");
        }
        if fast.tools.bridge.is_some() { return Ok(()); }
        let (commands, runtime) = fast.tools.dormant.take().ok_or("Browser tools stopped. Reopen the tab to try again.")?;
        fast.tools.bridge = Some(cef::start(&runtime, commands));
        fast.tools.pump = Some(cx.spawn(async move |view, cx| {
            while let Ok(Some(delay)) = view.update(cx, |this, cx| {
                this.poll_cef_tools(cx).then(|| if this.local_agent_enabled() || this.annotation.active() {
                    ACTIVE_PUMP_INTERVAL
                } else { IDLE_PUMP_INTERVAL })
            }) {
                cx.background_executor().timer(delay).await;
            }
        }));
        Ok(())
    }

    pub(super) fn begin_cef_annotation(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let page = self.cef_document_page().ok_or("Wait for the current browser document to finish loading.")?;
        self.ensure_cef_tools(cx)?;
        let fast = self.fast.as_mut().unwrap();
        if !fast.page.view.as_mut().is_some_and(|view| view.set_inspecting(true)) {
            return Err("Live annotation needs the local browser input shield.");
        }
        fast.tools.annotation_page = Some(page);
        // Measure after the dock has taken its space outside the native child.
        fast.tools.resize_capture = Some(Instant::now() + STREAM_RESIZE_DELAY);
        Ok(())
    }

    fn capture_cef_annotation(&mut self, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let page = self.local_agent_page().ok_or("Wait for the current browser document to finish loading.")?;
        self.ensure_cef_tools(cx)?;
        let fast = self.fast.as_mut().unwrap();
        if fast.tools.annotation_page.as_ref().is_some_and(|original| original != &page) {
            return Err("The browser document changed before capture.");
        }
        let size @ (width, height) = fast.viewport_size.unwrap();
        let id = next_capture_id();
        self.control.view(BrowserViewOp::AnnotationLive { width, height, capture_id: id })
            .map_err(|_| "Cannot inspect this browser viewport; retry.")?;
        fast.tools.snapshot = Some((id, Instant::now(), size));
        fast.tools.annotation_page = Some(page);
        Ok(())
    }

    pub(super) fn resize_cef_annotation(&mut self, cx: &mut Context<Self>) {
        self.annotation_resize(cx);
        let fast = self.fast.as_mut().unwrap();
        fast.tools.annotation_frame = None;
        fast.tools.snapshot = None;
        fast.tools.resize_capture = Some(Instant::now() + STREAM_RESIZE_DELAY);
    }

    pub(super) fn can_retry_cef_capture(&self) -> bool {
        self.cef_geometry_current() && self.fast.as_ref().is_some_and(|fast| {
            fast.visible && fast.tools.resize_capture.is_none() && fast.tools.snapshot.is_none()
        })
    }

    pub(super) fn retry_cef_capture(&mut self, cx: &mut Context<Self>) {
        if !self.annotation.active() || !self.input_visible || !self.cef_annotation_page_current() {
            self.annotation_cancel("the browser document changed or is unavailable", cx);
        } else if !self.annotation_recipient(cx).is_ok_and(|recipient| self.annotation.agent_matches(recipient.agent)) {
            self.annotation_cancel("the recipient is no longer eligible", cx);
        } else if self.can_retry_cef_capture() {
            if let Err(reason) = self.capture_cef_annotation(cx) {
                self.error = Some(reason.into());
            }
            cx.notify();
        }
    }

    pub(super) fn invalidate_cef_tools(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.pending_probe = None;
        self.agent_metadata = None;
        if self.pending_local_agent().is_none() { self.stop_local_agent(cx); }
        self.annotation_cancel(reason, cx);
    }

    fn poll_cef_tools(&mut self, cx: &mut Context<Self>) -> bool {
        let mut invalidated = None;
        let was_annotating = self.annotation.active();
        let drained = self.fast.as_mut().and_then(|fast| {
            drain_cef(fast.page.view.as_ref()?, &mut fast.tools, was_annotating, &mut invalidated)
        });
        if let Some(reason) = invalidated { self.invalidate_cef_tools(reason, cx); cx.notify(); }
        self.revalidate_local_agent(cx);
        if self.annotation.active() {
            let reason = if !self.input_visible {
                Some("the browser is no longer visible")
            } else if !self.cef_annotation_page_current() {
                Some("the browser document changed or is unavailable")
            } else if !self.annotation_recipient(cx).is_ok_and(|recipient| self.annotation.agent_matches(recipient.agent)) {
                Some("the recipient is no longer eligible")
            } else {
                None
            };
            if let Some(reason) = reason { self.annotation_cancel(reason, cx); }
        }
        self.flush_cef_overlay();
        if self.annotation.active() && self.cef_geometry_current()
            && self.fast.as_ref().and_then(|fast| fast.page.view.as_ref()).is_some_and(cef_view::CefView::is_visible)
        {
            for _ in 0..16 {
                let Some((kind, x, y)) = self.fast.as_ref().and_then(|fast| fast.page.view.as_ref())
                    .and_then(cef_view::CefView::take_inspect_event) else { break };
                self.cef_inspect_event(kind, x, y, cx);
            }
        }
        let pointer = !was_annotating && self.cef_geometry_current() && self.local_input_live(cx);
        let screenshot = self.cef_review_capture_pending() || pointer;
        let worked = drained.and_then(|drained| {
            if !drained { return Some(()); }
            let fast = self.fast.as_mut()?;
            let view = fast.page.view.as_ref()?;
            let bridge = fast.tools.bridge.as_mut()?;
            let pending = &mut fast.tools.pending_reply;
            // The bounded pump never waits on worker I/O, including when hidden.
            for _ in 0..PUMP_MESSAGES {
                match bridge.commands.try_recv() {
                    Ok(command) => {
                        let json: serde_json::Value = serde_json::from_slice(&command).ok()?;
                        let method = json.get("method")?.as_str()?;
                        // Revoke locally before queued input can reach CEF, even if AgentStop
                        // has not reached the worker yet. Don't capture after consent ends.
                        if method.starts_with("Input.") && !pointer
                            || method == "Page.captureScreenshot" && (!screenshot || !pointer && json["params"]["format"] != "png")
                        {
                            let id = json.get("id")?.as_i64()?;
                            let error = serde_json::json!({"id": id, "error": {"code": -32000, "message": "Browser permission ended"}});
                            if !forward_reply(bridge, pending, serde_json::to_vec(&error).ok()?)? {
                                return Some(());
                            }
                        } else {
                            view.send_cdp(&command).ok()?;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return None,
                }
            }
            Some(())
        }).is_some();
        if !worked {
            self.invalidate_cef_tools("local browser tools stopped", cx);
            if let Some(fast) = self.fast.as_mut() {
                fast.tools.bridge = None;
                fast.tools.pending_reply = None;
            }
            if !was_annotating {
                self.error = Some("Local browser tools stopped. The page is still open.".into());
            }
            cx.notify();
            return false;
        }
        let now = Instant::now();
        if self.annotation.active() && self.cef_geometry_current()
            && self.fast.as_ref().is_some_and(|fast| fast.visible && fast.tools.resize_capture.is_some_and(|at| now >= at))
        {
            self.fast.as_mut().unwrap().tools.resize_capture = None;
            self.retry_cef_capture(cx);
        }
        let active = self.input_visible && self.local_agent_enabled() && !self.annotation.active();
        let fast = self.fast.as_mut().unwrap();
        if fast.tools.snapshot.is_some_and(|(_, since, _)| now.duration_since(since) >= FRAME_TIMEOUT) {
            fast.tools.snapshot = None;
            self.cef_capture_failed("Browser annotation metadata timed out; retry.", cx);
        } else if active {
            if self.pending_probe.is_some_and(|(_, since, _)| now.duration_since(since) >= FRAME_TIMEOUT) {
                self.invalidate_cef_tools("browser metadata timed out", cx);
                self.error = Some("Browser metadata timed out; agent control stopped.".into());
                cx.notify();
            } else if self.pending_probe.is_none() && fast.tools.next_probe.is_none_or(|at| now >= at)
                && let Some(size @ (width, height)) = fast.viewport_size
            {
                let id = next_capture_id();
                if self.control.view(BrowserViewOp::Probe { width, height, capture_id: Some(id) }).is_ok() {
                    self.pending_probe = Some((id, now, size));
                    fast.tools.next_probe = Some(now + PROBE_INTERVAL);
                } else {
                    self.stop_local_agent(cx);
                    self.error = Some("Cannot inspect this browser viewport; agent control stopped.".into());
                    cx.notify();
                }
            }
        }
        true
    }

    pub(super) fn cef_annotation_page_current(&self) -> bool {
        self.fast.as_ref().and_then(|fast| fast.tools.annotation_page.as_ref())
            .is_some_and(|page| self.cef_document_page().as_ref() == Some(page))
    }

    pub(super) fn cef_geometry_current(&self) -> bool {
        let bounds = self.viewport.get();
        zoomed_viewport(bounds.size, DEFAULT_ZOOM).is_some_and(|size|
            self.fast.as_ref().is_some_and(|fast| fast.viewport_size == Some(size)
                && if self.annotation.active() {
                    // Native occlusion does not invalidate the selected document or its layout.
                    self.input_visible && fast.surface_origin == Some(bounds.origin)
                } else {
                    fast.visible
                }))
    }

    pub(super) fn accepts_cef_capture(&self, frame: &BrowserFrame) -> bool {
        let Some(fast) = &self.fast else { return false };
        self.input_visible && self.cef_geometry_current() && !fast.page.navigation.2
            && fast.viewport_size == Some((frame.width, frame.height))
            && fast.page.view.as_ref().and_then(cef_view::CefView::current_url).as_deref() == Some(frame.url.as_str())
            && if self.annotation.active() {
                self.cef_annotation_page_current() && matches_live_annotation(frame, fast.tools.snapshot)
            } else {
                frame.jpeg.is_empty() && self.local_agent_enabled() && matches_capture(frame, self.pending_probe)
            }
    }

    pub(super) fn receive_cef_frame(&mut self, wire: Arc<BrowserFrame>, cx: &mut Context<Self>) {
        if self.annotation.active() {
            let tools = &mut self.fast.as_mut().unwrap().tools;
            if matches_live_annotation(&wire, tools.snapshot) {
                tools.snapshot = None;
                tools.annotation_frame = Some(wire.clone());
                self.annotation_frame(&wire, cx);
            }
        } else {
            self.pending_probe = None;
            if self.agent_pointer.scope_changed(Some(&wire)) {
                self.stop_local_agent(cx);
            } else {
                self.awaiting_fresh_frame = false;
                self.agent_metadata = Some(wire);
                self.start_agent_pointer(cx);
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn browser_cef_commits_invalidate_before_input() {
        for annotating in [false, true] {
            assert_eq!(invalidating_event(br#"{"method":"Page.frameNavigated","params":{"frame":{}}}"#, annotating), Some("the browser document changed"));
            assert_eq!(invalidating_event(br#"{"method":"Page.navigatedWithinDocument"}"#, annotating), Some("the page location changed"));
            assert_eq!(invalidating_event(br#"{"method":"Runtime.executionContextsCleared"}"#, annotating), Some("the browser execution context changed"));
            assert_eq!(invalidating_event(br#"{"method":"Page.frameNavigated","params":{"frame":{"parentId":"parent"}}}"#, annotating), None);
        }
    }

    #[::core::prelude::v1::test]
    fn browser_cef_screenshot_resize_pairs_do_not_cancel_annotation() {
        let resize = br#"{"method":"Page.frameResized"}"#;
        let reply = br#"{"id":1,"result":{}}"#;
        // The explicit review PNG can report synthetic resizes.
        for message in [resize.as_slice(), resize, reply, resize, resize, reply] {
            assert_eq!(invalidating_event(message, true), None);
        }
        assert_eq!(invalidating_event(resize, false), Some("the browser reported a resize"));
    }

    #[::core::prelude::v1::test]
    fn browser_cef_retains_reply_in_order_under_backpressure() {
        let (_, commands) = tokio::sync::mpsc::channel(1);
        let (replies, mut consumer) = tokio::sync::mpsc::channel(1);
        let bridge = CefBridge { commands, replies };
        let mut pending = None;
        assert_eq!(forward_reply(&bridge, &mut pending, vec![1]), Some(true));
        assert_eq!(forward_reply(&bridge, &mut pending, vec![2]), Some(false));
        assert_eq!(consumer.try_recv().unwrap(), vec![1]);
        let reply = pending.take().unwrap();
        assert_eq!(forward_reply(&bridge, &mut pending, reply), Some(true));
        assert_eq!(consumer.try_recv().unwrap(), vec![2]);
    }

    #[::core::prelude::v1::test]
    fn browser_cef_capture_requires_exact_target_sequence_and_size() {
        let mut frame = BrowserFrame { target: CEF_TARGET.into(), url: "https://example.test/".into(),
            title: String::new(), width: 500, height: 360, jpeg: String::new(), tabs: vec![],
            pointer_epoch: None, annotation_revision: None, capture_id: Some(3) };
        let capture = Some((3, Instant::now(), (500, 360)));
        assert!(matches_capture(&frame, capture));
        assert!(!matches_live_annotation(&frame, capture), "agent probe is not annotation metadata");
        frame.annotation_revision = Some(5);
        assert!(matches_live_annotation(&frame, capture));
        frame.jpeg = "unexpected screenshot".into();
        assert!(!matches_live_annotation(&frame, capture));
        frame.jpeg.clear();
        frame.capture_id = Some(2);
        assert!(!matches_live_annotation(&frame, capture));
        assert!(!matches_capture(&frame, capture));
        frame.capture_id = Some(3);
        frame.width = 501;
        assert!(!matches_capture(&frame, capture));
        frame.width = 500;
        frame.target = "another-page".into();
        assert!(!matches_capture(&frame, capture));
    }
}
