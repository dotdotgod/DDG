use super::*;
use ddg_agents_transport::{
    client::BrowserParent,
    service_bridge::{AnnotationCapture, AnnotationReply},
};
use image::{Rgba, RgbaImage, imageops};
use serde_json::{Value, json};

mod bridge;
mod sender;
mod session;
pub(super) mod ui;

use session::AnnotationSession;
#[cfg(test)]
use session::Mark;

const MAX_COMMENT_CHARS: usize = 512;

pub(crate) type AnnotationAgent = (u32, &'static str);

#[derive(Clone)]
pub(crate) enum RecipientBinding {
    Local(BrowserParent),
    Remote(ddg_agents_transport::service_bridge::live::LiveTab),
}

#[derive(Clone)]
pub(crate) struct Recipient {
    pub binding: RecipientBinding,
    pub runtime: tokio::runtime::Handle,
    pub run: (String, u64),
    pub agent: AnnotationAgent,
}

impl Recipient {
    fn same(&self, other: &Self) -> bool {
        self.run == other.run && self.agent == other.agent && match (&self.binding, &other.binding) {
            (RecipientBinding::Local(a), RecipientBinding::Local(b)) => a.same_parent(b),
            (RecipientBinding::Remote(a), RecipientBinding::Remote(b)) => a.connection.is_current()
                && b.connection.is_current() && a.connection.same_connection(&b.connection)
                && a.room_id == b.room_id && a.tab_id == b.tab_id,
            _ => false,
        }
    }
}

#[derive(Default)]
pub(super) struct AnnotationController {
    session: AnnotationSession,
    agent: Option<AnnotationAgent>,
    next: u64,
    pending: Option<(u64, Request)>,
    remote: Option<RemoteAnnotation>,
    remote_task: Option<Task<()>>,
    scope: Option<FrameStamp>,
    document: Option<(String, String, u64)>,
    reflow: Option<Reflow>,
    hover: Option<[i32; 4]>,
    last_hover: Option<Instant>,
    deferred_click: Option<(f32, f32)>,
    click_window: Option<AnyWindowHandle>,
    scroll_reflow: Option<Task<()>>,
    recipient: Option<Recipient>,
    recipient_changed: bool,
    #[cfg(test)]
    test_recipient: Option<(Recipient, PathBuf)>,
}

struct RemoteAnnotation {
    recipient: Recipient,
    capture_id: u64,
    url: String,
    target: String,
    revision: u64,
    size: (u32, u32),
}

impl RemoteAnnotation {
    fn matches(&self, frame: &BrowserFrame) -> bool {
        frame.capture_id == Some(self.capture_id) && frame.url == self.url && frame.target == self.target
            && frame.annotation_revision == Some(self.revision) && (frame.width, frame.height) == self.size
    }
}

type FrameStamp = (String, u64, u32, u32);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reflow {
    AwaitingFrame,
    Ready,
}

enum Request {
    Hit(u8, FrameStamp),
    Reflow(FrameStamp, Vec<u8>),
    Capture(SendAttempt),
    Processing,
}

struct SendAttempt {
    recipient: Recipient,
    notes: Vec<(u8, String)>,
    capture_id: Option<u64>,
    url: String,
}

impl AnnotationController {
    pub(super) fn active(&self) -> bool { self.session.active() }

    pub(super) fn editing(&self) -> Option<u8> { self.session.editing() }

    pub(super) fn agent_matches(&self, agent: AnnotationAgent) -> bool { self.agent == Some(agent) }

    fn activate(&mut self, agent: AnnotationAgent) {
        self.session.activate();
        self.agent = Some(agent);
    }

    fn reset(&mut self) {
        *self = Self { next: self.next, ..Self::default() };
    }

    fn begin(&mut self, request: Request) -> u64 {
        self.next += 1;
        if matches!(request, Request::Capture(_) | Request::Processing) {
            self.session.start_send();
        }
        self.pending = Some((self.next, request));
        self.next
    }

    fn expects(&self, id: u64) -> bool { self.pending.as_ref().is_some_and(|(n, _)| *n == id) }

    fn take_request(&mut self) -> Option<Request> {
        self.session.end_send();
        self.pending.take().map(|(_, request)| request)
    }

    fn expire_request(&mut self, id: u64, cef: bool) -> bool {
        if !self.expects(id) { return false; }
        self.take_request();
        self.remote_task = None;
        self.deferred_click = None;
        if !cef { self.click_window = None; }
        true
    }

    fn retire_frame(&mut self, cef: bool) -> bool {
        let sending = self.session.sending();
        self.take_request();
        self.remote_task = None;
        self.hover = None;
        self.deferred_click = None;
        self.scroll_reflow = None;
        if !cef { self.click_window = None; }
        self.reflow = Some(Reflow::AwaitingFrame);
        sending
    }

    fn remove_mark(&mut self, pin: u8) -> bool {
        if self.pending.is_some() || !self.session.remove(pin) { return false; }
        if self.session.marks().is_empty() { self.scope = None; }
        true
    }

    fn hover_only(&self) -> bool {
        matches!(self.pending, Some((_, Request::Hit(0, _)))) && self.deferred_click.is_none()
    }

    fn retire_hover(&mut self) {
        if self.hover_only() {
            self.take_request();
            self.remote_task = None;
            self.hover = None;
        }
    }

    fn observe_frame(&mut self, frame: &BrowserFrame) -> Result<bool, &'static str> {
        if !self.active() { return Ok(false); }
        let awaiting = self.reflow == Some(Reflow::AwaitingFrame);
        let size = (frame.width, frame.height);
        if self.document.as_ref().is_some_and(|(target, url, revision)| {
            target != &frame.target || url != &frame.url || frame.annotation_revision != Some(*revision)
        }) || !awaiting && self.remote.as_ref().is_some_and(|stamp| !stamp.matches(frame))
            || self.reflow.is_none() && self.scope.as_ref().is_some_and(|(target, revision, w, h)| {
                target != &frame.target || frame.annotation_revision != Some(*revision) || size != (*w, *h)
            })
        {
            return Err("the browser document or capture changed");
        }
        if !awaiting || self.scroll_reflow.is_some() { return Ok(false); }
        self.reflow = Some(Reflow::Ready);
        if let Some(stamp) = &mut self.remote {
            let Some(capture_id) = frame.capture_id else {
                return Err("the Remote browser capture is unavailable");
            };
            stamp.capture_id = capture_id;
            stamp.size = size;
        }
        Ok(true)
    }

    fn pointer_pin(&mut self, cef: bool, kind: Pointer, x: f32, y: f32) -> Result<Option<u8>, &'static str> {
        if !self.active() || self.reflow.is_some()
            || self.editing().is_some() || self.session.sending() || self.recipient_changed
            || cef && !matches!(kind, Pointer::Click)
        {
            return Ok(None);
        }
        if let Some((_, request)) = &self.pending {
            if matches!(request, Request::Hit(0, _)) && matches!(kind, Pointer::Click) {
                self.deferred_click.get_or_insert((x, y));
            }
            return Ok(None);
        }
        match kind {
            Pointer::Wheel(_) => Ok(None),
            Pointer::Click => self.session.next_pin().map(Some)
                .ok_or("Remove a marker before adding another (maximum eight)."),
            Pointer::Move => {
                let now = Instant::now();
                if self.last_hover.is_some_and(|last| now.duration_since(last) < Duration::from_millis(65)) {
                    return Ok(None);
                }
                self.last_hover = Some(now);
                Ok(Some(0))
            }
        }
    }

    fn remote_recipient_matches(&self, recipient: Option<&Recipient>) -> bool {
        self.remote.as_ref().is_some_and(|stamp| recipient.is_some_and(|r| stamp.recipient.same(r)))
    }
}

