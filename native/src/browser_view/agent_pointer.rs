use super::*;
use ddg_agents_proto::host::{
    BROWSER_AGENT_MAX_SEQUENCE, BrowserAgentCompletion, BrowserAgentMode, BrowserAgentResult, BrowserAgentWork,
};
use ddg_agents_transport::{client::BrowserParent, service_bridge::{AgentResponse, BrowserPointerEvent}};
use std::future::{Future as _, poll_fn};

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const POLL_DEADLINE: Duration = Duration::from_millis(400);
const HOST_LEASE_TTL: Duration = Duration::from_millis(500);
const MODE: BrowserAgentMode = BrowserAgentMode::Control;
const MAX_PENDING: usize = 16;
const CLICK_RING: Duration = Duration::from_millis(350);

#[derive(Default)]
pub(super) struct AgentPointer {
    binding: Option<(BrowserParent, tokio::runtime::Handle)>,
    cooldown: Option<Rc<Cell<Option<Instant>>>>,
    selected: bool,
    pending_agent: Option<PendingAgent>,
    opted_agent: Option<annotation::AnnotationAgent>,
    confirm_agent: Option<(annotation::AnnotationAgent, ConsentPage)>,
    consent_page: Option<ConsentPage>,
    input_deadline: Option<Instant>,
    active: Option<ActivePointer>,
    retry_after: Option<Instant>,
    retry: Option<Task<()>>,
}

struct PendingAgent {
    agent: annotation::AnnotationAgent,
    requested: bool,
    fallback_commits: u64,
}

#[derive(PartialEq, Eq)]
pub(super) struct ConsentPage {
    url: String,
    document: PageIdentity,
}

#[derive(PartialEq, Eq)]
enum PageIdentity {
    #[cfg(all(target_os = "macos", debug_assertions))]
    Cef { document: u64, address: Option<u64> },
    Frame(String, u64),
}

impl ConsentPage {
    fn from_frame(frame: &BrowserFrame) -> Option<Self> {
        let scope = PointerScope::for_frame(frame)?;
        Some(Self { url: frame.url.clone(), document: PageIdentity::Frame(scope.target, scope.epoch) })
    }
}

struct ActivePointer {
    grant: String,
    scope: PointerScope,
    sequence: u64,
    last_request: u64,
    request: Option<(u64, u64)>, // JS sequence and host request ID
    completed: Option<BrowserAgentCompletion>,
    pending: HashMap<u64, (bool, UnitPoint)>,
    position: Option<UnitPoint>,
    click: Option<(UnitPoint, Instant)>,
    _poll: Task<()>,
}

impl ActivePointer {
    fn receive_result(&mut self, response: AgentResponse) {
        if let Some((sequence, id)) = self.request
            && self.grant == response.grant && sequence == response.sequence
        {
            self.request = None;
            self.completed = Some(BrowserAgentCompletion { id, result: response.result });
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PointerScope {
    target: String,
    origin: String,
    epoch: u64,
}

impl PointerScope {
    fn for_frame(frame: &BrowserFrame) -> Option<Self> {
        let epoch = frame.pointer_epoch?;
        let url = url::Url::parse(&frame.url).ok()?;
        matches!(url.scheme(), "http" | "https").then(|| Self {
            target: frame.target.clone(),
            origin: url.origin().ascii_serialization(),
            epoch,
        })
    }

    fn matches(&self, frame: &BrowserFrame) -> bool {
        frame.target == self.target && Self::for_frame(frame).as_ref() == Some(self)
    }
}

#[derive(Clone, Copy)]
struct UnitPoint(f32, f32);

impl UnitPoint {
    fn new(x: f32, y: f32) -> Option<Self> {
        ((0. ..1.).contains(&x) && (0. ..1.).contains(&y)).then_some(Self(x, y))
    }

    fn scale(self, width: f32, height: f32) -> (f32, f32) {
        (self.0 * width, self.1 * height)
    }

    fn in_image(self, bounds: Bounds<Pixels>) -> Point<Pixels> {
        let (x, y) = self.scale(bounds.size.width.into(), bounds.size.height.into());
        bounds.origin + point(px(x), px(y))
    }
}

impl AgentPointer {
    fn is_current(&self) -> bool {
        self.selected && self.binding.as_ref().is_some_and(|(parent, _)| parent.is_current())
    }

    fn grant_scope(&self, frame: &BrowserFrame, now: Instant) -> Option<PointerScope> {
        if self.selected && self.active.is_none()
            && self.retry_after.is_none_or(|retry| now >= retry)
            && self.cooldown.as_ref().and_then(|until| until.get()).is_none_or(|until| now >= until)
        {
            PointerScope::for_frame(frame)
        } else {
            None
        }
    }

    pub(super) fn scope_changed(&self, frame: Option<&BrowserFrame>) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| !frame.is_some_and(|frame| active.scope.matches(frame)))
    }
}

impl BrowserView {
    pub(super) fn tools_recipient(&self, pointer: bool, cx: &Context<Self>) -> Result<annotation::Recipient, &'static str> {
        let (desktop, ticket) = self.panel.as_ref().ok_or("Select a local agent Browser.")?;
        let pin = self.tools_parent.as_ref().ok_or("No local agent was pinned to this Browser.")?;
        if self.tools_run.as_ref().is_some_and(|run| !run.get()) { return Err("The original agent run is closing."); }
        desktop.read_with(cx, |desktop, _| desktop.browser_tools_recipient(*ticket, pin, pointer))
            .unwrap_or(Err("The local agent connection changed."))
    }