impl BrowserView {
    pub(super) fn annotation_recipient(&self, cx: &Context<Self>) -> Result<Recipient, &'static str> {
        #[cfg(test)]
        if let Some((recipient, _)) = &self.annotation.test_recipient { return Ok(recipient.clone()); }
        if self.tools_parent.is_some() { return self.tools_recipient(false, cx); }
        let (desktop, ticket) = self
            .panel
            .as_ref()
            .ok_or("Annotation needs a local agent Browser.")?;
        desktop
            .read_with(cx, |desktop, _| {
                if self.is_host_backed() { desktop.remote_browser_annotation_recipient(*ticket) }
                else { desktop.browser_annotation_recipient(*ticket) }
            })
            .unwrap_or(Err("Browser’s parent changed."))
    }

    pub(crate) fn revalidate_remote_annotation(&mut self, current: Option<&Recipient>, cx: &mut Context<Self>) {
        if self.annotation.remote.is_some() && !self.annotation.remote_recipient_matches(current) {
            self.annotation_recipient_changed(cx);
        }
    }

    pub(crate) fn revalidate_remote_foreground(&mut self, id: &str, generation: u64, agent: Option<AnnotationAgent>, cx: &mut Context<Self>) {
        if self.annotation.remote.as_ref().is_some_and(|stamp| {
            stamp.recipient.run.0 == id && stamp.recipient.run.1 == generation && Some(stamp.recipient.agent) != agent
        }) { self.revalidate_remote_annotation(None, cx); }
    }

    pub(crate) fn revalidate_annotation_agent(&mut self, agent: Option<AnnotationAgent>, cx: &mut Context<Self>) {
        if self.annotation.agent.is_some() && self.annotation.agent != agent {
            self.annotation_recipient_changed(cx);
        }
    }

    fn annotation_recipient_changed(&mut self, cx: &mut Context<Self>) {
        self.annotation.recipient_changed = true;
        self.annotation.take_request();
        self.annotation.remote_task = None;
        self.annotation.deferred_click = None;
        bridge::sync_annotation_overlay(self);
        self.error = Some("The pinned agent or browser mode changed. Check the session before retrying. Draft kept.".into());
        cx.notify();
    }

    pub(super) fn annotation_cancel(&mut self, reason: &str, cx: &mut Context<Self>) {
        if self.annotation.active() {
            self.error = Some(format!("Annotation cancelled: {reason}."));
            cx.notify();
        }
        self.annotation_reset(cx);
    }

    pub(super) fn annotation_reset(&mut self, cx: &mut Context<Self>) {
        #[cfg(all(target_os = "macos", debug_assertions))]
        self.discard_cef_snapshot();
        let still_editing = self.annotation.editing().is_some();
        if still_editing {
            self.address.clear();
            self.address_target = None;
            self.selection = 0..0;
            self.marked = None;
        }
        let was_enabled = self.annotation.active();
        self.annotation.reset();
        if was_enabled && self.stop_pending {
            self.stream_change = None;
            self.sync_stream(None, cx);
        }
        if was_enabled && self.input_visible {
            // Invalidation may clear the old document later in this update.
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.start_agent_pointer(cx));
            });
        }
    }

    pub(crate) fn annotation_active(&self) -> bool { self.annotation.active() }

    #[cfg(test)]
    pub(crate) fn seed_annotation_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) -> FocusHandle {
        self.activate_annotation((42, "pi"), window);
        self.annotation.session.seed(1, Mark {
            bounds: Some([10, 20, 30, 40]), hit_id: 2, comment: Some("saved".into()),
        });
        self.start_annotation_comment(1, window, cx);
        assert_eq!(self.annotation.editing(), Some(1));
        self.address = "unsaved draft".into();
        self.address_focus.clone()
    }

    #[cfg(test)]
    pub(crate) fn assert_annotation_draft(&self) {
        assert!(self.annotation.active() && self.input_visible);
        assert_eq!(self.annotation.editing(), Some(1));
        assert_eq!(self.annotation.session.marks()[&1].comment.as_deref(), Some("saved"));
        assert_eq!(self.address, "unsaved draft");
    }

    pub(super) fn annotation_send_pending(&self) -> bool {
        self.annotation.session.sending()
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_review_capture_pending(&self) -> bool {
        self.annotation.active() && matches!(self.annotation.pending, Some((_, Request::Capture(_))))
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_overlay_can_sync(&self) -> bool {
        // Sync would invalidate the CEF capture while its screenshot is in flight.
        self.annotation.active() && !self.cef_review_capture_pending()
    }

    pub(super) fn annotation_click_window(&mut self, window: &Window) {
        if self.annotation.active() {
            self.annotation.click_window = Some(window.window_handle());
        }
    }

    fn annotation_context_frame(&self) -> Option<&BrowserFrame> {
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &self.fast {
            return (self.input_visible && self.cef_geometry_current() && self.cef_annotation_page_current())
                .then(|| fast.tools.annotation_frame.as_deref()).flatten();
        }
        // A new decode temporarily clears painted, even while the same document owns the view.
        self.current_stream_frame()
    }

    pub(super) fn annotation_resize(&mut self, _cx: &mut Context<Self>) {
        if !self.annotation.active() { return; }
        let cef = self.uses_cef();
        if self.annotation.retire_frame(cef) {
            self.error = Some("Browser size changed. Check the session before retrying. Draft kept.".into());
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_capture_failed(&mut self, reason: &str, cx: &mut Context<Self>) {
        self.annotation.reflow = Some(Reflow::AwaitingFrame);
        bridge::sync_annotation_overlay(self);
        self.error = Some(reason.into());
        cx.notify();
    }

    pub(super) fn annotation_frame(&mut self, frame: &BrowserFrame, cx: &mut Context<Self>) {
        match self.annotation.observe_frame(frame) {
            Ok(true) => self.reflow_annotations(cx),
            Ok(false) => {}
            Err(reason) => self.annotation_cancel(reason, cx),
        }
    }

    fn reflow_annotations(&mut self, cx: &mut Context<Self>) {
        if self.annotation.reflow != Some(Reflow::Ready) || self.annotation.pending.is_some() { return; }
        let Some(expected) = self.annotation_context_frame().and_then(|frame| {
            Some((frame.target.clone(), frame.annotation_revision?, frame.width, frame.height))
        }) else { return };
        if self.annotation.session.marks().is_empty() {
            self.annotation.reflow = None;
            bridge::sync_annotation_overlay(self);
            return;
        }
        if !self.annotation_recipient(cx).is_ok_and(|recipient| {
            !self.annotation.recipient_changed && self.annotation.recipient.as_ref()
                .is_some_and(|pinned| pinned.same(&recipient))
        }) {
            self.annotation_recipient_changed(cx);
            return;
        }
        let (pins, hits): (Vec<_>, Vec<_>) = self.annotation.session.marks().iter()
            .map(|(&pin, mark)| (pin, mark.hit_id)).unzip();
        let (target, revision, _, _) = expected.clone();
        let id = bridge::begin_annotation_request(self, Request::Reflow(expected, pins.clone()), cx);
        if !bridge::dispatch_annotation(self, id, BrowserViewOp::AnnotationReflow { target: &target, id, revision, pins: &pins, hits: &hits }, cx) {
            self.annotation.take_request();
            self.error = Some("Could not reposition markers. Retry before sending.".into());
        }
    }

    pub(super) fn activate_annotation(&mut self, agent: AnnotationAgent, window: &mut Window) {
        self.annotation.activate(agent);
        if self.uses_cef() {
            self.annotation.reflow = Some(Reflow::AwaitingFrame);
            self.annotation.click_window = Some(window.window_handle());
        }
        self.page_preedit = None;
        self.focus_page(window);
        self.error = None;
    }

    pub(super) fn toggle_annotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_local_agent().is_some() { self.stop_local_agent(cx); }
        if self.annotation.active() {
            if self.annotation_send_pending() {
                return;
            }
            self.annotation_reset(cx);
            self.focus_page(window);
            self.error = None;
        } else if self.uses_cef() {
            #[cfg(all(target_os = "macos", debug_assertions))]
            match self.annotation_recipient(cx) {
                Ok(recipient) if window.is_window_active() && self.input_visible => {
                    self.stop_local_agent(cx);
                    match self.begin_cef_annotation(cx) {
                        Ok(()) => {
                            self.blur_fast();
                            self.activate_annotation(recipient.agent, window);
                            self.annotation.recipient = Some(recipient);
                        }
                        Err(reason) => self.error = Some(reason.into()),
                    }
                }
                Err(reason) => self.error = Some(reason.into()),
                _ => {}
            }
        } else {
            match self.annotation_recipient(cx) {
                Ok(recipient) if self.displayed().is_some_and(|frame| frame.annotation_revision.is_some()) => {
                    if matches!(&recipient.binding, RecipientBinding::Remote(_)) {
                        let frame = self.displayed().unwrap();
                        let (Some(capture_id), Some(revision)) = (frame.capture_id, frame.annotation_revision) else { return };
                        self.annotation.remote = Some(RemoteAnnotation { recipient: recipient.clone(), capture_id,
                            url: frame.url.clone(), target: frame.target.clone(), revision, size: (frame.width, frame.height) });
                    }
                    let frame = self.displayed().unwrap();
                    self.annotation.document = Some((frame.target.clone(), frame.url.clone(), frame.annotation_revision.unwrap()));
                    self.stop_local_agent(cx);
                    self.stop_agent_pointer(cx);
                    self.activate_annotation(recipient.agent, window);
                    self.annotation.recipient = Some(recipient);
                }
                Ok(_) => self.error = Some(if self.is_host_backed() {
                    "Wait for an annotatable User-control frame from the Remote browser."
                } else { "Open an HTTP(S) page before annotating." }.into()),
                Err(reason) => self.error = Some(reason.into()),
            }
        }
        cx.notify();
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_inspect_event(&mut self, kind: u8, x: f32, y: f32, cx: &mut Context<Self>) {
        match kind {
            2 => self.annotation_pointer(x, y, Pointer::Click, cx),
            4 => self.annotation_scrolled(cx),
            _ => {}
        }
    }

    pub(super) fn annotation_reply(&mut self, reply: Arc<AnnotationReply>, cx: &mut Context<Self>) {
        bridge::annotation_reply(self, reply, cx);
    }

    pub(super) fn annotation_can_scroll(&self) -> bool {
        self.annotation.active() && !self.uses_cef() && self.annotation.editing().is_none()
            && !self.annotation_send_pending()
            && self.annotation.pending.as_ref().is_none_or(|(_, request)| matches!(request, Request::Hit(..) | Request::Reflow(..)))
    }

    pub(super) fn annotation_scrolled(&mut self, cx: &mut Context<Self>) {
        self.annotation_resize(cx);
        self.annotation.scroll_reflow = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(STREAM_RESIZE_DELAY).await;
            let _ = view.update(cx, |this, cx| {
                this.annotation.scroll_reflow = None;
                if this.annotation.reflow == Some(Reflow::AwaitingFrame) && this.annotation_context_frame().is_some() {
                    this.annotation.reflow = Some(Reflow::Ready);
                    this.reflow_annotations(cx);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn annotation_pointer(
        &mut self,
        x: f32,
        y: f32,
        kind: Pointer,
        cx: &mut Context<Self>,
    ) {
        let cef = self.uses_cef();
        let pin = match self.annotation.pointer_pin(cef, kind, x, y) {
            Ok(Some(pin)) => pin,
            Ok(None) => return,
            Err(reason) => {
                self.error = Some(reason.into());
                cx.notify();
                return;
            }
        };
        let Some((target, Some(revision), width, height)) = self
            .annotation_context_frame()
            .map(|f| (f.target.clone(), f.annotation_revision, f.width, f.height))
        else {
            return;
        };
        let id = bridge::begin_annotation_request(self,
            Request::Hit(pin, (target.clone(), revision, width, height)),
            cx,
        );
        if !bridge::dispatch_annotation(self, id, BrowserViewOp::AnnotationHit { target: &target, id, revision, x, y, pin }, cx) {
            self.annotation.take_request();
        }
    }

    fn apply_annotation_reply(&mut self, reply: Arc<AnnotationReply>, cx: &mut Context<Self>) {
        if !self.annotation.active()
            || !self.input_visible
            || self
                .annotation
                .pending
                .as_ref()
                .is_none_or(|(id, _)| *id != reply.id)
        {
            return;
        }
        let request = self.annotation.take_request().unwrap();
        let Some((target, width, height, Some(displayed_revision))) = self
            .annotation_context_frame()
            .map(|f| (f.target.clone(), f.width, f.height, f.annotation_revision))
        else {
            self.annotation.deferred_click = None;
            if matches!(request, Request::Capture(_)) {
                bridge::sync_annotation_overlay(self);
            }
            self.error = Some("Browser frame changed. Wait for the new page and retry.".into());
            cx.notify();
            return;
        };
        let current = |revision| {
            revision == displayed_revision
                && self
                    .annotation
                    .scope
                    .as_ref()
                    .is_none_or(|scope| scope == &(target.clone(), revision, width, height))
        };
        match request {
            Request::Hit(pin, expected) => {
                if expected != (target.clone(), displayed_revision, width, height) {
                    self.annotation.deferred_click = None;
                    self.annotation.hover = None;
                    if pin != 0 {
                        self.error = Some("Browser frame changed. Click the element again.".into());
                    }
                    cx.notify();
                    return;
                }
                let hit = reply.revision.zip(reply.hit.as_ref());
                self.annotation.hover = None;
                if let Some((revision, hit)) = hit {
                    if !current(revision) {
                        self.annotation_reset(cx);
                        self.error = Some("Page changed; annotations cleared.".into());
                    } else if pin != 0 {
                        self.annotation.scope = Some((target, revision, width, height));
                        let replaced = self.annotation.session.pin(pin, hit.bounds, reply.id);
                        self.error = None;
                        bridge::sync_annotation_overlay(self);
                        let window = if self.uses_cef() { self.annotation.click_window } else { self.annotation.click_window.take() };
                        if let Some(window) = window.filter(|_| !replaced) {
                            let view = cx.weak_entity();
                            let hit_id = reply.id;
                            cx.defer(move |cx| {
                                let _ = window.update(cx, |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        if this.annotation.session.marks().get(&pin).is_some_and(|mark| mark.hit_id == hit_id) {
                                            this.start_annotation_comment(pin, window, cx);
                                        }
                                    });
                                });
                            });
                        }
                    } else {
                        self.annotation.hover = Some(hit.bounds);
                    }
                } else if pin != 0 {
                    self.error = Some("This element could not be annotated. Private and embedded fields are excluded.".into());
                }
                if let Some((x, y)) = self.annotation.deferred_click.take() {
                    self.annotation_pointer(x, y, Pointer::Click, cx);
                }
            }
            Request::Reflow(expected, pins) => {
                let actual = (target, displayed_revision, width, height);
                if expected == actual && reply.revision == Some(displayed_revision)
                    && let Some(bounds) = &reply.reflow
                    && self.annotation.session.reflow(&pins, bounds)
                {
                    self.annotation.scope = (!self.annotation.session.marks().is_empty()).then_some(actual);
                    self.annotation.reflow = None;
                    bridge::sync_annotation_overlay(self);
                } else if reply.revision.is_some_and(|revision| revision != displayed_revision) {
                    self.annotation_cancel("the browser document or capture changed", cx);
                } else {
                    self.error = Some("Could not reposition markers. Retry before sending.".into());
                }
            }
            Request::Capture(attempt) => {
                let capture_current = reply.revision.is_some_and(current);
                sender::finish_capture(self, attempt, reply, capture_current, (width, height), cx);
            }
            Request::Processing => {}
        }
        cx.notify();
    }

    pub(super) fn start_annotation_comment(
        &mut self,
        pin: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.input_visible || self.input_covered || !window.is_window_active()
            || self.annotation.reflow.is_some() || self.annotation_send_pending() || self.annotation.editing().is_some()
        {
            return;
        }
        self.annotation.retire_hover();
        if self.annotation.pending.is_some() { return; }
        let Some(comment) = self.annotation.session.start_edit(pin) else { return };
        self.address = comment;
        self.selection = 0..self.address.len();
        self.address_target = Some(String::new());
        self.marked = None;
        self.address_focus.focus(window);
        cx.notify();
    }

    pub(super) fn finish_annotation_comment(
        &mut self,
        save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.annotation_send_pending() || save && self.marked.is_some() { return; }
        if self.annotation.session.end_edit(save.then_some(self.address.as_str())) {
            if self.annotation.session.marks().is_empty() {
                self.annotation.scope = None;
            }
            self.address.clear();
            self.address_target = None;
            self.selection = 0..0;
            self.marked = None;
            bridge::sync_annotation_overlay(self);
            self.focus_page(window);
            cx.notify();
        }
    }

    pub(super) fn annotation_comment_input(&self, text: &str, replaced: Range<usize>) -> String {
        let retained = self.address[..replaced.start].chars().count()
            + self.address[replaced.end..].chars().count();
        sanitize_display_text(text, MAX_COMMENT_CHARS.saturating_sub(retained))
    }

}

fn clip([x, y, w, h]: [i32; 4], width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let left = x.clamp(0, width as i32) as u32;
    let top = y.clamp(0, height as i32) as u32;
    let right = (x + w).clamp(left as i32, width as i32) as u32;
    let bottom = (y + h).clamp(top as i32, height as i32) as u32;
    (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge::remote_reply;
    use sender::{ASSET_PREFIX, ASSET_TTL, build_local_assets, decode_annotation_screenshot, encode, prune_annotation_files, raster_bounds};
    use ddg_agents_transport::service_bridge::AnnotationElement;
    use ::core::prelude::v1::test;

    #[test]
    fn annotation_controller_routes_only_explicit_cef_clicks_to_pin_requests() {
        let mut controller = AnnotationController::default();
        controller.activate((42, "pi"));
        assert_eq!(controller.pointer_pin(true, Pointer::Move, 20., 30.), Ok(None));
        assert_eq!(controller.pointer_pin(true, Pointer::Click, 20., 30.), Ok(Some(1)));
        assert_eq!(controller.pointer_pin(false, Pointer::Move, 20., 30.), Ok(Some(0)));
        let hit = controller.begin(Request::Hit(0, ("page".into(), 1, 320, 200)));
        assert_eq!(controller.pointer_pin(false, Pointer::Click, 20., 30.), Ok(None));
        assert_eq!(controller.deferred_click, Some((20., 30.)));
        assert!(!controller.retire_frame(false));
        assert!(!controller.expects(hit));
        assert!(controller.deferred_click.is_none());
        assert!(controller.active());
        controller.reset();
        assert!(!controller.active());
        assert!(controller.begin(Request::Processing) > hit);
    }

    fn annotation_element(bounds: [i32; 4]) -> AnnotationElement {
        AnnotationElement { tag: "p".into(), bounds, id: String::new(), classes: vec![],
            selector: "p:nth-child(1)".into(), html: "<p></p>".into(), styles: BTreeMap::new(),
            component: None, source: None }
    }

    #[test]
    fn browser_annotation_mixes_visible_and_offscreen_assets_without_offscreen_badges() {
        let viewport = RgbaImage::new(60, 40);
        let offscreen = RgbaImage::from_pixel(10, 20, Rgba([1, 2, 3, 255]));
        let mut capture = AnnotationCapture {
            url: "https://example.test/".into(), viewport: [60, 40], scroll: [0, 200],
            marks: vec![annotation_element([0, -20, 10, 20]), annotation_element([40, 20, 20, 20])],
            png: STANDARD.encode(encode(&viewport).unwrap()),
            crops: Some(vec![Some(STANDARD.encode(encode(&offscreen).unwrap())), None]),
        };
        let notes = [(3, "Above".into()), (7, "Here".into())];
        let (payload, files) = build_local_assets(&capture, &notes).unwrap();
        assert_eq!(payload["untrusted_page"]["scroll"], json!([0, 200]));
        assert_eq!(payload["annotations"][0]["untrusted_page_element"]["bounds"], json!([0, -20, 10, 20]));
        assert_eq!(files[1].0, "element-3.png");
        assert_eq!(files[2].0, "element-7.png");
        let read = |index: usize| image::load_from_memory_with_format(&files[index].1, image::ImageFormat::Png)
            .unwrap().into_rgba8();
        assert_eq!(read(1), offscreen);
        let preview = read(0);
        assert_eq!(preview.get_pixel(0, 0), viewport.get_pixel(0, 0));
        assert_ne!(preview.get_pixel(40, 20), viewport.get_pixel(40, 20));
        capture.crops.as_mut().unwrap()[0].as_mut().unwrap().truncate(32);
        assert!(build_local_assets(&capture, &notes).is_none(), "a header alone is not an image");
        capture.crops = None;
        assert!(build_local_assets(&capture, &notes).is_none(), "cannot send only the visible mark");
    }

    #[test]
    fn browser_annotation_screenshot_decodes_scaled_4k_and_maps_logical_marks() {
        let raster = RgbaImage::from_pixel(1920, 1080, Rgba([40, 114, 242, 255]));
        let capture = AnnotationCapture {
            url: "https://example.test/".into(), viewport: [3840, 2160], scroll: [0, 0],
            marks: vec![], png: STANDARD.encode(encode(&raster).unwrap()), crops: None,
        };
        let decoded = decode_annotation_screenshot(&capture).unwrap();
        assert_eq!(decoded.dimensions(), (1920, 1080));
        assert_eq!(raster_bounds([-8, 21, 19, 20], capture.viewport, decoded.dimensions()), Some((0, 10, 6, 11)));
        assert_eq!(raster_bounds([3839, 2159, 10, 10], capture.viewport, decoded.dimensions()), Some((1919, 1079, 1, 1)));
        assert_eq!(raster_bounds([3840, 0, 1, 1], capture.viewport, decoded.dimensions()), None);
        let mut stale = capture;
        stale.viewport = [1920, 1000];
        assert!(decode_annotation_screenshot(&stale).is_none());
        stale.viewport = [3840, 2160];
        stale.png.truncate(32);
        assert!(decode_annotation_screenshot(&stale).is_none());
    }

    #[test]
    fn browser_remote_send_only_exports_comments_and_untrusted_metadata() {
        let capture = AnnotationCapture {
            url: "https://example.test/".into(), viewport: [320, 200], scroll: [0, 0],
            marks: vec![annotation_element([10, 20, 30, 40])],
            png: "private image".into(), crops: None,
        };
        let text = sender::remote_annotation_text(&capture, &[(1, "Fix layout".into())]);
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(payload["annotations"][0]["user_request"], "Fix layout");
        assert_eq!(payload["annotations"][0]["untrusted_page_element"]["html"], "<p></p>");
        assert_eq!(payload["untrusted_page"]["url"], "https://example.test/");
        assert!(payload.get("assets").is_none());
        assert!(payload["annotations"][0].get("asset").is_none());
        assert!(!text.contains("private image"));
    }

    #[test]
    fn browser_remote_reply_rejects_wrong_ids_and_unbound_receipts() {
        assert!(remote_reply(json!({"annotation":{"id":3,"revision":9}}), 3, false).is_some());
        assert!(remote_reply(json!({"annotation":{"id":3,"revision":9}}), 4, false).is_none());
        assert!(remote_reply(json!({"annotation":{"id":3,"revision":9},"receipt":"wrong"}), 3, true).is_none());
        assert!(remote_reply(json!({"annotation":{"id":3,"revision":9},"extra":true}), 3, false).is_none());
        let failed = json!({"annotation":{"id":3,"revision":9,"failed_pin":7}});
        assert!(remote_reply(failed.clone(), 3, true).is_some());
        assert!(remote_reply(failed.clone(), 3, false).is_none());
        let mut receipted = failed;
        receipted["receipt"] = json!("not-a-review");
        assert!(remote_reply(receipted, 3, true).is_none());
        let with_crops = json!({"annotation":{"id":3,"revision":9,"capture":{
            "url":"https://example.test/", "viewport":[320,200], "scroll":[0,0],
            "marks":[annotation_element([0,200,20,20])],
            "png":"iVBORw0KGgoAAAANSUhEUgAAAUAAAADI", "crops":["iVBORw0KGgoAAAANSUhEUgAAABQAAAAU"]
        }}, "receipt":"not-a-review"});
        assert!(serde_json::from_value::<AnnotationReply>(with_crops["annotation"].clone()).unwrap().valid());
        assert!(remote_reply(with_crops, 3, true).is_none());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn browser_annotation_send_from_editor_retries_with_a_fresh_capture(cx: &mut gpui::TestAppContext) {
        use ddg_agents_proto::{rpc::Response, terminal::PROTOCOL_VERSION};
        use ddg_agents_transport::{client::HostClient, profile::{HostProfile, HostTransport}};
        use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixListener};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("host.sock");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (client, _events, _peer) = runtime.block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let mut profile = HostProfile::local_default();
            profile.transport = HostTransport::Local { sock_path: Some(socket.to_str().unwrap().into()) };
            let (connected, peer) = tokio::join!(HostClient::connect_once(profile, "annotation-test"), async {
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                assert_ne!(peer.read_line(&mut String::new()).await.unwrap(), 0);
                let hello = Response::ok(json!(1), json!({
                    "protocol_version": PROTOCOL_VERSION, "host_id": "test-host",
                    "boot_generation": 1, "conn_id": 42, "features": []
                }));
                peer.write_all(format!("{}\n", json!(hello)).as_bytes()).await.unwrap();
                peer
            });
            let (client, events) = connected.unwrap();
            (client, events, peer)
        });
        let parent = client.bind_browser_parent("test-host", 42, "parent".into(), 1).unwrap();
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.set_visible(true, false, cx);
                view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                view.sync_stream(None, cx);
                let url = "https://app.test/".to_owned();
                view.receive_frame(Arc::new(BrowserFrame {
                    target: "page".into(), url: url.clone(), title: String::new(), width: 320, height: 200,
                    jpeg: String::new(), tabs: vec![], annotation_revision: Some(9), pointer_epoch: None,
                    capture_id: Some(view.stream.unwrap().id),
                }), Some(room_icon::downloaded(RgbaImage::new(320, 200))), cx);
                view.seed_annotation_draft(window, cx);
                view.annotation.scope = Some(("page".into(), 9, 320, 200));
                let recipient = Recipient { binding: RecipientBinding::Local(parent),
                    runtime: runtime.handle().clone(), run: ("parent".into(), 1), agent: (42, "pi") };
                view.annotation.recipient = Some(recipient.clone());
                view.annotation.test_recipient = Some((recipient.clone(), dir.path().to_owned()));
                cx.write_to_clipboard(ClipboardItem::new_string("existing clipboard".into()));
                assert!(view.annotation.pending.is_none(), "opening the editor must not capture");
                view.marked = Some(0..3);
                sender::send_annotations(view, window, cx);
                assert!(view.annotation.pending.is_none(), "don't send during IME composition");
                view.marked = None;
                let hover = bridge::begin_annotation_request(view, Request::Hit(0, ("page".into(), 9, 320, 200)), cx);
                view.annotation.deferred_click = Some((12., 22.));
                sender::send_annotations(view, window, cx);
                assert_eq!(view.annotation.next, hover, "don't retire a user's queued click");
                view.annotation.deferred_click = None;
                view.set_visible(true, true, cx);
                sender::send_annotations(view, window, cx);
                assert_eq!(view.annotation.next, hover, "a covered editor cannot send");
                view.set_visible(true, false, cx);
                sender::send_annotations(view, window, cx);
                let Some((first, Request::Capture(attempt))) = &view.annotation.pending else { panic!("expected a direct capture") };
                assert!(*first > hover, "a pure hover must not block sending");
                assert_eq!(attempt.notes, vec![(1, "unsaved draft".to_owned())]);
                assert_eq!(view.annotation.session.marks()[&1].comment.as_deref(), Some("saved"));
                let first = *first;
                sender::send_annotations(view, window, cx);
                assert_eq!(view.annotation.next, first, "second click must not queue a duplicate");

                let rejected = Arc::new(AnnotationReply {
                    id: first, revision: Some(9), capture: None, hit: None, reflow: None, failed_pin: Some(1),
                });
                view.annotation_reply(rejected.clone(), cx);
                assert!(view.annotation.pending.is_none());
                assert_eq!(view.annotation.editing(), Some(1));
                assert_eq!(view.address, "unsaved draft");
                assert!(view.error.as_ref().unwrap().contains("marker #1"));
                view.address = "updated draft".into();
                sender::send_annotations(view, window, cx);
                let Some((retry, Request::Capture(attempt))) = &view.annotation.pending else { panic!("expected a fresh capture") };
                assert!(*retry > first);
                assert_eq!(attempt.notes, vec![(1, "updated draft".to_owned())]);
                let retry = *retry;
                view.annotation_reply(rejected, cx);
                assert!(matches!(view.annotation.pending, Some((id, Request::Capture(_))) if id == retry));

                let capture = AnnotationCapture {
                    url, viewport: [320, 200], scroll: [0, 0],
                    marks: vec![annotation_element([10, 20, 30, 40])],
                    png: STANDARD.encode(encode(&RgbaImage::new(320, 200)).unwrap()), crops: None,
                };
                let (payload, files) = build_local_assets(&capture, &[(1, "updated draft".into())]).unwrap();
                assert_eq!(payload["annotations"][0]["user_request"], "updated draft");
                assert_eq!(files[0].0, "viewport.png");
                view.annotation_reply(Arc::new(AnnotationReply {
                    id: retry, revision: Some(9), capture: Some(capture), hit: None, reflow: None, failed_pin: None,
                }), cx);
                assert!(matches!(view.annotation.pending, Some((id, Request::Processing)) if id > retry),
                    "a fresh capture starts preparing local PNGs");
                assert_eq!(cx.read_from_clipboard().unwrap().text().as_deref(), Some("existing clipboard"));
                view.annotation.take_request();
                let attempt = SendAttempt {
                    recipient: recipient.clone(),
                    notes: vec![(1, "updated draft".into())],
                    capture_id: view.stream.as_ref().map(|stream| stream.id),
                    url: "https://app.test/".into(),
                };
                view.address = "edited after capture".into();
                sender::deliver(view, attempt, payload.to_string(), None, cx);
                assert_eq!(view.address, "edited after capture");
                assert!(view.annotation_active() && !view.annotation_send_pending());
                assert_eq!(cx.read_from_clipboard().unwrap().text().as_deref(), Some("existing clipboard"));
            });
        });
        client.close();
    }

    #[gpui::test]
    fn browser_annotation_process_change_blocks_send_and_keeps_draft(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let browser = app.new(|cx| BrowserView::new(control, cx));
            browser.update(app, |browser, cx| {
                browser.set_visible(true, false, cx);
                browser.seed_annotation_draft(window, cx);
                let id = browser.annotation.begin(Request::Processing);
                browser.revalidate_annotation_agent(Some((42, "pi")), cx);
                assert!(browser.annotation.expects(id));
                browser.revalidate_annotation_agent(Some((43, "pi")), cx);
                browser.assert_annotation_draft();
                assert!(browser.annotation.recipient_changed);
                assert!(!browser.annotation.expects(id));
            });
        });
    }

    #[gpui::test]
    fn browser_annotation_resize_keeps_draft_but_cancels_send_and_navigation_exits(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let browser = app.new(|cx| BrowserView::new(control, cx));
            browser.update(app, |browser, cx| {
                browser.activate_annotation((42, "pi"), window);
                browser.annotation.session.seed(1, Mark {
                    bounds: Some([10, 20, 30, 40]), hit_id: 2, comment: Some("saved".into()),
                });
                browser.annotation.session.start_edit(1).unwrap();
                browser.address = "unsaved draft".into();
                browser.annotation.begin(Request::Processing);
                browser.annotation_resize(cx);
                assert!(browser.annotation.active());
                assert_eq!(browser.annotation.editing(), Some(1));
                assert_eq!(browser.address, "unsaved draft");
                assert_eq!(browser.annotation.session.marks()[&1].comment.as_deref(), Some("saved"));
                assert!(browser.annotation.pending.is_none() && !browser.annotation_send_pending());
                browser.view_invalidated(cx);
                assert!(!browser.annotation.active() && browser.annotation.session.marks().is_empty());
                assert!(browser.address.is_empty());
                browser.activate_annotation((42, "pi"), window);
                browser.toggle_annotation(window, cx);
                assert!(!browser.annotation.active());
                assert!(browser.error.is_none());
            });
        });
    }

    #[gpui::test]
    fn annotation_resize_retires_old_capture_and_keeps_missing_pin_notes(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.set_visible(true, false, cx);
                let set_size = |view: &BrowserView, width| {
                    view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(width), px(200.))));
                };
                set_size(view, 320.);
                view.sync_stream(None, cx);
                let old = view.stream.unwrap().id;
                view.activate_annotation((42, "pi"), window);
                view.annotation.document = Some(("page".into(), "https://app.test/".into(), 9));
                view.annotation.scope = Some(("page".into(), 9, 320, 200));
                for pin in [1, 3] {
                    view.annotation.session.seed(pin, Mark {
                        bounds: Some([10, 20, 30, 40]), hit_id: u64::from(pin), comment: Some(format!("note {pin}")),
                    });
                }
                let old_request = bridge::begin_annotation_request(view, Request::Processing, cx);
                let frame = |id| BrowserFrame {
                    target: "page".into(), url: "https://app.test/".into(), title: String::new(),
                    width: 320, height: 200, jpeg: "fixture".into(), tabs: Vec::new(),
                    annotation_revision: Some(9), pointer_epoch: None, capture_id: Some(id),
                };
                let image = room_icon::downloaded(RgbaImage::new(320, 200));
                view.receive_frame(Arc::new(frame(old)), Some(image.clone()), cx);
                assert!(view.annotation_context_frame().is_some());
                view.adjust_stream_zoom(1, cx);
                assert_eq!(view.zoom_index, DEFAULT_ZOOM);
                assert_eq!(view.stream.unwrap().id, old);
                set_size(view, 0.);
                assert!(view.annotation_context_frame().is_none());
                assert!(view.annotation.pending.is_some());
                // A reply can arrive before layout_stream's deferred callback.
                assert!(view.retire_resizing_annotation_stream(cx));
                assert!(!view.accepts_capture(&frame(old)));
                assert!(view.annotation.pending.is_none());
                assert!(view.annotation.active() && view.annotation.reflow == Some(Reflow::AwaitingFrame));
                view.stream_change = None;
                view.sync_stream(None, cx);
                assert!(view.stream.is_none() && !view.can_retry_annotation_stream());
                assert!(view.stop_pending, "visible suspension must not queue Unstream");
                set_size(view, 320.);
                view.layout_stream(cx);
                assert!(view.stream_change.is_some());
                view.stream_change = None;
                view.sync_stream(None, cx);
                let resumed = view.stream.unwrap().id;
                assert!(!view.stop_pending, "replacement consumes the suspended subscription");
                assert_ne!(resumed, old);
                assert!(!view.can_retry_annotation_stream(), "initial frame is still pending");
                view.first_frame = None; // Simulate exhausted first-frame retries.
                assert!(view.can_retry_annotation_stream());
                view.retry_annotation_stream(cx);
                let stream = view.stream.unwrap().id;
                assert_ne!(stream, resumed);
                assert!(!view.accepts_capture(&frame(resumed)));
                assert!(view.accepts_capture(&frame(stream)));
                // Feed authorized replies through the normal reducer without a renderer or recipient.
                let request = || Request::Reflow(("page".into(), 9, 320, 200), vec![1, 3]);
                let first = bridge::begin_annotation_request(view, request(), cx);
                view.receive_frame(Arc::new(frame(stream)), Some(image), cx);
                let reply = |id, revision, reflow| Arc::new(AnnotationReply {
                    id, revision, capture: None, hit: None, reflow, failed_pin: None,
                });
                view.annotation_reply(reply(old_request, Some(9), None), cx);
                assert!(view.annotation.pending.is_some());
                view.annotation_reply(reply(first, None, None), cx);
                assert!(view.annotation.active() && view.annotation.reflow == Some(Reflow::Ready));
                let wrong_pins = bridge::begin_annotation_request(view, Request::Reflow(("page".into(), 9, 320, 200), vec![1, 2]), cx);
                view.annotation_reply(reply(wrong_pins, Some(9), Some(vec![None, None])), cx);
                assert!(view.annotation.reflow == Some(Reflow::Ready));
                assert_eq!(view.annotation.session.marks()[&1].bounds, Some([10, 20, 30, 40]));
                let retry = bridge::begin_annotation_request(view, request(), cx);
                view.annotation_reply(reply(first, Some(9), Some(vec![None, None])), cx);
                assert_eq!(view.annotation.session.marks()[&1].bounds, Some([10, 20, 30, 40]));
                view.annotation_reply(reply(retry, Some(9), Some(vec![Some([100, 50, 30, 40]), None])), cx);
                assert_eq!(view.annotation.session.marks()[&1].bounds, Some([100, 50, 30, 40]));
                assert_eq!(view.annotation.session.marks()[&1].hit_id, 1);
                assert_eq!(view.annotation.session.marks()[&3].bounds, None);
                assert_eq!(view.annotation.session.marks()[&3].comment.as_deref(), Some("note 3"));
                sender::send_annotations(view, window, cx);
                assert!(view.annotation.pending.is_none());
                assert_eq!(view.error.as_deref(), Some("Reselect missing markers before sending."));

                view.annotation_resize(cx);
                let navigated = BrowserFrame { url: "https://app.test/next".into(), ..frame(stream) };
                view.annotation_frame(&navigated, cx);
                assert!(!view.annotation.active() && view.annotation.session.marks().is_empty());
            });
        });
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[gpui::test]
    fn browser_cef_restores_overlay_after_capture_and_wheel_preserves_draft(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.fast = Some(FastBrowser::default());
                view.activate_annotation((42, "pi"), window);
                view.annotation.begin(Request::Processing);
                assert!(view.cef_overlay_can_sync(), "no overlay suspension after a validated capture");
                view.annotation.take_request();
                view.annotation.session.seed(1, Mark { bounds: Some([10, 20, 30, 40]), hit_id: 4, comment: Some("saved".into()) });
                view.annotation.session.start_edit(1).unwrap();
                view.address = "unsaved draft".into();
                view.cef_inspect_event(1, 30., 40., cx);
                view.annotation_pointer(30., 40., Pointer::Move, cx);
                assert!(view.annotation.pending.is_none(), "CEF motion must not issue native hit requests");
                view.cef_inspect_event(4, 30., 40., cx);
                assert_eq!(view.annotation.editing(), Some(1));
                assert_eq!(view.address, "unsaved draft");
                assert_eq!(view.annotation.session.marks()[&1].hit_id, 4);
                view.cef_inspect_event(3, 0., 0., cx);
                assert!(view.cef_overlay_can_sync());
            });
        });
    }

    #[gpui::test]
    fn browser_annotation_wheel_retires_stale_hit_without_replacing_stream(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.set_visible(true, false, cx);
                view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                view.sync_stream(None, cx);
                let id = view.stream.unwrap().id;
                view.receive_frame(
                    Arc::new(BrowserFrame { target: "page".into(), url: "https://example.test/".into(),
                        title: String::new(), width: 320, height: 200, jpeg: "fixture".into(), tabs: vec![],
                        pointer_epoch: None, annotation_revision: Some(5), capture_id: Some(id) }),
                    Some(room_icon::downloaded(RgbaImage::new(320, 200))), cx,
                );
                view.painted.set(true);
                view.activate_annotation((42, "pi"), window);
                view.annotation.pending = Some((1, Request::Hit(0, ("page".into(), 5, 320, 200))));
                view.annotation.deferred_click = Some((10., 10.));
                view.pointer(point(px(10.), px(10.)), Pointer::Wheel(point(px(0.), px(-20.))), cx);
                assert!(view.annotation.pending.is_none() && view.annotation.deferred_click.is_none());
                assert!(view.annotation.scroll_reflow.is_some());
                assert_eq!(view.stream.unwrap().id, id);
                let processing = view.annotation.begin(Request::Processing);
                view.pointer(point(px(10.), px(10.)), Pointer::Wheel(point(px(0.), px(-20.))), cx);
                assert!(matches!(view.annotation.pending, Some((id, Request::Processing)) if id == processing));
            });
        });
    }

    #[gpui::test]
    fn annotation_hide_or_cancel_stops_suspended_stream(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            for hide in [true, false] {
                let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
                let browser = app.new(|cx| BrowserView::new(control, cx));
                browser.update(app, |browser, cx| {
                    browser.set_visible(true, false, cx);
                    browser.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                    browser.sync_stream(None, cx);
                    assert!(browser.stream.is_some());
                    browser.activate_annotation((42, "pi"), window);
                    browser.viewport.set(Bounds::default());
                    browser.layout_stream(cx);
                    browser.stream_change = None;
                    browser.sync_stream(None, cx);
                    assert!(browser.stream.is_none() && browser.stop_pending);
                    if hide {
                        browser.set_visible(false, false, cx);
                    } else {
                        browser.toggle_annotation(window, cx);
                    }
                    assert!(!browser.annotation.active());
                    assert!(browser.stream.is_none() && !browser.stop_pending, "Unstream must be queued when annotation ends");
                });
            }
        });
    }

    #[gpui::test]
    fn annotation_timeout_discards_deferred_click(cx: &mut gpui::TestAppContext) {
        let timer = cx.executor();
        let cx = cx.add_empty_window();
        let view = cx.update(|window, app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            app.new(|cx| {
                let mut view = BrowserView::new(control, cx);
                view.annotation.session.activate();
                bridge::begin_annotation_request(&mut view, Request::Hit(0, ("page".into(), 1, 320, 200)), cx);
                view.annotation_click_window(window);
                view.annotation_pointer(20., 30., Pointer::Click, cx);
                assert_eq!(view.annotation.deferred_click, Some((20., 30.)));
                assert!(view.annotation.click_window.is_some());
                view
            })
        });
        cx.run_until_parked();
        timer.advance_clock(FRAME_TIMEOUT);
        cx.run_until_parked();
        cx.update(|_, app| {
            let annotation = &view.read(app).annotation;
            assert!(annotation.pending.is_none());
            assert!(annotation.deferred_click.is_none());
            assert!(annotation.click_window.is_none());
        });
    }

    #[gpui::test]
    fn annotation_hit_survives_decode_before_paint_but_not_stale_revision(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let _view = app.new(|cx| {
                let mut view = BrowserView::new(control, cx);
                view.set_visible(true, false, cx);
                view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                view.sync_stream(None, cx);
                view.annotation.session.activate();
                view.annotation.pending = Some((1, Request::Hit(1, ("page".into(), 9, 320, 200))));
                view.receive_frame(
                    Arc::new(BrowserFrame {
                        target: "page".into(),
                        url: "https://app.test/".into(),
                        title: String::new(),
                        width: 320,
                        height: 200,
                        jpeg: String::new(),
                        tabs: Vec::new(),
                        annotation_revision: Some(9),
                        pointer_epoch: None,
                        capture_id: Some(view.stream.unwrap().id),
                    }),
                    Some(room_icon::downloaded(RgbaImage::new(320, 200))),
                    cx,
                );
                assert!(view.displayed().is_none());
                let reply = |id, revision| {
                    Arc::new(AnnotationReply {
                        id,
                        revision: Some(revision),
                        capture: None,
                        reflow: None,
                        failed_pin: None,
                        hit: Some(AnnotationElement {
                            tag: "p".into(),
                            bounds: [10, 20, 30, 40],
                            id: String::new(),
                            classes: Vec::new(),
                            selector: "p:nth-child(1)".into(),
                            html: "<p></p>".into(),
                            styles: BTreeMap::new(),
                            component: None,
                            source: None,
                        }),
                    })
                };
                view.annotation_reply(reply(1, 9), cx);
                assert_eq!(
                    view.annotation.session.marks().get(&1).unwrap().bounds,
                    Some([10, 20, 30, 40])
                );
                view.annotation.pending = Some((2, Request::Hit(2, ("page".into(), 8, 320, 200))));
                view.annotation_reply(reply(2, 8), cx);
                assert!(!view.annotation.session.marks().contains_key(&2));
                view
            });
        });
    }

    #[test]
    fn annotation_crop_clips_but_never_accepts_an_empty_region() {
        assert_eq!(clip([-2, 9, 8, 10], 20, 12), Some((0, 9, 6, 3)));
        assert_eq!(clip([-10, 3, 8, 2], 20, 12), None);
        assert_eq!(clip([17, 1, 20, 1], 20, 12), Some((17, 1, 3, 1)));
    }

    #[cfg(unix)]
    #[test]
    fn annotation_pruning_only_removes_expired_batches_inside_its_root() {
        let sandbox = tempfile::tempdir().unwrap();
        let private = sandbox.path().join("private");
        std::fs::create_dir(&private).unwrap();
        let stale = private.join(format!("{ASSET_PREFIX}Stale1"));
        let recent = private.join(format!("{ASSET_PREFIX}Recent"));
        let unrelated = sandbox.path().join(format!("{ASSET_PREFIX}Other1"));
        for path in [&stale, &recent, &unrelated] {
            std::fs::create_dir(path).unwrap();
        }
        for path in [&stale, &unrelated] {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(SystemTime::now() - ASSET_TTL - Duration::from_secs(3))
                .unwrap();
        }
        prune_annotation_files(&private);
        assert!(!stale.exists());
        assert!(recent.is_dir());
        assert!(unrelated.is_dir());
    }
}