    fn opted_agent_current(&self, cx: &Context<Self>) -> bool {
        let Some(agent) = self.agent_pointer.opted_agent else { return true };
        if self.tools_run.as_ref().is_some_and(|run| !run.get())
            || self.local_agent_page() != self.agent_pointer.consent_page { return false; }
        let Some(((desktop, ticket), pin)) = self.panel.as_ref().zip(self.tools_parent.as_ref()) else { return false };
        desktop.read_with(cx, |desktop, _| {
            desktop.browser_tools_context(*ticket, pin, true).is_some_and(|(tab, foreground)| {
                tab.agent_profile.is_some() && foreground == agent
            })
        }).unwrap_or(false)
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_document_page(&self) -> Option<ConsentPage> {
        let view = self.fast.as_ref()?.page.view.as_ref()?;
        if view.navigation_state().2 { return None; }
        let address = view.address_revision();
        if address == Some(0) { return None; }
        Some(ConsentPage {
            url: view.current_url()?,
            document: PageIdentity::Cef { document: view.document_revision()?, address },
        })
    }

    pub(super) fn local_agent_page(&self) -> Option<ConsentPage> {
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &self.fast {
            fast.viewport_size?;
            return self.cef_document_page();
        }
        ConsentPage::from_frame(self.agent_frame()?)
    }

    pub(crate) fn pending_local_agent(&self) -> Option<annotation::AnnotationAgent> {
        self.agent_pointer.pending_agent.as_ref().map(|pending| pending.agent)
    }

    pub(crate) fn arm_local_agent(&mut self, agent: annotation::AnnotationAgent, cx: &mut Context<Self>) {
        if !self.host_backed && !self.needs_profile && self.tools_parent.is_some() {
            self.agent_pointer.pending_agent = Some(PendingAgent {
                agent, requested: false, fallback_commits: 0,
            });
            cx.notify();
        }
    }

    pub(super) fn local_agent_navigation(&mut self, first_address: bool, cx: &mut Context<Self>) {
        if let Some(pending) = &mut self.agent_pointer.pending_agent && !pending.requested && first_address {
            pending.requested = true;
            return;
        }
        self.stop_local_agent(cx);
    }

    pub(super) fn local_agent_commits(&mut self, count: u64, cx: &mut Context<Self>) {
        if let Some(pending) = &mut self.agent_pointer.pending_agent && pending.requested {
            pending.fallback_commits = pending.fallback_commits.saturating_add(count);
            if pending.fallback_commits > 1 { self.stop_local_agent(cx); }
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn observe_pending_cef(&mut self, revision: u64, address: Option<u64>, cx: &mut Context<Self>) {
        // Older shims cannot prove that the first URL has not already been replaced.
        if self.pending_local_agent().is_some() && (revision > 2 || address.is_none_or(|revision| revision > 1)) {
            self.stop_local_agent(cx);
        }
    }

    pub(super) fn activate_pending_local_agent(&mut self, cx: &mut Context<Self>) {
        if !self.input_visible || self.annotation.active() { return; }
        let Some(pending) = self.agent_pointer.pending_agent.as_ref().filter(|p| p.requested) else { return };
        let Some(page) = self.local_agent_page() else { return };
        if match &page.document {
            #[cfg(all(target_os = "macos", debug_assertions))]
            PageIdentity::Cef { document, address } => *document != 2 || *address != Some(1),
            PageIdentity::Frame(..) => pending.fallback_commits != 1,
        } { return; }
        let expected = self.agent_pointer.pending_agent.take().unwrap().agent;
        self.enable_local_agent_page(expected, page, cx);
    }

    pub(crate) fn local_agent_enabled(&self) -> bool { self.agent_pointer.opted_agent.is_some() }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn local_input_live(&self, cx: &Context<Self>) -> bool {
        self.input_visible && !self.annotation.active()
            && self.agent_pointer.input_deadline.is_some_and(|until| Instant::now() < until)
            && self.agent_pointer.active.as_ref().is_some_and(|active| self.agent_scope_current(&active.grant, cx))
    }

    pub(crate) fn stop_local_agent(&mut self, cx: &mut Context<Self>) {
        let pending = self.agent_pointer.pending_agent.take().is_some();
        let confirming = self.agent_pointer.confirm_agent.take().is_some();
        if self.agent_pointer.opted_agent.take().is_some() {
            self.set_agent_pointer_target(false, cx);
            self.agent_pointer.binding = None;
            self.agent_pointer.consent_page = None;
            self.agent_pointer.input_deadline = None;
            self.agent_metadata = None;
            self.pending_probe = None;
            cx.notify();
        } else if confirming || pending {
            cx.notify();
        }
    }

    pub(crate) fn revalidate_local_agent_foreground(&mut self, current: Option<annotation::AnnotationAgent>, cx: &mut Context<Self>) {
        if self.pending_local_agent().is_some() && self.pending_local_agent() != current
            || self.agent_pointer.opted_agent.is_some() && self.agent_pointer.opted_agent != current
            || self.agent_pointer.confirm_agent.as_ref().is_some_and(|(agent, _)| Some(*agent) != current) {
            self.stop_local_agent(cx);
        }
    }

    pub(super) fn revalidate_local_agent(&mut self, cx: &mut Context<Self>) {
        if self.local_agent_enabled() && (!self.input_visible || !self.opted_agent_current(cx)) {
            self.stop_local_agent(cx);
        }
    }

    pub(super) fn local_agent_row() -> Stateful<Div> {
        div().id("browser-agent-controls").debug_selector(|| "browser-agent-controls".into())
            .flex().flex_none().h_6().items_center().gap_1().px_2().overflow_hidden()
    }

    pub(super) fn local_agent_controls(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let row = Self::local_agent_row();
        if let Some((_, agent)) = self.pending_local_agent().or(self.agent_pointer.opted_agent) {
            let status = if self.pending_local_agent().is_some() { "pending" } else { "active" };
            return Some(row
                .child(widgets::action_button(cx, "browser-agent-stop", "Stop", |this: &mut Self, _, cx| {
                    this.stop_local_agent(cx);
                }).debug_selector(|| "browser-agent-stop".into()).flex_none()
                    .tooltip(|_, cx| cx.new(|_| AgentTooltip("Stop agent control".into(), 120.)).into()))
                .child(div().min_w_0().truncate().text_xs().child(format!("{agent} · control {status}"))));
        }
        if !self.input_visible || self.annotation.active() || self.local_agent_page().is_none() || self.tools_recipient(true, cx).is_err() {
            return None;
        }
        if self.agent_pointer.confirm_agent.is_some() {
            return Some(row
                .child(widgets::action_button(cx, "browser-agent-cancel", "Cancel", |this: &mut Self, _, cx| this.stop_local_agent(cx)).flex_none())
                .child(widgets::action_button(cx, "browser-agent-enable", "Allow agent to read and control this page", Self::enable_local_agent)));
        }
        Some(row.child(widgets::action_button(cx, "browser-agent-tools", "Agent control…", |this: &mut Self, _, cx| {
            this.agent_pointer.confirm_agent = this.tools_recipient(true, cx).ok().map(|recipient| recipient.agent)
                .zip(this.local_agent_page());
            cx.notify();
        })))
    }

    fn enable_local_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((expected, page)) = self.agent_pointer.confirm_agent.take() else { return };
        if !window.is_window_active() || !self.input_visible || self.annotation.active()
            || self.local_agent_page().as_ref() != Some(&page) {
            cx.notify();
            return;
        }
        self.enable_local_agent_page(expected, page, cx);
    }

    fn enable_local_agent_page(&mut self, expected: annotation::AnnotationAgent, page: ConsentPage, cx: &mut Context<Self>) {
        let recipient = match self.tools_recipient(true, cx) {
            Ok(recipient) if recipient.agent == expected => recipient,
            _ => {
                self.error = Some("The local agent changed; nothing was enabled.".into());
                cx.notify();
                return;
            }
        };
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.uses_cef() && let Err(error) = self.ensure_cef_tools(cx) {
            self.error = Some(error.into());
            cx.notify();
            return;
        }
        let cooldown = self.agent_pointer.cooldown.clone().unwrap_or_default();
        let annotation::RecipientBinding::Local(binding) = recipient.binding else { return };
        self.bind_agent_pointer(binding, recipient.runtime, cooldown);
        self.agent_pointer.opted_agent = Some(expected);
        self.agent_pointer.consent_page = Some(page);
        self.set_agent_pointer_target(true, cx);
        self.error = None;
        cx.notify();
    }

    pub(crate) fn set_local_agent_cooldown(&mut self, cooldown: Rc<Cell<Option<Instant>>>) {
        self.agent_pointer.cooldown = Some(cooldown);
    }

    pub(crate) fn bind_agent_pointer(
        &mut self,
        parent: BrowserParent,
        runtime: tokio::runtime::Handle,
        cooldown: Rc<Cell<Option<Instant>>>,
    ) {
        self.agent_pointer.binding = Some((parent, runtime));
        self.agent_pointer.cooldown = Some(cooldown);
    }

    pub(crate) fn set_agent_pointer_target(&mut self, selected: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.agent_pointer.selected, selected) != selected {
            self.agent_metadata = None;
            if selected && self.input_visible {
                self.start_agent_pointer(cx);
            }
            self.wake_hidden_probe(cx);
        }
        if !selected {
            self.stop_agent_pointer(cx);
        }
    }

    pub(super) fn has_agent_grant(&self) -> bool {
        self.agent_pointer.active.is_some()
    }

    pub(super) fn agent_grant_delay(&self, now: Instant) -> Option<Duration> {
        let agent = &self.agent_pointer;
        agent.retry_after.into_iter().chain(agent.cooldown.as_ref().and_then(|until| until.get()))
            .max().map(|until| until.saturating_duration_since(now))
    }

    pub(super) fn captures_for_agent(&self) -> bool {
        self.agent_pointer.is_current()
    }

    pub(super) fn watch_agent_pointer(control: &BrowserControl, cx: &mut Context<Self>) {
        use tokio::sync::broadcast::error::RecvError;
        let mut events = control.pointer_events();
        cx.spawn(async move |view, cx| {
            loop {
                let event = events.recv().await;
                if matches!(event, Err(RecvError::Closed)) {
                    break;
                }
                if view
                    .update(cx, |this, cx| match event {
                        Ok(event) => this.agent_pointer_event(event, cx),
                        Err(_) => this.retry_agent_pointer(cx),
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn revoke_agent_pointer(&mut self) -> bool {
        self.agent_pointer.retry = None;
        self.agent_pointer.input_deadline = None;
        let active = self.agent_pointer.active.take();
        let had_grant = active.is_some();
        if let Some(active) = active {
            let deadline = Instant::now() + POLL_DEADLINE;
            // A canceled poll may still reach the host. Hold off every sibling until
            // that poll's deadline plus the lifetime of a lease it may have renewed.
            if let Some(cooldown) = &self.agent_pointer.cooldown {
                cooldown.set(Some(deadline + HOST_LEASE_TTL));
            }
            drop(active._poll);
            let _ = self.control.view(BrowserViewOp::AgentStop);
            if let Some((parent, runtime)) = self.agent_pointer.binding.clone() {
                let grant = active.grant;
                runtime.spawn(async move {
                    if Instant::now() < deadline {
                        let _ = tokio::time::timeout_at(deadline.into(), parent.pointer_poll(&grant, Some(MODE), None, true)).await;
                    }
                });
            }
        }
        had_grant
    }

    pub(crate) fn stop_agent_pointer(&mut self, cx: &mut Context<Self>) {
        if self.revoke_agent_pointer() {
            cx.notify();
        }
    }

    pub(crate) fn disconnect_agent_pointer(&mut self, cx: &mut Context<Self>) {
        self.stop_local_agent(cx);
        self.set_agent_pointer_target(false, cx);
        self.agent_pointer.binding = None;
        self.agent_pointer.cooldown = None;
    }

    fn retry_agent_pointer(&mut self, cx: &mut Context<Self>) {
        self.agent_pointer.retry_after = Some(Instant::now() + HOST_LEASE_TTL);
        self.stop_agent_pointer(cx);
        if self.input_visible {
            self.start_agent_pointer(cx);
        } else {
            self.agent_metadata = None;
            self.wake_hidden_probe(cx);
        }
    }

    pub(super) fn start_agent_pointer(&mut self, cx: &mut Context<Self>) {
        if self.annotation.active() { return; }
        if !self.opted_agent_current(cx) {
            self.stop_local_agent(cx);
            return;
        }
        let Some((parent, runtime)) = self.agent_pointer.binding.clone().filter(|(parent, _)| parent.is_current()) else {
            return;
        };
        if !self.agent_pointer.selected || self.agent_pointer.active.is_some() { return; }
        let Some(frame) = self.agent_frame().filter(|frame| frame.pointer_epoch.is_some()) else { return; };
        let now = Instant::now();
        let Some(scope) = self.agent_pointer.grant_scope(frame, now) else {
            if self.agent_pointer.retry.is_none()
                && let Some(delay) = self.agent_grant_delay(now).filter(|delay| !delay.is_zero())
            {
                // Cooldown expiry must wake a grant even when a static page never paints again.
                self.agent_pointer.retry = Some(cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(delay).await;
                    let _ = view.update(cx, |this, cx| {
                        this.agent_pointer.retry = None;
                        this.start_agent_pointer(cx);
                    });
                }));
            }
            return;
        };
        self.agent_pointer.retry = None;
        let mut bytes = [0u8; 32];
        if ddg_agents_proto::id::fill_csprng(&mut bytes).is_err() {
            self.retry_agent_pointer(cx);
            return;
        }
        let grant = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        if self
            .control
            .view(BrowserViewOp::AgentGrant {
                target: &scope.target,
                origin: &scope.origin,
                grant: &grant,
                epoch: scope.epoch,
                mode: MODE,
            })
            .is_err()
        {
            self.retry_agent_pointer(cx);
            return;
        }
        let poll_grant = grant.clone();
        let poll = cx.spawn(async move |view, cx| {
            let mut deadline = Instant::now() + POLL_DEADLINE;
            loop {
                let Ok(Some(completed)) = view.update(cx, |this, cx| {
                    if !this.agent_scope_current(&poll_grant, cx) { return None; }
                    Some(this.agent_pointer.active.as_mut()?.completed.take())
                }) else {
                    let _ = view.update(cx, |this, cx| {
                        if this.agent_pointer.active.as_ref().is_some_and(|a| a.grant == poll_grant) {
                            this.stop_local_agent(cx);
                            this.stop_agent_pointer(cx);
                        }
                    });
                    break;
                };
                let started = Instant::now();
                let result = if started < deadline {
                    // Cancel the RPC future when the local grant is revoked.
                    let mut poll = std::pin::pin!(async {
                        tokio::time::timeout_at(deadline.into(), parent.pointer_poll(&poll_grant, Some(MODE), completed, false)).await
                    });
                    poll_fn(|cx| {
                        let _runtime = runtime.enter();
                        poll.as_mut().poll(cx)
                    }).await.ok().and_then(Result::ok).filter(|_| Instant::now() < deadline)
                } else {
                    None
                };
                let keep_polling = view.update(cx, |this, cx| {
                    if !this.agent_pointer.active.as_ref().is_some_and(|active| active.grant == poll_grant) {
                        return false;
                    }
                    match result {
                        Some(result) if this.agent_scope_current(&poll_grant, cx) => {
                            if let Some(action) = result.action {
                                this.queue_agent_pointer(action.click, action.x, action.y);
                            }
                            if let Some(work) = result.request {
                                if !this.queue_agent_request(work) {
                                    this.retry_agent_pointer(cx);
                                    return false;
                                }
                            }
                        }
                        _ => {
                            this.retry_agent_pointer(cx);
                            return false;
                        }
                    }
                    true
                });
                if !matches!(keep_polling, Ok(true)) {
                    break;
                }
                deadline = started + POLL_DEADLINE;
                // Poll at a start-to-start cadence, not an extra delay after the RTT.
                if let Some(delay) = POLL_INTERVAL.checked_sub(started.elapsed()) {
                    cx.background_executor().timer(delay).await;
                }
            }
        });
        self.agent_pointer.retry_after = None;
        self.agent_pointer.active = Some(ActivePointer {
            grant,
            scope,
            sequence: 0,
            last_request: 0,
            request: None,
            completed: None,
            pending: HashMap::new(),
            position: None,
            click: None,
            _poll: poll,
        });
        cx.notify();
    }

    fn agent_scope_current(&self, grant: &str, cx: &Context<Self>) -> bool {
        self.opted_agent_current(cx) && self.agent_pointer.is_current()
            && self.agent_pointer.active.as_ref().is_some_and(|active| {
                active.grant == grant && self.agent_frame().is_some_and(|frame| active.scope.matches(frame))
            })
    }

    fn queue_agent_request(&mut self, work: BrowserAgentWork) -> bool {
        let Some(active) = self.agent_pointer.active.as_mut() else { return false; };
        if work.id <= active.last_request || !work.request.allowed(Some(MODE))
            || active.request.is_some() || active.completed.is_some()
            || active.sequence == BROWSER_AGENT_MAX_SEQUENCE
        {
            return false;
        }
        active.last_request = work.id;
        let sequence = active.sequence + 1;
        let PointerScope { target, origin, .. } = &active.scope;
        if self.control.view(BrowserViewOp::AgentRequest {
            target, origin, grant: &active.grant, sequence, request: &work.request,
        }).is_ok() {
            active.sequence = sequence;
            active.request = Some((sequence, work.id));
            self.agent_pointer.input_deadline = Some(Instant::now() + POLL_DEADLINE);
        } else {
            active.request = None;
            active.completed = Some(BrowserAgentCompletion { id: work.id, result: BrowserAgentResult::failure() });
        }
        true
    }

    fn queue_agent_pointer(&mut self, click: bool, x: f32, y: f32) {
        let Some(active) = &self.agent_pointer.active else {
            return;
        };
        if active.pending.len() >= MAX_PENDING
            || active.sequence == BROWSER_AGENT_MAX_SEQUENCE
        {
            return;
        }
        let Some(frame) = self.agent_frame().filter(|frame| active.scope.matches(frame)) else {
            return;
        };
        let requested = if self.uses_cef() {
            self.viewport_size()
        } else if self.input_visible {
            self.stream_size()
        } else {
            self.pending_probe.map(|(_, _, size)| size)
        };
        if requested.is_some_and(|size| size != (frame.width, frame.height)) {
            return;
        }
        let Some(position) = UnitPoint::new(x, y) else {
            return;
        };
        let (x, y) = position.scale(frame.width as f32, frame.height as f32);
        let PointerScope { target, origin, .. } = &active.scope;
        let sequence = active.sequence + 1;
        let grant = &active.grant;
        let op = if click {
            BrowserViewOp::AgentClick {
                target,
                origin,
                grant,
                sequence,
                x,
                y,
            }
        } else {
            BrowserViewOp::AgentMove {
                target,
                origin,
                grant,
                sequence,
                x,
                y,
            }
        };
        if self.control.view(op).is_err() {
            return;
        }
        let active = self.agent_pointer.active.as_mut().unwrap();
        active.sequence = sequence;
        active.pending.insert(sequence, (click, position));
        self.agent_pointer.input_deadline = Some(Instant::now() + POLL_DEADLINE);
    }

    fn agent_pointer_event(&mut self, event: BrowserPointerEvent, cx: &mut Context<Self>) {
        let event = match event {
            BrowserPointerEvent::Annotation(reply) => {
                self.annotation_reply(reply, cx);
                return;
            }
            BrowserPointerEvent::Result(response) => {
                if self.agent_scope_current(&response.grant, cx) {
                    let active = self.agent_pointer.active.as_mut().unwrap();
                    active.receive_result(response);
                }
                return;
            }
            BrowserPointerEvent::Dispatched(ref ack) if !self.agent_scope_current(&ack.grant, cx) => return,
            other => other,
        };
        let Some(active) = self.agent_pointer.active.as_mut() else {
            return;
        };
        let ack = match event {
            BrowserPointerEvent::Revoked(event) => {
                if event.grant == active.grant {
                    if self.local_agent_enabled() { self.stop_local_agent(cx); }
                    else { self.retry_agent_pointer(cx); }
                }
                return;
            }
            BrowserPointerEvent::Dispatched(ack) if ack.grant == active.grant => ack,
            _ => return,
        };
        let Some((click, position)) = active.pending.remove(&ack.sequence) else {
            return;
        };
        if !ack.dispatched {
            return;
        }
        active.position = Some(position);
        if click {
            active.click = Some((position, Instant::now() + CLICK_RING));
            cx.spawn(async move |view, cx| {
                cx.background_executor().timer(CLICK_RING).await;
                let _ = view.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn agent_pointer_overlay(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let active = self.agent_pointer.active.as_ref()?;
        self.frame.as_ref()?;
        if !self.input_visible || self.awaiting_fresh_frame || !self.agent_scope_current(&active.grant, cx) {
            return None;
        }
        let position = active.position?;
        let click = active.click;
        Some(
            canvas(
                |_, _, _| {},
                move |image, _, window, cx| {
                    window.with_content_mask(Some(ContentMask { bounds: image }), |window| {
                        if let Some((click, _)) =
                            click.filter(|(_, expires)| Instant::now() < *expires)
                        {
                            let point = click.in_image(image) - point(px(12.), px(12.));
                            window.paint_quad(quad(
                                Bounds::new(point, size(px(24.), px(24.))),
                                px(12.),
                                rgba(0xffba4328),
                                px(2.),
                                rgb(0xffba43),
                                gpui::BorderStyle::Solid,
                            ));
                        }
                        paint_agent_arrow(position.in_image(image), image, window, cx);
                    });
                },
            )
            .absolute()
            .inset_0(),
        )
    }
}

fn paint_agent_arrow(tip: Point<Pixels>, image: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let color = rgb(0xffba43);
    let sx = if image.right() - tip.x < px(16.) {
        -1.
    } else {
        1.
    };
    let sy = if image.bottom() - tip.y < px(21.) {
        -1.
    } else {
        1.
    };
    let at = |x: f32, y: f32| tip + point(px(sx * x), px(sy * y));
    let vertices = [
        tip,
        at(14., 10.),
        at(8., 11.),
        at(10., 17.),
        at(6., 19.),
        at(4., 13.),
        at(0., 16.),
    ];
    let mut outline = gpui::PathBuilder::stroke(px(2.));
    outline.add_polygon(&vertices, true);
    if let Ok(path) = outline.build() {
        window.paint_path(path, rgb(0x231b0f));
    }
    let mut arrow = gpui::PathBuilder::fill();
    arrow.add_polygon(&vertices, true);
    if let Ok(path) = arrow.build() {
        window.paint_path(path, color);
    }
    let line = window.text_system().shape_line(
        "Agent".into(),
        px(11.),
        &[TextRun {
            len: "Agent".len(),
            font: window.text_style().font(),
            color: color.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    );
    let label_size = size(line.width + px(8.), px(16.));
    let left = if image.right() - tip.x >= px(16.) + label_size.width {
        tip.x + px(16.)
    } else {
        tip.x - px(16.) - label_size.width
    };
    let label = point(
        left.min(image.right() - label_size.width).max(image.left()),
        tip.y
            .min(image.bottom() - label_size.height)
            .max(image.top()),
    );
    window.paint_quad(fill(Bounds::new(label, label_size), rgb(0x231b0f)));
    let _ = line.paint(label + point(px(4.), px(0.)), label_size.height, window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;
    use ddg_agents_transport::service_bridge::{
        PointerDispatch, PointerRevocation, browser_control,
    };

    #[gpui::test]
    fn browser_agent_stop_fits_narrow_panel_and_promotion_keeps_viewport(cx: &mut gpui::TestAppContext) {
        struct Panel(Entity<BrowserView>);
        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(92.)).h(px(240.)).flex().flex_col().child(self.0.clone())
            }
        }
        let (control, _commands) = browser_control();
        let (panel, cx) = cx.add_window_view(|_, cx| Panel(cx.new(|cx| {
            let mut browser = BrowserView::new(control, cx);
            browser.set_visible(true, false, cx);
            browser.agent_pointer.pending_agent = Some(PendingAgent {
                agent: (42, "claude-code"), requested: false, fallback_commits: 0,
            });
            browser
        })));
        cx.update(|window, app| window.draw(app).clear());
        let stop = cx.debug_bounds("browser-agent-stop").expect("Stop is painted in the narrow panel");
        let row = cx.debug_bounds("browser-agent-controls").expect("agent controls row is painted");
        assert!(stop.left() >= row.left() && stop.right() <= row.right());
        assert!(row.size.width <= px(92.));
        let before = cx.update(|_, app| panel.read(app).0.read(app).viewport.get());
        assert!(before.size.height > px(0.));
        cx.update(|_, app| panel.read(app).0.clone().update(app, |browser, cx| {
            // Exercise the layout states without opening a browser or acquiring a grant.
            browser.agent_pointer.opted_agent = browser.agent_pointer.pending_agent.take().map(|p| p.agent);
            cx.notify();
        }));
        cx.update(|window, app| window.draw(app).clear());
        assert_eq!(cx.debug_bounds("browser-agent-stop"), Some(stop));
        assert_eq!(cx.update(|_, app| panel.read(app).0.read(app).viewport.get()), before);
        cx.simulate_click(stop.center(), Modifiers::none());
        cx.update(|_, app| assert!(!panel.read(app).0.read(app).local_agent_enabled()));
    }

    #[gpui::test]
    fn annotation_keeps_painted_pending_agent_row_geometry(cx: &mut gpui::TestAppContext) {
        assert_annotation_keeps_painted_geometry(cx, Some(Control::Pending), None);
    }

    #[gpui::test]
    fn annotation_keeps_painted_active_agent_row_geometry(cx: &mut gpui::TestAppContext) {
        assert_annotation_keeps_painted_geometry(cx, Some(Control::Active), Some("Previous browser error"));
    }

    #[gpui::test]
    fn annotation_keeps_painted_previous_error_geometry_without_agent_row(cx: &mut gpui::TestAppContext) {
        assert_annotation_keeps_painted_geometry(cx, None, Some("Previous browser error\nSecond line"));
    }

    #[gpui::test]
    fn annotation_keeps_painted_manual_pi_geometry_without_agent_row(cx: &mut gpui::TestAppContext) {
        assert_annotation_keeps_painted_geometry(cx, None, None);
    }

    enum Control { Pending, Active }

    fn assert_annotation_keeps_painted_geometry(
        cx: &mut gpui::TestAppContext,
        control_state: Option<Control>,
        error: Option<&str>,
    ) {
        struct Panel(Entity<BrowserView>, Pixels);
        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(480.)).h(self.1).flex().flex_col().child(self.0.clone())
            }
        }
        let has_controls = control_state.is_some();
        let executor = cx.executor();
        let (control, _commands) = browser_control();
        let (panel, cx) = cx.add_window_view(|_, cx| Panel(cx.new(|cx| {
            let mut browser = BrowserView::new(control, cx);
            browser.set_visible(true, false, cx);
            match control_state {
                Some(Control::Pending) => browser.agent_pointer.pending_agent = Some(PendingAgent {
                    agent: (42, "pi"), requested: false, fallback_commits: 0,
                }),
                Some(Control::Active) => browser.agent_pointer.opted_agent = Some((42, "pi")),
                None => {}
            }
            browser.error = error.map(str::to_owned);
            browser
        }), px(360.)));
        cx.update(|window, app| window.draw(app).clear());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("browser-agent-stop").is_some(), has_controls);
        let (before, active_capture) = cx.update(|_, app| {
            let browser = panel.read(app).0.read(app);
            (browser.viewport.get(), browser.stream.expect("painted viewport has a stream").id)
        });
        assert!(before.size.height > px(0.));
        cx.update(|window, app| panel.read(app).0.clone().update(app, |browser, cx| {
            // Drive the post-authorization transition without launching a renderer or an agent.
            browser.stop_local_agent(cx);
            browser.activate_annotation((42, "pi"), window);
            cx.notify();
        }));
        cx.update(|window, app| window.draw(app).clear());
        assert_eq!(cx.update(|_, app| panel.read(app).0.read(app).viewport.get()), before);
        cx.run_until_parked();
        cx.update(|_, app| {
            let browser = panel.read(app).0.read(app);
            assert!(browser.annotation.active());
            assert!(!browser.local_agent_enabled() && browser.pending_local_agent().is_none());
            assert_eq!(browser.stream.map(|stream| stream.id), Some(active_capture));
        });

        cx.update(|_, app| panel.update(app, |panel, cx| {
            panel.1 += px(40.);
            cx.notify();
        }));
        cx.update(|window, app| window.draw(app).clear());
        cx.run_until_parked();
        executor.advance_clock(STREAM_RESIZE_DELAY);
        cx.run_until_parked();
        cx.update(|_, app| {
            let browser = panel.read(app).0.read(app);
            assert!(browser.annotation.active());
            assert_ne!(browser.stream.expect("resized annotation has a stream").id, active_capture);
            assert_eq!(browser.viewport.get().size.height, before.size.height + px(40.));
        });
    }

    #[test]
    fn agent_pointer_maps_contained_image_across_split_resize() {
        let sample = UnitPoint::new(0.25, 0.75).unwrap();
        let image = size(gpui::DevicePixels(800), gpui::DevicePixels(400));
        for (extent, expected) in [
            (size(px(600.), px(500.)), point(px(166.), px(341.))),
            (size(px(400.), px(500.)), point(px(116.), px(316.))),
        ] {
            let bounds =
                ObjectFit::Contain.get_bounds(Bounds::new(point(px(16.), px(16.)), extent), image);
            let tip = sample.in_image(bounds);
            assert_eq!(tip, expected);
            assert_eq!(
                frame_coordinates(bounds, tip, 800, 400),
                Some(sample.scale(800., 400.))
            );
        }
        for x in [f32::NAN, f32::INFINITY, -0.01, 1.] {
            assert!(UnitPoint::new(x, 0.).is_none());
            assert!(UnitPoint::new(0., x).is_none());
        }
    }

    #[cfg(unix)]
    fn with_browser_parent(test: impl FnOnce(BrowserParent, tokio::runtime::Handle)) {
        use ddg_agents_proto::{rpc::Response, terminal::PROTOCOL_VERSION};
        use ddg_agents_transport::client::HostClient;
        use serde_json::json;
        use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixListener};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("host.sock");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (client, _events, _peer) = runtime.block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let mut profile = HostProfile::local_default();
            profile.transport = HostTransport::Local { sock_path: Some(socket.to_str().unwrap().into()) };
            let (client, peer) = tokio::join!(HostClient::connect_once(profile, "browser-test"), async {
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                assert_ne!(peer.read_line(&mut String::new()).await.unwrap(), 0);
                let hello = Response::ok(json!(1), json!({
                    "protocol_version": PROTOCOL_VERSION, "host_id": "test-host",
                    "boot_generation": 1, "conn_id": 42, "features": []
                }));
                peer.write_all(format!("{}\n", json!(hello)).as_bytes()).await.unwrap();
                peer
            });
            let (client, events) = client.unwrap();
            (client, events, peer)
        });
        let parent = client.bind_browser_parent("test-host", 42, "parent".into(), 1).unwrap();
        test(parent, runtime.handle().clone());
        client.close();
    }

    #[cfg(unix)]
    #[gpui::test]
    fn browser_auto_grants_fresh_scope_and_gates_rapid_handoff(cx: &mut gpui::TestAppContext) {
        with_browser_parent(|parent, runtime| test_auto_grant(cx, parent, runtime));
    }

    #[cfg(unix)]
    fn test_auto_grant(cx: &mut gpui::TestAppContext, parent: BrowserParent, runtime: tokio::runtime::Handle) {
        let gate = Rc::new(Cell::new(None));
        let (control_a, _commands_a) = browser_control();
        let (control_b, _commands_b) = browser_control();
        cx.update(|app| {
            let a = app.new(|cx| BrowserView::new(control_a, cx));
            let b = app.new(|cx| BrowserView::new(control_b, cx));
            let capture = |view: &mut BrowserView, target: &str, url: &str, epoch, cx: &mut Context<BrowserView>| {
                view.receive_frame(Arc::new(BrowserFrame {
                    target: target.into(), url: url.into(), title: String::new(), width: 320, height: 200,
                    jpeg: String::new(), tabs: vec![], annotation_revision: None, pointer_epoch: epoch, capture_id: None,
                }), None, cx);
            };
            for view in [&a, &b] {
                view.update(app, |view, _| view.bind_agent_pointer(parent.clone(), runtime.clone(), gate.clone()));
            }
            let first = a.update(app, |view, cx| {
                view.set_agent_pointer_target(true, cx);
                view.set_visible(false, false, cx);
                let now = Instant::now();
                assert_eq!(view.probe_metadata(now, cx), Some(FRAME_TIMEOUT));
                assert!(view.pending_probe.is_some_and(|(_, since, size)| since == now && size == HIDDEN_VIEWPORT));
                capture(view, "page", "about:blank", None, cx);
                assert!(view.agent_pointer.active.is_none());
                assert!(view.pending_probe.is_none());
                assert!(view.hidden_probe.is_none(), "ineligible metadata waits for invalidation");
                view.view_invalidated(cx);
                view.probe_metadata(now, cx);
                let hidden = BrowserFrame {
                    target: "page".into(), url: "https://example.org/".into(), title: String::new(),
                    width: 320, height: 200, jpeg: String::new(), tabs: vec![],
                    annotation_revision: None, pointer_epoch: Some(1), capture_id: view.pending_probe.map(|(id, _, _)| id),
                };
                assert!(view.accepts_capture(&hidden));
                view.set_visible(true, false, cx);
                assert!(view.pending_probe.is_none(), "restore does not wait for a dropped probe");
                assert!(!view.accepts_capture(&hidden));
                view.set_visible(false, false, cx);
                capture(view, "page", "https://example.org/", Some(1), cx);
                assert!(view.displayed().is_none());
                assert!(view.agent_pointer_overlay(cx).is_none());
                assert!(view.hidden_probe.is_none(), "active hidden grant has no probe timer");
                assert!(!view.send(BrowserViewOp::New, cx));
                let first = view.agent_pointer.active.as_ref().unwrap().grant.clone();
                view.queue_agent_pointer(false, 0.25, 0.75);
                assert_eq!(view.agent_pointer.active.as_ref().unwrap().pending.len(), 1);
                view.set_visible(true, false, cx);
                view.set_visible(false, false, cx);
                capture(view, "page", "https://example.org/push-state", Some(1), cx);
                assert!(view.agent_scope_current(&first, cx));
                // A full same-origin navigation rotates the JS document epoch.
                capture(view, "page", "https://example.org/reloaded", Some(2), cx);
                assert!(view.agent_pointer.active.is_none());
                capture(view, "page", "https://example.org/reloaded", Some(2), cx);
                assert!(view.agent_pointer.active.is_none(), "no lease while prior poll might still be live");
                first
            });
            gate.set(Some(Instant::now()));
            a.update(app, |view, cx| {
                capture(view, "page", "https://example.org/reloaded", Some(2), cx);
                assert_ne!(view.agent_pointer.active.as_ref().unwrap().grant, first);
                view.set_agent_pointer_target(false, cx);
            });
            b.update(app, |view, cx| {
                view.set_agent_pointer_target(true, cx);
                capture(view, "other", "https://example.net/", Some(1), cx);
                assert!(view.agent_pointer.active.is_none(), "sibling shares the cooldown");
                view.set_agent_pointer_target(false, cx);
            });
            a.update(app, |view, cx| {
                view.set_agent_pointer_target(true, cx);
                capture(view, "other-tab", "https://example.org/reloaded", Some(2), cx);
                assert!(view.agent_pointer.active.is_none(), "A → B → A cannot bypass cooldown");
                gate.set(Some(Instant::now()));
                capture(view, "other-tab", "https://example.org/reloaded", Some(2), cx);
                let active = view.agent_pointer.active.as_ref().unwrap();
                assert_eq!(active.scope.target, "other-tab");
                assert_ne!(active.grant, first);
                view.disconnect_agent_pointer(cx);
                gate.set(None);
                view.set_agent_pointer_target(true, cx);
                capture(view, "other-tab", "https://example.org/reloaded", Some(2), cx);
                assert!(view.agent_pointer.active.is_none(), "disconnected view cannot rebind");
            });
            b.update(app, |view, cx| {
                capture(view, "other", "https://example.net/", Some(1), cx);
                assert!(view.agent_pointer.active.is_none(), "no sibling takeover");
            });
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn browser_view_agent_grant_retries_without_another_visible_frame(cx: &mut gpui::TestAppContext) {
        with_browser_parent(|parent, runtime| {
            let (control, _commands) = browser_control();
            let delay = Duration::from_secs(5);
            let cooldown = Rc::new(Cell::new(Some(Instant::now() + delay)));
            let view = cx.update(|app| app.new(|cx| {
                let mut view = BrowserView::new(control, cx);
                view.bind_agent_pointer(parent, runtime, cooldown.clone());
                view.set_visible(true, false, cx);
                view.set_agent_pointer_target(true, cx);
                view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                view.sync_stream(None, cx);
                view.receive_frame(Arc::new(BrowserFrame {
                    target: "page".into(), url: "https://example.org/".into(), title: String::new(),
                    width: 320, height: 200, jpeg: "jpeg".into(), tabs: vec![],
                    annotation_revision: None, pointer_epoch: Some(1), capture_id: view.stream.map(|s| s.id),
                }), Some(room_icon::downloaded(image::RgbaImage::new(320, 200))), cx);
                assert!(!view.has_agent_grant() && view.agent_pointer.retry.is_some());
                view
            }));
            cx.run_until_parked();
            cooldown.set(None);
            cx.background_executor.advance_clock(delay);
            cx.read(|app| assert!(view.read(app).has_agent_grant()));
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn agent_pointer_revocation_discards_late_acks(cx: &mut gpui::TestAppContext) {
        with_browser_parent(|parent, runtime| test_revocation(cx, parent, runtime));
    }

    #[cfg(unix)]
    fn test_revocation(cx: &mut gpui::TestAppContext, parent: BrowserParent, runtime: tokio::runtime::Handle) {
        let (control, _commands) = browser_control();
        cx.update(|cx| {
            let _view = cx.new(|cx| {
                let mut view = BrowserView::new(control, cx);
                let gate = Rc::new(Cell::new(None));
                view.bind_agent_pointer(parent, runtime, gate.clone());
                view.set_agent_pointer_target(true, cx);
                // This test drives authority changes independently of automatic acquisition.
                gate.set(Some(Instant::now() + Duration::from_secs(60)));
                let frame = |target: &str, url: &str, epoch| BrowserFrame {
                    target: target.into(),
                    url: url.into(),
                    title: String::new(),
                    width: 320,
                    height: 200,
                    jpeg: String::new(),
                    tabs: vec![],
                    annotation_revision: None, pointer_epoch: Some(epoch),
                    capture_id: None,
                };
                let image = room_icon::downloaded(image::RgbaImage::new(320, 200));
                let capture = |view: &mut BrowserView, mut frame: BrowserFrame, cx: &mut Context<BrowserView>| {
                    view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                    view.sync_stream(None, cx);
                    frame.capture_id = Some(view.stream.unwrap().id);
                    view.receive_frame(Arc::new(frame), Some(image.clone()), cx);
                    view.painted.set(true);
                };
                let authorize = |view: &mut BrowserView, grant: &str| {
                    view.agent_pointer.active = Some(ActivePointer {
                        grant: grant.into(),
                        scope: PointerScope::for_frame(view.displayed().unwrap()).unwrap(),
                        sequence: 0,
                        last_request: 0,
                        request: None,
                        completed: None,
                        pending: HashMap::new(),
                        position: None,
                        click: None,
                        _poll: Task::ready(()),
                    });
                };
                let ack = |grant: &str, dispatched| {
                    BrowserPointerEvent::Dispatched(PointerDispatch {
                        grant: grant.into(),
                        sequence: 1,
                        dispatched,
                    })
                };
                view.set_visible(true, false, cx);
                capture(&mut view, frame("page", "https://example.org/", 1), cx);
                authorize(&mut view, "first");
                view.queue_agent_pointer(false, 0.25, 0.75);
                assert!(
                    view.agent_pointer_overlay(cx).is_none(),
                    "enqueue is not dispatch"
                );
                view.agent_pointer_event(ack("first", true), cx);
                assert!(view.agent_pointer_overlay(cx).is_some());
                let work = |id| BrowserAgentWork {
                    id, request: ddg_agents_proto::host::BrowserAgentRequest::Console {},
                };
                assert!(view.queue_agent_request(work(1)));
                assert!(!view.queue_agent_request(work(2)), "in-flight request must not be replaced");
                let active = view.agent_pointer.active.as_mut().unwrap();
                assert_eq!(active.request, Some((2, 1)), "pointer and requests share the sequence");
                let reply = |grant: &str, sequence| AgentResponse {
                    grant: grant.into(), sequence, result: BrowserAgentResult::failure(),
                };
                active.receive_result(reply("old", 2));
                active.receive_result(reply("first", 1));
                assert!(active.completed.is_none());
                active.receive_result(reply("first", 2));
                assert_eq!(active.completed.take().unwrap().id, 1);
                active.receive_result(reply("first", 2));
                assert!(active.completed.is_none(), "duplicate response");
                view.set_visible(false, false, cx);
                assert!(view.agent_pointer.active.is_some(), "hiding does not revoke the grant");
                assert!(view.agent_pointer_overlay(cx).is_none());
                view.set_agent_pointer_target(false, cx);
                assert!(view.agent_pointer.active.is_none());

                view.set_visible(true, false, cx);
                view.set_agent_pointer_target(true, cx);
                capture(&mut view, frame("page", "https://example.org/", 1), cx);
                authorize(&mut view, "second");
                view.queue_agent_pointer(false, 0.25, 0.75);
                view.agent_pointer_event(ack("first", true), cx);
                assert!(view.agent_pointer_overlay(cx).is_none());
                view.agent_pointer_event(ack("second", false), cx);
                assert!(view.agent_pointer_overlay(cx).is_none());
                capture(
                    &mut view,
                    frame("page", "https://example.org/same-origin", 1),
                    cx,
                );
                assert!(view.agent_pointer.active.is_some());
                capture(
                    &mut view,
                    frame("page", "https://example.org/returned", 3),
                    cx,
                );
                assert!(
                    view.agent_pointer.active.is_none(),
                    "A → B → A revokes even with the same final origin"
                );

                authorize(&mut view, "third");
                capture(&mut view, frame("other", "https://example.org/", 3), cx);
                assert!(
                    view.agent_pointer.active.is_none(),
                    "same-origin tab switch revokes"
                );
                authorize(&mut view, "fourth");
                view.agent_pointer_event(
                    BrowserPointerEvent::Revoked(PointerRevocation {
                        grant: "fourth".into(),
                    }),
                    cx,
                );
                assert!(view.agent_pointer.active.is_none());
                view
            });
        });
    }
}
