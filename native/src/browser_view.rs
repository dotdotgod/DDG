use super::*;
use super::service_browser_ui::session::BrowserHistory;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ddg_agents_transport::service_bridge::{
    BrowserControl, BrowserFrame, BrowserViewOp, MAX_VIEW_JPEG, valid_preview_dimensions,
};
use gpui::{ObjectFit, RenderImage, StyledImage, img};
use std::{cell::RefCell, io::Cursor, ops::Range, sync::atomic::{AtomicU64, Ordering}};

mod agent_pointer;
pub(crate) mod annotation;
#[cfg(all(target_os = "macos", debug_assertions))]
mod cef_tools;

const HIDDEN_PROBE_RETRY: Duration = Duration::from_millis(500);
const HIDDEN_VIEWPORT: (u32, u32) = (1024, 768);
const STREAM_RESIZE_DELAY: Duration = Duration::from_millis(75);
const CONTROL_RETRY_DELAY: Duration = Duration::from_millis(100);
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const ZOOM_LEVELS: [u16; 17] = [25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500];
const DEFAULT_ZOOM: usize = 7;

fn next_capture_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
        (last < ddg_agents_proto::host::BROWSER_AGENT_MAX_SEQUENCE).then(|| last + 1)
    }).expect("Browser capture IDs exhausted") + 1
}
const FRAME_TIMEOUT_ERROR: &str = "Browser frame timed out; retrying…";
const STREAM_TIMEOUT_ERROR: &str = "Browser stream did not send a frame";

#[derive(Clone, Copy)]
struct ViewStream {
    id: u64,
    size: (u32, u32),
}

struct DisplayFrame {
    wire: Arc<BrowserFrame>,
    image: Arc<RenderImage>,
}

#[derive(Default)]
struct AnnotationChrome {
    agent_row: bool,
    error: Option<String>,
}

pub(super) struct BrowserView {
    control: BrowserControl,
    panel: Option<(WeakEntity<Desktop>, u64)>,
    agent_pointer: agent_pointer::AgentPointer,
    annotation: annotation::AnnotationController,
    page_focus: FocusHandle,
    address_focus: FocusHandle,
    frame: Option<DisplayFrame>,
    agent_metadata: Option<Arc<BrowserFrame>>,
    hidden_probe: Option<Task<()>>,
    pending_probe: Option<(u64, Instant, (u32, u32))>,
    painted: Rc<Cell<bool>>,
    input_visible: bool,
    input_covered: bool,
    viewport: Rc<Cell<Bounds<Pixels>>>,
    painted_chrome: Rc<RefCell<AnnotationChrome>>,
    zoom_index: usize,
    stream: Option<ViewStream>,
    failed_stream_size: Option<(u32, u32)>,
    stop_pending: bool,
    stream_change: Option<Task<()>>,
    first_frame: Option<Task<()>>,
    awaiting_fresh_frame: bool,
    sidebar_title: String,
    address: String,
    address_target: Option<String>,
    selection: Range<usize>,
    marked: Option<Range<usize>>,
    page_preedit: Option<(String, String)>,
    error: Option<String>,
    history: Option<BrowserHistory>,
    profile: Option<(Option<String>, String)>,
    needs_profile: bool,
    pub(super) tools_parent: Option<service_browser_ui::BrowserActionParent>,
    pub(super) tools_run: Option<Rc<Cell<bool>>>,
    host_backed: bool,
    host_blocked: bool,
    #[cfg(all(target_os = "macos", debug_assertions))]
    fast: Option<FastBrowser>,
}

#[cfg(all(target_os = "macos", debug_assertions))]
struct FastBrowser {
    explicit: bool,
    launch: Result<crate::browser_settings::Launch, String>,
    visible: bool,
    shortcuts: u8,
    page: FastPage,
    viewport_size: Option<(u32, u32)>,
    surface_origin: Option<Point<Pixels>>,
    tools: cef_tools::Tools,
    watch_state: Option<Task<()>>,
    watch_shortcuts: Option<Task<()>>,
}

#[cfg(all(target_os = "macos", debug_assertions))]
#[derive(Default)]
struct FastPage {
    view: Option<cef_view::CefView>,
    creating_since: Option<Instant>,
    requested_url: Option<std::ffi::CString>,
    current_url: Option<String>,
    navigation: (bool, bool, bool),
    error: Option<String>,
}

#[cfg(all(target_os = "macos", debug_assertions))]
impl Default for FastBrowser {
    fn default() -> Self {
        Self {
            explicit: false,
            launch: Err("Browser settings were not loaded.".into()),
            visible: false,
            shortcuts: 0,
            page: FastPage::default(),
            viewport_size: None,
            surface_origin: None,
            tools: Default::default(),
            watch_state: None,
            watch_shortcuts: None,
        }
    }
}

#[cfg(all(target_os = "macos", debug_assertions))]
impl FastBrowser {
    fn hide_page(&mut self) {
        let tab = &mut self.page;
        if let Some(view) = &mut tab.view {
            view.hide();
        }
    }
}

impl BrowserView {
    pub(super) fn new(control: BrowserControl, cx: &mut Context<Self>) -> Self {
        Self::watch_agent_pointer(&control, cx);
        let mut frames = control.frames.clone();
        cx.spawn(async move |view, cx| {
            let mut invalidations = 0;
            while frames.changed().await.is_ok() {
                let update = frames.borrow_and_update().clone();
                if invalidations != update.invalidations {
                    let count = update.invalidations.wrapping_sub(invalidations);
                    invalidations = update.invalidations;
                    if view.update(cx, |this, cx| {
                        if !this.uses_cef() { this.local_agent_commits(count, cx); }
                        this.view_invalidated(cx);
                    }).is_err() {
                        break;
                    }
                }
                let Some(wire) = update.frame else { continue };
                let Ok(accepted) = view.read_with(cx, |this, _| {
                    this.control.release_frame(&wire);
                    this.accepts_capture(&wire)
                }) else { break };
                if !accepted { continue; }
                let image = if !wire.jpeg.is_empty() {
                    cx.background_executor().spawn({
                        let wire = wire.clone();
                        async move { decode(&wire) }
                    }).await
                } else {
                    None
                };
                // A document commit may be received while decoding the old image.
                if frames.borrow().invalidations != invalidations { continue; }
                if view.update(cx, |this, cx| {
                    if this.accepts_capture(&wire) {
                        this.receive_frame(wire, image, cx);
                    }
                }).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.on_release(|this, cx| {
            if this.stream.is_some() || this.stop_pending {
                let _ = this.control.view(BrowserViewOp::Unstream);
            }
            this.revoke_agent_pointer();
            #[cfg(all(target_os = "macos", debug_assertions))]
            this.close_fast();
            if let Some(frame) = this.frame.take() {
                release(frame.image, cx);
            }
        })
        .detach();
        Self {
            control,
            panel: None,
            agent_pointer: Default::default(),
            annotation: Default::default(),
            page_focus: cx.focus_handle(),
            address_focus: cx.focus_handle(),
            frame: None,
            agent_metadata: None,
            hidden_probe: None,
            pending_probe: None,
            painted: Default::default(),
            input_visible: false,
            input_covered: false,
            viewport: Default::default(),
            painted_chrome: Default::default(),
            zoom_index: DEFAULT_ZOOM,
            stream: None,
            failed_stream_size: None,
            stop_pending: false,
            stream_change: None,
            first_frame: None,
            awaiting_fresh_frame: false,
            sidebar_title: String::new(),
            address: String::new(),
            address_target: None,
            selection: 0..0,
            marked: None,
            page_preedit: None,
            error: None,
            history: None,
            profile: None,
            needs_profile: false,
            tools_parent: None,
            tools_run: None,
            host_backed: false,
            host_blocked: false,
            #[cfg(all(target_os = "macos", debug_assertions))]
            fast: None,
        }
    }

    pub(super) fn with_panel(mut self, desktop: WeakEntity<Desktop>, ticket: u64) -> Self {
        self.panel = Some((desktop, ticket));
        self
    }

    fn update_sidebar_title(&mut self, raw: &str, cx: &mut Context<Self>) {
        let title = sanitize_display_text(raw, 96);
        let title = title.trim();
        if self.sidebar_title == title {
            return;
        }
        self.sidebar_title = title.to_owned();
        if let Some((desktop, ticket)) = self.panel.clone() {
            let title = self.sidebar_title.clone();
            cx.defer(move |cx| {
                let _ = desktop.update(cx, |d, cx| d.update_browser_title(ticket, title, cx));
            });
        }
    }

    #[cfg(test)]
    pub(super) fn seed_page_title(&mut self, title: &str, cx: &mut Context<Self>) {
        self.update_sidebar_title(title, cx);
    }

    pub(super) fn has_focus(&self, window: &Window) -> bool {
        self.page_focus.is_focused(window) || self.address_focus.is_focused(window)
    }

    pub(super) fn focus_page(&self, window: &mut Window) {
        self.page_focus.focus(window);
    }

    pub(super) fn configure_browser_profile(
        &mut self,
        launch: Result<browser_settings::Launch, String>,
        _allow_cef: bool,
        restored: Option<ddg_agents_proto::host::browser_tabs::BrowserTab>,
    ) {
        match &launch {
            Ok(launch) => self.profile = Some((launch.key.clone(), launch.label.clone())),
            Err(error) if restored.is_some() => {
                self.needs_profile = true;
                self.error = Some(error.clone());
            }
            _ => {}
        }
        if let Some(tab) = restored {
            self.history = Some(BrowserHistory::restore(tab));
        } else if self.profile_key().is_some() {
            self.history = Some(BrowserHistory::default());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64", debug_assertions))]
        if _allow_cef && !self.needs_profile
            && let Some(explicit) = cef_view::local_setting()
        {
            self.fast = Some(FastBrowser { explicit, launch, ..Default::default() });
        }
    }

    pub(super) fn profile_key(&self) -> Option<&str> { self.profile.as_ref()?.0.as_deref() }

    pub(super) fn needs_profile(&self) -> bool { self.needs_profile }

    pub(super) fn is_host_backed(&self) -> bool { self.host_backed }

    pub(super) fn set_host_viewable(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.host_backed = true;
        self.stop_local_agent(cx);
        if std::mem::replace(&mut self.host_blocked, !enabled) == !enabled { return; }
        self.address.clear();
        self.address_target = None;
        self.selection = 0..0;
        self.marked = None;
        if !enabled {
            self.set_visible(false, false, cx);
            self.update_sidebar_title("", cx);
        }
        self.view_invalidated(cx);
    }

    pub(super) fn saved_current_is_displayed(&self, url: &str) -> bool {
        self.history.as_ref().is_some_and(|history| !history.paused && history.last_url.as_deref() == Some(url))
    }

    fn notify_handoff_location(&self, url: Option<String>, cx: &mut Context<Self>) {
        if let Some((desktop, ticket)) = self.panel.clone() {
            cx.defer(move |cx| {
                let _ = desktop.update(cx, |d, cx| d.live_browser_location_changed(ticket, url.as_deref(), cx));
            });
        }
    }

    fn invalidate_handoff_location(&mut self, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.history {
            history.last_url = None;
            self.notify_handoff_location(None, cx);
        }
    }

    fn observe_history(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(prior) = self.history.as_ref() else { return };
        if prior.last_url.as_deref() != Some(url) {
            self.notify_handoff_location(crate::service_browser_ui::session::session_url(url), cx);
        }
        let history = self.history.as_mut().unwrap();
        if history.observe(url) && let Some((desktop, ticket)) = self.panel.clone() {
            let (urls, index) = (history.urls.clone(), history.index);
            cx.defer(move |cx| {
                let _ = desktop.update(cx, |d, cx| d.update_browser_history(ticket, urls, index, cx));
            });
        }
    }

    fn paused_url(&self) -> Option<&str> {
        let history = self.history.as_ref().filter(|history| history.paused)?;
        history.current_url()
    }

    pub(super) fn set_initial_url(&mut self, url: String, cx: &mut Context<Self>) {
        let parsed = url::Url::parse(&url).ok().filter(|url| {
            matches!(url.scheme(), "http" | "https") && url.has_host()
                && url.username().is_empty() && url.password().is_none() && url.as_str().len() <= 2048
        });
        let Some(url) = parsed.filter(|_| !url.chars().any(char::is_control)) else {
            self.error = Some("Enter an HTTP(S) address without credentials.".into());
            cx.notify();
            return;
        };
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &mut self.fast {
            fast.page.requested_url = cef_view::navigation_url(url.as_str());
            cx.notify();
            return;
        }
        if let Err(error) = self.control.view(BrowserViewOp::InitialNavigate { url: url.as_str() }) {
            self.error = Some(error.to_string());
        }
        cx.notify();
    }

    pub(super) fn uses_cef(&self) -> bool {
        #[cfg(all(target_os = "macos", debug_assertions))]
        return self.fast.is_some();
        #[cfg(not(all(target_os = "macos", debug_assertions)))]
        false
    }

    fn address_input_enabled(&self) -> bool {
        if self.input_covered || self.annotation_send_pending() { return false; }
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &self.fast {
            return fast.visible;
        }
        self.input_visible && !self.needs_profile
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn set_fast_shortcuts(&mut self, mode: u8) {
        if let Some(fast) = &mut self.fast {
            if fast.shortcuts != mode {
                fast.watch_shortcuts = None;
            }
            fast.shortcuts = mode;
            if let Some(view) = &fast.page.view {
                view.set_shortcuts(mode);
            }
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn hide_fast(&mut self) {
        let Some(fast) = &mut self.fast else { return };
        fast.hide_page();
        fast.visible = false;
        fast.shortcuts = 0;
        // Persistent Local tabs can navigate while hidden; keep watching the
        // URL so a disconnect grant cannot outlive an observed document change.
        if self.history.is_none() { fast.watch_state = None; }
        fast.watch_shortcuts = None;
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn fast_has_focus(&self) -> bool {
        self.fast.as_ref().and_then(|fast| fast.page.view.as_ref())
            .is_some_and(cef_view::CefView::has_focus)
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn blur_fast(&self) {
        if let Some(view) = self.fast.as_ref().and_then(|fast| fast.page.view.as_ref()) {
            view.blur();
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn close_fast(&mut self) {
        self.hide_fast();
        if let Some(fast) = &mut self.fast {
            fast.tools = Default::default();
            fast.page = FastPage::default();
            fast.viewport_size = None;
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    fn reset_address(&mut self) {
        self.address.clear();
        self.address_target = None;
        self.selection = 0..0;
        self.marked = None;
        self.page_preedit = None;
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    fn sync_fast_surface(
        &mut self,
        window: &Window,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let annotating = self.annotation.active();
        let Some(fast) = &mut self.fast else { return };
        if !fast.visible || (!annotating && !window.is_window_active()) {
            return;
        }
        let mut bounds = bounds;
        bounds.size = bounds.size.map(|side| px(f32::from(side).round()));
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            fast.hide_page();
            if fast.viewport_size.take().is_some() {
                if annotating {
                    self.resize_cef_annotation(cx);
                } else {
                    self.invalidate_cef_tools("the browser viewport is unavailable", cx);
                }
                cx.notify();
            }
            return;
        }
        let tab = &mut fast.page;
        if tab.view.is_none()
            && tab.error.is_none()
            && let (Some(url), Ok(launch)) = (&tab.requested_url, &fast.launch)
        {
            match cef_view::CefView::create(window, url, fast.explicit, launch) {
                Ok(Some(view)) => {
                    tab.creating_since = None;
                    tab.view = Some(view);
                }
                Ok(None) => {
                    let since = tab.creating_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_secs(10) {
                        tab.creating_since = None;
                        tab.error = Some("Browser profile timed out while opening. Try again.".into());
                        cx.notify();
                    }
                }
                Err(error) => {
                    tab.creating_since = None;
                    tab.error = Some(format!("Browser unavailable: {error}"));
                    cx.notify();
                }
            }
        }
        if let Some(view) = &mut tab.view {
            let size = Some((f32::from(bounds.size.width) as u32, f32::from(bounds.size.height) as u32));
            let resized = std::mem::replace(&mut fast.viewport_size, size) != size;
            let moved = fast.surface_origin.replace(bounds.origin) != Some(bounds.origin);
            if annotating && !view.set_inspecting(true) {
                self.annotation_cancel("the local input shield is unavailable", cx);
                return;
            }
            view.show(bounds);
            view.set_shortcuts(if annotating { 0 } else { fast.shortcuts });
            if fast.shortcuts != 0 && fast.watch_shortcuts.is_none()
                && let Some((desktop, ticket)) = self.panel.clone()
            {
                let (sender, mut keys) = tokio::sync::mpsc::unbounded_channel();
                view.listen_shortcuts(sender);
                let window = window.window_handle();
                fast.watch_shortcuts = Some(cx.spawn(async move |_, cx| {
                    while let Some(shortcut) = keys.recv().await {
                        let _ = window.update(cx, |_, window, cx| {
                            let _ = desktop.update(cx, |this, cx| this.cef_browser_shortcut(ticket, shortcut, window, cx));
                        });
                    }
                }));
            }
            if resized || annotating && moved {
                if annotating {
                    self.resize_cef_annotation(cx);
                } else {
                    self.invalidate_cef_tools("the browser viewport resized or is unavailable", cx);
                }
                cx.notify();
            }
        }
        let fast = self.fast.as_mut().unwrap();
        let tab = &fast.page;
        if tab.view.is_none() && tab.creating_since.is_none() {
            fast.watch_state = None;
        } else if fast.watch_state.is_none() {
            fast.watch_state = Some(cx.spawn(async move |view, cx| {
                loop {
                    if view.update(cx, |this, cx| this.refresh_fast_state(cx)).is_err() {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                }
            }));
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    fn refresh_fast_state(&mut self, cx: &mut Context<Self>) {
        let Some(fast) = self.fast.as_mut().filter(|fast| fast.visible || self.history.is_some()) else {
            return;
        };
        let page = &mut fast.page;
        // A pending CEF profile needs another AppKit turn before the child can be created.
        let mut changed = fast.visible && page.creating_since.is_some();
        let mut committed = None;
        let mut invalidated = false;
        let mut document = None;
        if let Some(view) = &page.view {
            let title = view.title();
            let url = view.current_url();
            let navigation = view.navigation_state();
            invalidated = page.current_url != url || !page.navigation.2 && navigation.2;
            if page.current_url != url || page.navigation != navigation {
                page.current_url = url;
                page.navigation = navigation;
                changed = true;
            }
            if !navigation.2 { committed = page.current_url.clone(); }
            if let Some(revision) = view.document_revision() {
                document = Some((revision, view.address_revision()));
            }
            if let Some(notice) = view.take_download_notice() {
                self.error = Some(notice.into());
                changed = true;
            }
            self.update_sidebar_title(title.as_deref().unwrap_or_default(), cx);
        }
        if invalidated {
            self.invalidate_handoff_location(cx);
            self.invalidate_cef_tools("the browser started navigating or the page location changed", cx);
        }
        if let Some((revision, address)) = document {
            self.observe_pending_cef(revision, address, cx);
            self.activate_pending_local_agent(cx);
        }
        if let Some(url) = committed { self.observe_history(&url, cx); }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn set_visible(&mut self, visible: bool, covered: bool, cx: &mut Context<Self>) {
        self.set_presentation(visible, covered, false, cx);
    }

    pub(super) fn set_presentation(
        &mut self,
        visible: bool,
        covered: bool,
        has_toasts: bool,
        cx: &mut Context<Self>,
    ) {
        let native_overlay = covered || has_toasts && !self.annotation.active();
        self.input_covered = covered;
        let visible = visible && !self.host_blocked;
        let changed = std::mem::replace(&mut self.input_visible, visible) != visible;
        if changed {
            self.pending_probe = None;
            self.failed_stream_size = None;
            self.stream_change = None;
            cx.notify();
        }
        if !visible || native_overlay {
            self.stop_local_agent(cx);
        }
        if !visible {
            if self.annotation.active() { self.annotation_cancel("the browser is no longer visible", cx); }
            self.painted.set(false);
            self.page_preedit = None;
            self.viewport.set(Bounds::default());
            if let Some(frame) = self.frame.take() {
                if self.has_agent_grant() && !self.awaiting_fresh_frame {
                    self.agent_metadata = Some(Arc::new(frame.wire.metadata()));
                }
                release(frame.image, cx);
            }
        }
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &mut self.fast {
            if visible && !native_overlay {
                fast.visible = true;
            } else {
                self.hide_fast();
            }
        }
        if self.uses_cef() || self.needs_profile || !visible {
            self.first_frame = None;
            if self.stream.take().is_some() {
                self.stop_pending = true;
                self.stream_change = None;
            }
            if self.stream_change.is_none() && self.stop_pending {
                self.sync_stream(None, cx);
            }
            if changed { self.wake_hidden_probe(cx); }
        } else {
            self.hidden_probe = None;
        }
    }

    fn stream_size(&self) -> Option<(u32, u32)> {
        (self.input_visible && !self.host_blocked && !self.uses_cef() && !self.needs_profile)
            .then(|| zoomed_viewport(self.viewport.get().size, self.zoom_index)).flatten()
    }

    fn queue_stream_change(
        &mut self, delay: Duration, retry: Option<(u32, u32)>, cx: &mut Context<Self>,
    ) {
        if self.stream_change.is_some() { return; }
        self.stream_change = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(delay).await;
            let _ = view.update(cx, |this, cx| {
                this.stream_change = None;
                this.sync_stream(retry, cx);
            });
        }));
    }

    fn layout_stream(&mut self, cx: &mut Context<Self>) {
        if self.retire_resizing_annotation_stream(cx) { return; }
        let desired = self.stream_size();
        if desired.is_some() && desired == self.failed_stream_size { return; }
        self.failed_stream_size = None;
        if desired != self.stream.map(|stream| stream.size) {
            let delay = if self.stream.is_some() { STREAM_RESIZE_DELAY } else { Duration::ZERO };
            if !self.annotation.active() && self.stream_change.is_none() { self.reset_sized_capture(cx); }
            self.queue_stream_change(delay, None, cx);
        }
    }

    fn retire_resizing_annotation_stream(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.annotation.active() || !self.input_visible || self.host_blocked
            || !self.stream.is_some_and(|stream| self.stream_size() != Some(stream.size))
        {
            return false;
        }
        // A zero-size suspension or a bounce back still requires a fresh subscription.
        self.stream = None;
        self.stop_pending = true;
        self.first_frame = None;
        self.failed_stream_size = None;
        self.annotation_resize(cx);
        self.reset_sized_capture(cx);
        self.queue_stream_change(STREAM_RESIZE_DELAY, None, cx);
        true
    }

    fn can_retry_annotation_stream(&self) -> bool {
        self.stream_size().is_some() && self.stream_change.is_none() && self.first_frame.is_none()
    }

    fn retry_annotation_stream(&mut self, cx: &mut Context<Self>) {
        if !self.can_retry_annotation_stream() { return; }
        self.stop_pending |= self.stream.take().is_some();
        self.failed_stream_size = None;
        self.error = None;
        self.sync_stream(None, cx);
        cx.notify();
    }

    fn reset_sized_capture(&mut self, cx: &mut Context<Self>) {
        if self.pending_local_agent().is_none() { self.stop_local_agent(cx); }
        self.stop_agent_pointer(cx);
        self.awaiting_fresh_frame = true;
        self.painted.set(false);
        self.pending_probe = None;
        self.agent_metadata = None;
        if let Some(frame) = self.frame.take() { release(frame.image, cx); }
        cx.notify();
    }

    fn adjust_stream_zoom(&mut self, step: i32, cx: &mut Context<Self>) {
        if self.annotation.active() { return; }
        let next = zoom_step(self.zoom_index, step);
        if next == self.zoom_index { return; }
        if zoomed_viewport(self.viewport.get().size, next).is_none() && step != 0 {
            self.error = Some("This panel size does not support that zoom level.".into());
            cx.notify();
            return;
        }
        self.zoom_index = next;
        self.failed_stream_size = None;
        self.stream_change = None;
        self.reset_sized_capture(cx);
        self.sync_stream(None, cx);
    }

    fn sync_stream(&mut self, retry: Option<(u32, u32)>, cx: &mut Context<Self>) {
        let Some(size @ (width, height)) = self.stream_size() else {
            self.first_frame = None;
            self.stop_pending |= self.stream.take().is_some();
            if self.annotation.active() && self.input_visible && !self.host_blocked
                && !self.needs_profile && !self.uses_cef()
            {
                // Explicit Unstream revokes the Host's annotation owner; replacement does not.
                return;
            }
            if self.stop_pending {
                self.stop_pending = false;
                if let Err(error) = self.control.view(BrowserViewOp::Unstream) {
                    if error.kind() == std::io::ErrorKind::WouldBlock {
                        self.stop_pending = true;
                        self.queue_stream_change(CONTROL_RETRY_DELAY, None, cx);
                    } else {
                        self.error = Some(error.to_string());
                        cx.notify();
                    }
                }
            }
            return;
        };
        if self.stream.is_some_and(|stream| stream.size == size) { return; }
        let id = next_capture_id();
        if let Err(error) = self.control.view(BrowserViewOp::Stream { width, height, capture_id: id }) {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                self.queue_stream_change(CONTROL_RETRY_DELAY, retry, cx);
            } else {
                self.failed_stream_size = Some(size);
                self.error = Some(error.to_string());
                cx.notify();
            }
            return;
        }
        self.stream = Some(ViewStream { id, size });
        self.stop_pending = false;
        self.painted.set(false);
        // Only a missing initial frame permits a retry; a static page is not a stalled stream.
        self.first_frame = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(FRAME_TIMEOUT).await;
            let _ = view.update(cx, |this, cx| {
                this.first_frame = None;
                if this.stream.is_some_and(|stream| stream.id == id) && this.stream_size() == Some(size) {
                    if retry == Some(size) {
                        this.error = Some(STREAM_TIMEOUT_ERROR.into());
                    } else {
                        this.stream = None;
                        this.stop_pending = true;
                        this.error = Some(FRAME_TIMEOUT_ERROR.into());
                        this.sync_stream(Some(size), cx);
                    }
                    cx.notify();
                }
            });
        }));
    }

    fn wake_hidden_probe(&mut self, cx: &mut Context<Self>) {
        self.hidden_probe = None;
        if self.input_visible || self.uses_cef() || self.host_backed
            || !self.captures_for_agent()
            || self.has_agent_grant()
            || self.agent_metadata.as_ref().is_some_and(|frame| frame.pointer_epoch.is_none())
        {
            return;
        }
        self.hidden_probe = Some(cx.spawn(async move |view, cx| {
            // Yield so the caller can finish its view/selection update first.
            let mut delay = Duration::ZERO;
            loop {
                cx.background_executor().timer(delay).await;
                match view.update(cx, |this, cx| {
                    if this.input_visible || !this.captures_for_agent() || this.uses_cef() {
                        return None;
                    }
                    let now = Instant::now();
                    if this.agent_metadata.is_some() && !this.awaiting_fresh_frame {
                        this.start_agent_pointer(cx);
                        return None;
                    }
                    if let Some(wait) = this.agent_grant_delay(now).filter(|wait| !wait.is_zero()) {
                        return Some(wait);
                    }
                    this.probe_metadata(now, cx)
                }) {
                    Ok(Some(next)) => delay = next,
                    _ => break,
                }
            }
        }));
    }

    fn view_invalidated(&mut self, cx: &mut Context<Self>) {
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.uses_cef() {
            self.invalidate_cef_tools("the local browser context was invalidated", cx);
            return;
        }
        self.invalidate_handoff_location(cx);
        self.annotation_cancel("the browser document or context changed", cx);
        // Node rebinds the same subscription on document commits; clear only the old snapshot.
        self.pending_probe = None;
        self.awaiting_fresh_frame = true;
        self.agent_metadata = None;
        self.painted.set(false);
        self.page_preedit = None;
        if let Some(frame) = self.frame.take() {
            release(frame.image, cx);
        }
        if self.pending_local_agent().is_none() { self.stop_local_agent(cx); }
        self.stop_agent_pointer(cx);
        self.wake_hidden_probe(cx);
        cx.notify();
    }

    fn probe_metadata(&mut self, now: Instant, cx: &mut Context<Self>) -> Option<Duration> {
        if let Some((_, since, _)) = self.pending_probe {
            let remaining = FRAME_TIMEOUT.saturating_sub(now.duration_since(since));
            if !remaining.is_zero() { return Some(remaining); }
            self.pending_probe = None;
            self.awaiting_fresh_frame = true;
            self.stop_agent_pointer(cx);
            if self.error.as_deref() != Some(FRAME_TIMEOUT_ERROR) {
                self.error = Some(FRAME_TIMEOUT_ERROR.into());
                cx.notify();
            }
        }
        if self.host_backed { return None; }
        let size @ (width, height) = self.viewport_size().unwrap_or(HIDDEN_VIEWPORT);
        let id = next_capture_id();
        match self.control.view(BrowserViewOp::Probe { width, height, capture_id: Some(id) }) {
            Ok(()) => {
                self.pending_probe = Some((id, now, size));
                Some(FRAME_TIMEOUT)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Some(HIDDEN_PROBE_RETRY),
            Err(error) => {
                self.error = Some(error.to_string());
                cx.notify();
                None
            }
        }
    }

    fn viewport_size(&self) -> Option<(u32, u32)> {
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(fast) = &self.fast {
            return fast.viewport_size;
        }
        self.frame
            .as_ref()
            .map(|frame| (frame.wire.width, frame.wire.height))
            .or_else(|| self.agent_metadata.as_ref().map(|frame| (frame.width, frame.height)))
            .or_else(|| self.stream.map(|stream| stream.size))
            .or_else(|| self.pending_probe.map(|(_, _, size)| size))
    }

    fn accepts_capture(&self, frame: &BrowserFrame) -> bool {
        if self.host_blocked { return false; }
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.uses_cef() { return self.accepts_cef_capture(frame); }
        if frame.jpeg.is_empty() {
            !self.input_visible && self.pending_probe.is_some_and(|(id, _, _)| frame.capture_id == Some(id))
        } else {
            self.matches_stream(frame)
        }
    }

    #[cfg(all(test, target_os = "macos", debug_assertions))]
    pub(crate) fn test_native_surface(&mut self) {
        self.fast.get_or_insert_with(FastBrowser::default);
    }

    #[cfg(all(test, target_os = "macos", debug_assertions))]
    pub(crate) fn test_native_surface_visible(&self) -> bool {
        self.fast.as_ref().is_some_and(|fast| fast.visible)
    }

    #[cfg(test)]
    pub(crate) fn test_local_browser_commits(&mut self, count: u64, cx: &mut Context<Self>) {
        self.set_visible(true, false, cx);
        self.local_agent_navigation(true, cx);
        self.local_agent_commits(count, cx);
        self.view_invalidated(cx);
    }

    #[cfg(test)]
    pub(crate) fn test_local_browser_frame(&mut self, epoch: Option<u64>, cx: &mut Context<Self>) {
        let wire = BrowserFrame {
            target: "page".into(), url: "https://example.test/".into(), title: String::new(),
            width: 64, height: 64, jpeg: "fixture".into(), tabs: vec![], pointer_epoch: epoch,
            annotation_revision: None, capture_id: None,
        };
        let image = room_icon::downloaded(image::RgbaImage::new(64, 64));
        self.receive_frame(Arc::new(wire), Some(image), cx);
    }

    fn receive_frame(
        &mut self,
        wire: Arc<BrowserFrame>,
        image: Option<Arc<RenderImage>>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.uses_cef() {
            self.receive_cef_frame(wire, cx);
            return;
        }
        let probe = wire.jpeg.is_empty() && image.is_none();
        if probe { self.pending_probe = None; }
        if !probe && !self.input_visible {
            self.wake_hidden_probe(cx);
            return;
        }
        if self.agent_pointer.scope_changed((probe || image.is_some()).then_some(wire.as_ref())) {
            self.stop_agent_pointer(cx);
        }
        if self.frame.as_ref().is_some_and(|old| old.wire.target != wire.target) {
            self.page_preedit = None;
            self.address_target = None;
        }
        if !probe {
            self.painted.set(false);
            if let Some(old) = self.frame.take() {
                release(old.image, cx);
            }
        }
        if probe || image.is_some() {
            self.observe_history(&wire.url, cx);
            self.update_sidebar_title(&wire.title, cx);
            self.awaiting_fresh_frame = false;
            if matches!(self.error.as_deref(), Some(FRAME_TIMEOUT_ERROR | STREAM_TIMEOUT_ERROR)) {
                self.error = None;
            }
            if let Some(image) = image {
                self.first_frame = None;
                self.agent_metadata = None;
                self.frame = Some(DisplayFrame { wire: wire.clone(), image });
                self.annotation_frame(&wire, cx);
            } else {
                self.agent_metadata = Some(wire);
            }
            self.revalidate_local_agent(cx);
            self.activate_pending_local_agent(cx);
            self.start_agent_pointer(cx);
        } else {
            self.agent_metadata = None;
            self.error = Some("Browser returned an invalid JPEG frame".into());
        }
        self.wake_hidden_probe(cx);
        cx.notify();
    }

    fn matches_stream(&self, frame: &BrowserFrame) -> bool {
        self.stream.is_some_and(|stream| {
            self.stream_size() == Some(stream.size)
                && frame.capture_id == Some(stream.id)
                && (frame.width, frame.height) == stream.size
        })
    }

    fn current_stream_frame(&self) -> Option<&BrowserFrame> {
        let frame = self.frame.as_ref()?.wire.as_ref();
        (!self.awaiting_fresh_frame && self.matches_stream(frame)).then_some(frame)
    }

    fn displayed(&self) -> Option<&BrowserFrame> {
        self.painted.get().then(|| self.current_stream_frame()).flatten()
    }

    fn agent_frame(&self) -> Option<&BrowserFrame> {
        if self.awaiting_fresh_frame { return None; }
        self.frame.as_ref().map(|frame| frame.wire.as_ref()).or(self.agent_metadata.as_deref())
    }

    fn send(&mut self, op: BrowserViewOp<'_>, cx: &mut Context<Self>) -> bool {
        if !self.input_visible || self.input_covered || self.needs_profile || self.uses_cef()
            || self.annotation.active() && !(matches!(op, BrowserViewOp::Wheel { .. }) && self.annotation_can_scroll())
        {
            return false;
        }
        let changes_page = matches!(op, BrowserViewOp::Navigate { .. } | BrowserViewOp::Back { .. }
            | BrowserViewOp::Forward { .. } | BrowserViewOp::Reload { .. } | BrowserViewOp::Select { .. }
            | BrowserViewOp::New | BrowserViewOp::Close { .. });
        if changes_page {
            let first_address = matches!(op, BrowserViewOp::Navigate { .. })
                && self.displayed().is_some_and(|wire| wire.url.is_empty());
            self.local_agent_navigation(first_address, cx);
        }
        match self.control.view(op) {
            Ok(()) => {
                if changes_page {
                    self.stop_agent_pointer(cx);
                    self.start_agent_pointer(cx);
                }
                self.error = None;
                true
            }
            Err(e) => {
                if changes_page { self.stop_local_agent(cx); }
                self.error = Some(e.to_string());
                cx.notify();
                false
            }
        }
    }

    fn navigate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.address_input_enabled() { return; }
        if self.annotation.active() {
            if self.annotation.editing().is_some() && self.marked.is_none() {
                self.finish_annotation_comment(true, window, cx);
            }
            return;
        }
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.uses_cef() {
            if !self.address_focus.is_focused(window) || self.address_target.is_none() {
                self.start_address(window);
                cx.notify();
                return;
            }
            if self.marked.is_some() {
                return;
            }
            let address = self.address.clone();
            self.navigate_to(&address, None, window, cx);
            return;
        }
        let Some(target) = self.displayed().map(|frame| frame.target.clone()) else {
            return;
        };
        if self.address_target.as_deref() != Some(target.as_str()) {
            self.start_address(window);
            cx.notify();
            return;
        }
        if self.marked.is_none() {
            let address = self.address.clone();
            self.navigate_to(&address, None, window, cx);
        }
    }

    fn navigate_to(&mut self, raw: &str, replay: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.address_input_enabled() || self.needs_profile || self.annotation.active() { return; }
        let url = raw.trim();
        #[cfg(all(target_os = "macos", debug_assertions))]
        if self.fast.is_some() {
            let Some(url) = cef_view::navigation_url(url) else {
                self.error = Some("Enter an HTTP(S) address without credentials.".into());
                cx.notify();
                return;
            };
            let first_address = replay.is_none() && self.fast.as_ref().unwrap().page.requested_url.is_none();
            self.local_agent_navigation(first_address, cx);
            let tab = &mut self.fast.as_mut().unwrap().page;
            if let Some(view) = &tab.view {
                view.navigate(&url);
            } else {
                tab.error = None;
            }
            tab.requested_url = Some(url);
            if let Some(history) = &mut self.history { history.begin(replay); }
            self.invalidate_cef_tools("the browser started navigating", cx);
            self.reset_address();
            self.error = None;
            self.focus_page(window);
            cx.notify();
            return;
        }
        if let Some(target) = self.displayed().map(|frame| frame.target.clone())
            && self.send(BrowserViewOp::Navigate { target: &target, url }, cx)
        {
            if let Some(history) = &mut self.history { history.begin(replay); }
            self.focus_page(window);
            cx.notify();
        }
    }

    fn edit_address(&mut self, range: Option<Range<usize>>, text: &str) -> Range<usize> {
        let range = range
            .map(|r| utf16_bytes(&self.address, r))
            .or_else(|| self.marked.take())
            .unwrap_or_else(|| self.selection.clone());
        let comment;
        let text = if self.annotation.editing().is_some() {
            comment = self.annotation_comment_input(text, range.clone());
            &comment
        } else { text };
        let remaining = 2048usize.saturating_sub(
            self.address[..range.start].chars().count() + self.address[range.end..].chars().count(),
        );
        let text: String = text
            .chars()
            .take_while(|c| !c.is_control())
            .take(remaining)
            .collect();
        let end = range.start + text.len();
        self.address.replace_range(range.clone(), &text);
        self.selection = end..end;
        range.start..end
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotation_send_pending() && !self.input_covered {
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if !self.address_input_enabled() {
            return;
        }
        let k = &event.keystroke;
        let m = k.modifiers;
        let command = (m.platform || m.control) && !m.alt;
        let address = self.address_focus.is_focused(window);
        if !address && !self.page_focus.is_focused(window) {
            return;
        }
        let zoom_modifier = if cfg!(target_os = "macos") { m.platform && !m.control } else { m.control && !m.platform };
        if !address && zoom_modifier && !m.alt && self.input_visible
            && let Some(step) = match k.key.as_str() {
                "=" | "+" => Some(1),
                "-" if !m.shift => Some(-1),
                "0" if !m.shift => Some(0),
                _ => None,
            }
        {
            cx.stop_propagation();
            window.prevent_default();
            if self.annotation.active() { return; }
            #[cfg(all(target_os = "macos", debug_assertions))]
            if self.uses_cef() {
                self.invalidate_cef_tools("browser zoom changed", cx);
                if let Some(view) = self.fast.as_ref().and_then(|fast| fast.page.view.as_ref()) { view.zoom(step); }
                cx.notify();
            }
            if !self.uses_cef() { self.adjust_stream_zoom(step, cx); }
            return;
        }
        if self.annotation.active() && self.annotation.editing().is_none() {
            if k.key == "escape" { self.toggle_annotation(window, cx); }
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if command && k.key == "l" {
            self.start_address(window);
        } else if address {
            self.start_address(window);
            let start = self.selection.start;
            let end = self.selection.end;
            let prev = self.address[..start]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i);
            let next = end + self.address[end..].chars().next().map_or(0, char::len_utf8);
            match k.key.as_str() {
                "enter" if self.marked.is_none() => {
                    #[cfg(all(target_os = "macos", debug_assertions))]
                    if self.uses_cef() && !self.annotation.active() {
                        cef_view::trace_address_enter();
                    }
                    self.navigate(window, cx);
                }
                "escape" => {
                    if self.annotation.editing().is_some() {
                        self.finish_annotation_comment(false, window, cx);
                    }
                    #[cfg(all(target_os = "macos", debug_assertions))]
                    if self.uses_cef() {
                        self.reset_address();
                        self.error = None;
                    }
                    self.marked = None;
                    self.focus_page(window);
                }
                "a" if command => self.selection = 0..self.address.len(),
                "v" if command => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.edit_address(None, &text);
                    }
                }
                "c" | "x" if command && start != end => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        self.address[start..end].to_owned(),
                    ));
                    if k.key == "x" {
                        self.edit_address(None, "");
                    }
                }
                "backspace" | "delete" => {
                    if start == end {
                        self.selection = if k.key == "backspace" {
                            prev..end
                        } else {
                            start..next
                        };
                    }
                    self.edit_address(None, "");
                }
                "left" | "right" | "home" | "end" => {
                    let pos = match k.key.as_str() {
                        "left" => {
                            if start == end {
                                prev
                            } else {
                                start
                            }
                        }
                        "right" => {
                            if start == end {
                                next
                            } else {
                                end
                            }
                        }
                        "home" => 0,
                        _ => self.address.len(),
                    };
                    self.selection = pos..pos;
                }
                _ if k.key_char.is_some() && !command => return, // GPUI text input (including IME).
                _ => {}
            }
        } else if let Some(target) = self.displayed().map(|frame| frame.target.clone()) {
            if command && k.key == "v" {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.send(
                        BrowserViewOp::Text {
                            target: &target,
                            text: &text,
                        },
                        cx,
                    );
                }
            } else if let Some(key) = dom_key(k) {
                let modifiers = u8::from(m.alt)
                    | (u8::from(m.control) << 1)
                    | (u8::from(m.platform) << 2)
                    | (u8::from(m.shift) << 3);
                self.send(
                    BrowserViewOp::Key {
                        target: &target,
                        key: &key,
                        modifiers,
                    },
                    cx,
                );
            } else if k.key_char.is_some() && !command {
                return;
            }
        }
        cx.stop_propagation();
        window.prevent_default();
        cx.notify();
    }

    fn start_address(&mut self, window: &mut Window) {
        if !self.address_input_enabled() { return; }
        if self.annotation.active() {
            if self.annotation.editing().is_some() { self.address_focus.focus(window); }
            return;
        }
        #[cfg(all(target_os = "macos", debug_assertions))]
        if let Some(view) = self
            .fast
            .as_ref()
            .and_then(|fast| fast.page.view.as_ref())
        {
            // GPUI focus can still point to the address after AppKit focuses the child.
            view.blur();
        }
        if !self.address_focus.is_focused(window) || self.address_target.is_none() {
            self.page_preedit = None;
            self.address_target = self.frame.as_ref().map(|f| f.wire.target.clone());
            self.address = self
                .frame
                .as_ref()
                .map_or_else(String::new, |f| f.wire.url.clone());
            #[cfg(all(target_os = "macos", debug_assertions))]
            if self.uses_cef() {
                self.address_target = Some(String::new());
                self.address = self
                    .fast
                    .as_ref()
                    .and_then(|fast| fast.page.view.as_ref())
                    .and_then(cef_view::CefView::current_url)
                    .unwrap_or_default();
            }
            if let Some(url) = self.paused_url() { self.address = url.to_owned(); }
            self.selection = 0..self.address.len();
            self.marked = None;
            self.address_focus.focus(window);
        }
    }

    fn pointer(&mut self, position: Point<Pixels>, kind: Pointer, cx: &mut Context<Self>) {
        // CEF annotation gets clicks and wheel reflow exclusively from its native shield.
        if self.input_covered || self.annotation.active() && self.uses_cef() { return; }
        let Some(frame) = self.displayed() else {
            return;
        };
        let bounds = self.viewport.get();
        let Some((x, y)) = frame_coordinates(bounds, position, frame.width, frame.height) else {
            return;
        };
        let annotating = self.annotation.active();
        if annotating && !matches!(kind, Pointer::Wheel(_)) {
            self.annotation_pointer(x, y, kind, cx);
            return;
        }
        if annotating && !self.annotation_can_scroll() { return; }
        let target = frame.target.clone();
        let op = match kind {
            Pointer::Click => BrowserViewOp::Click {
                target: &target,
                x,
                y,
            },
            Pointer::Move => BrowserViewOp::Move {
                target: &target,
                x,
                y,
            },
            Pointer::Wheel(delta) => BrowserViewOp::Wheel {
                target: &target,
                x,
                y,
                dx: -f32::from(delta.x) * frame.width as f32 / f32::from(bounds.size.width),
                dy: -f32::from(delta.y) * frame.height as f32 / f32::from(bounds.size.height),
            },
        };
        if matches!(kind, Pointer::Move) {
            // Motion is lossy under pipe backpressure; do not repaint an error on every move.
            let _ = self.control.view(op);
        } else if self.send(op, cx) && annotating {
            self.annotation_scrolled(cx);
        }
    }
}

#[derive(Clone, Copy)]
enum Pointer {
    Click,
    Move,
    Wheel(Point<Pixels>),
}

impl Render for BrowserView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button = widgets::action_button::<Self>;
        let dev_style = dev_ui::Style::current(cx);
        let padding = dev_style.and_then(|style| style.browser_padding_px).map(|v| rems(v / BASE_REM_PX));
        let fast_selected = self.uses_cef();
        let active = self
            .frame
            .as_ref()
            .filter(|_| !fast_selected)
            .map(|f| &f.wire);
        let nav_state = (active.is_some(), active.is_some(), active.is_some(), false);
        #[cfg(all(target_os = "macos", debug_assertions))]
        let nav_state = if let Some(fast) = &self.fast {
            let (back, forward, loading) = fast.page.navigation;
            let live = fast.visible && fast.page.view.is_some();
            (live && back, live && forward, live, live && loading)
        } else {
            nav_state
        };
        let nav_state = if let Some(history) = &self.history {
            let ready = !self.needs_profile && (fast_selected && self.address_input_enabled() || active.is_some());
            (ready && history.step(false).is_some(), ready && history.step(true).is_some(), nav_state.2, nav_state.3)
        } else { nav_state };
        let mut nav = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .px_2()
            .when_some(padding, |el, padding| el.px(padding))
            .py_1();
        let (back, forward, live, loading) = if self.annotation.active() { (false, false, false, false) } else { nav_state };
        let reload = if loading {
            (4, "×", "Stop", live)
        } else {
            (3, "↻", "Reload", live)
        };
        for (op, icon, label, enabled) in
            [(1, "←", "Back", back), (2, "→", "Forward", forward), reload]
        {
            nav = nav.child(
                widgets::action_button_with_style(
                    cx,
                    ("browser-nav", op as usize),
                    icon,
                    enabled,
                    |button| {
                        button.when_else(
                            enabled,
                            |button| button.hover(|s| s.bg(rgb(0x394354))),
                            |button| button.opacity(0.45),
                        )
                    },
                    move |this, window, cx| {
                        if let Some(history) = &this.history && matches!(op, 1 | 2) {
                            if let Some(index) = history.step(op == 2) && let Some(url) = history.urls.get(index).cloned() {
                                this.navigate_to(&url, Some(index), window, cx);
                            }
                            return;
                        }
                        if op == 4 && let Some(history) = &mut this.history { history.cancel(); }
                        #[cfg(all(target_os = "macos", debug_assertions))]
                        if this.uses_cef() {
                            this.stop_local_agent(cx);
                            let fast = this.fast.as_ref().unwrap();
                            if fast.visible
                                && let Some(view) = &fast.page.view
                            {
                                view.action(op);
                                this.invalidate_cef_tools("browser navigation changed", cx);
                                this.refresh_fast_state(cx);
                            }
                            return;
                        }
                        let Some(target) = this.displayed().map(|frame| frame.target.clone())
                        else {
                            return;
                        };
                        let op = match op {
                            1 => BrowserViewOp::Back { target: &target },
                            2 => BrowserViewOp::Forward { target: &target },
                            _ => BrowserViewOp::Reload { target: &target },
                        };
                        this.send(op, cx);
                        this.focus_page(window);
                    },
                )
                .tooltip(move |_, cx| cx.new(|_| AgentTooltip(label.into(), 100.)).into()),
            );
        }
        let focused = self.address_focus.is_focused(window) && self.address_target.is_some();
        let editing_comment = self.annotation.editing().is_some();
        let editing = focused || editing_comment;
        let url = if editing {
            &self.address
        } else {
            active.map_or("", |frame| frame.url.as_str())
        };
        #[cfg(all(target_os = "macos", debug_assertions))]
        let url = if fast_selected && !editing {
            self.fast
                .as_ref()
                .and_then(|fast| fast.page.current_url.as_deref())
                .unwrap_or_default()
        } else {
            url
        };
        let url = if editing { url } else { self.paused_url().unwrap_or(url) };
        let focus = self.address_focus.clone();
        let entity = cx.entity();
        let mut address = div()
            .id("browser-address")
            .relative()
            .track_focus(&self.address_focus)
            .flex_1()
            .min_w_0()
            .px_2()
            .when_some(padding, |el, padding| el.px(padding))
            .py_1()
            .rounded_sm()
            .bg(rgb(dev_style.map_or(0x15191f, |style| style.address_color)))
            .overflow_hidden()
            .cursor_text()
            .text_xs()
            .when_some(dev_style.and_then(|style| style.address_font_px), |el, font| {
                el.text_size(rems(font / BASE_REM_PX))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.start_address(window);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                    },
                )
                .absolute()
                .inset_0(),
            );
        if focused {
            address = address.child(
                div()
                    .flex()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(url[..self.selection.start].to_owned())
                    .child(
                        div()
                            .bg(rgb(0x355283))
                            .child(url[self.selection.clone()].to_owned()),
                    )
                    .child(div().w(px(1.)).flex_none().bg(rgb(dev_style.map_or(0xb5cdfb, |style| style.accent_color))))
                    .child(url[self.selection.end..].to_owned()),
            );
        } else {
            address = address.child(div().truncate().child(if url.is_empty() {
                if editing_comment {
                    "Add a comment"
                } else if fast_selected {
                    "Enter address (HTTP/S)"
                } else {
                    "http:// or https://"
                }
                .to_owned()
            } else {
                url.to_owned()
            }));
        }
        let (address, comment_editor) = if self.annotation.editing().is_some() {
            let label = active.map_or("", |frame| frame.url.as_str());
            (div().flex_1().min_w_0().px_2().py_1().text_xs().truncate().child(label.to_owned()).into_any_element(),
                Some(address.into_any_element()))
        } else {
            (address.into_any_element(), None)
        };
        #[cfg(all(target_os = "macos", debug_assertions))]
        let fast_error = self
            .fast
            .as_ref()
            .and_then(|fast| fast.launch.as_ref().err().cloned().or_else(|| fast.page.error.clone()));
        #[cfg(not(all(target_os = "macos", debug_assertions)))]
        let fast_error = None;
        let annotating = self.annotation.active();
        let (agent_controls, error) = if annotating {
            // Annotation uses the last painted viewport; hide its chrome without reflowing it.
            let chrome = self.painted_chrome.borrow();
            (chrome.agent_row.then(Self::local_agent_row), chrome.error.clone())
        } else {
            (self.local_agent_controls(cx), fast_error.or_else(|| self.error.clone()))
        };
        let chrome = (!annotating).then(|| AnnotationChrome {
            agent_row: agent_controls.is_some(),
            error: error.clone(),
        });
        let painted_chrome = self.painted_chrome.clone();
        let viewport = self.viewport.clone();
        let stream_layout = self.input_visible && !fast_selected && !self.needs_profile;
        let stream_size = self.stream.map(|stream| stream.size);
        let zoom_index = self.zoom_index;
        let focus = self.page_focus.clone();
        let entity = cx.entity();
        let painted = self.painted.clone();
        let has_frame = active.is_some();
        let (annotation_overlays, annotation_dock) = annotation::ui::annotation_overlays(self, comment_editor, cx);
        let page = div()
            .id("browser-viewport")
            .track_focus(&self.page_focus)
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(0x191d23))
            .flex()
            .items_center()
            .justify_center()
            .when_some(
                self.frame.as_ref().filter(|_| has_frame).map(|f| f.image.clone()),
                |el, image| {
                    el.child(div().absolute().inset_0().child(img(image).size_full().object_fit(ObjectFit::Fill)))
                },
            )
            .when(
                self.paused_url().is_some() && !self.needs_profile,
                |el| el.child("Restored tab · review the address before opening it"),
            )
            .when(
                !has_frame && !fast_selected && !self.needs_profile && self.paused_url().is_none(),
                |el| el.child("Waiting for the local browser…"),
            )
            .when_some(
                self.page_preedit.as_ref().map(|(_, text)| text.clone()),
                |el, text| {
                    el.child(
                        div()
                            .absolute()
                            .bottom_2()
                            .left_2()
                            .px_2()
                            .py_0p5()
                            .bg(rgb(0x15191f))
                            .child(text),
                    )
                },
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        viewport.set(bounds);
                        stream_layout && zoomed_viewport(bounds.size, zoom_index) != stream_size
                    },
                    move |bounds, changed, window, cx| {
                        if changed {
                            let view = entity.downgrade();
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |view, cx| view.layout_stream(cx));
                            });
                        }
                        painted.set(has_frame);
                        if let Some(chrome) = chrome {
                            painted_chrome.replace(chrome);
                        }
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                    },
                )
                .absolute()
                .inset_0(),
            )
            .children(self.agent_pointer_overlay(cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, window, cx| {
                    if !this.input_visible || this.input_covered || this.needs_profile || this.uses_cef()
                        || (this.annotation.active() && !window.is_window_active())
                    {
                        return;
                    }
                    if this.annotation.editing().is_some() {
                        cx.stop_propagation();
                        return;
                    }
                    this.marked = None;
                    this.page_preedit = None;
                    this.focus_page(window);
                    this.annotation_click_window(window);
                    this.pointer(e.position, Pointer::Click, cx);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                if !this.annotation.active() || window.is_window_active() {
                    this.pointer(e.position, Pointer::Move, cx);
                }
            }))
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, window, cx| {
                if !this.annotation.active() || window.is_window_active() {
                    this.pointer(e.position, Pointer::Wheel(e.delta.pixel_delta(px(28.))), cx);
                    cx.stop_propagation();
                }
            }))
            .children(annotation_overlays);
        #[cfg(all(target_os = "macos", debug_assertions))]
        let page = page.when(fast_selected, |page| {
            let needs_address = self
                .fast
                .as_ref()
                .is_some_and(|fast| fast.page.requested_url.is_none());
            let page = page.when(needs_address, |page| {
                page.child("Enter an address to open a page.")
            });
            let entity = cx.weak_entity();
            page.child(
                canvas(
                    |bounds, window, _| bounds.intersect(&window.content_mask().bounds),
                    move |_, bounds, window, cx| {
                        if entity.upgrade().is_some_and(|view| {
                            view.read(cx).fast.as_ref().is_some_and(|fast| fast.visible)
                        }) {
                            window.defer(cx, move |window, cx| {
                                let _ = entity.update(cx, |view, cx| {
                                    view.sync_fast_surface(window, bounds, cx)
                                });
                            });
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
        });
        let viewport_label = self.viewport_size()
            .map(|(width, height)| {
                if fast_selected { format!("Viewport · {width} × {height}") }
                else { format!("Viewport · {width} × {height} · {}%", ZOOM_LEVELS[self.zoom_index]) }
            })
            .unwrap_or_else(|| "Browser location".into());
        let location = self.panel.as_ref().and_then(|(desktop, ticket)| {
            Desktop::browser_location_controls(desktop, *ticket, cx)
        }).unwrap_or_else(|| div().text_xs().child("Local"));
        let panel_controls = self.panel.as_ref().and_then(|(desktop, ticket)| {
            Desktop::browser_panel_controls(desktop, *ticket, self.host_backed, cx)
        });
        let mut profile_controls = Vec::new();
        if let Some((desktop, ticket)) = &self.panel {
            if self.needs_profile {
                let desktop = desktop.clone();
                let ticket = *ticket;
                profile_controls.push(widgets::action_button::<Self>(cx, "browser-apply-profile", "Use selected profile", move |_, window, cx| {
                    let desktop = desktop.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = desktop.update(cx, |d, cx| d.replace_saved_browser_profile(ticket, window, cx));
                    });
                }));
            }
        }
        let root = div()
            .id("embedded-browser")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(dev_style.map_or(0x242a33, |style| style.browser_bar_color)))
            .on_key_down(cx.listener(Self::key_down))
            .child(
                nav.child(address)
                    .child(
                        button(cx, "browser-go", "➜", Self::navigate).tooltip(|_, cx| {
                            cx.new(|_| AgentTooltip("Go".into(), 100.)).into()
                        }),
                    )
                    .child(
                        div()
                            .id("browser-location")
                            .flex_none()
                            .whitespace_nowrap()
                            .child(location)
                            .tooltip(move |_, cx| cx.new(|_| AgentTooltip(viewport_label.clone(), 150.)).into()),
                    )
                    .child(widgets::action_button::<Self>(cx, "browser-annotate", if self.annotation.active() { "Exit annotation" } else if self.host_backed { "Annotate Remote" } else { "Annotate" }, Self::toggle_annotation)
                        .debug_selector(|| "browser-annotate".into()))
                    .children(panel_controls),
            )
            .children(agent_controls)
            .when(!profile_controls.is_empty(), |root| root.child(div().flex().flex_wrap().px_2().gap_1().children(profile_controls)))
            .children(error.map(|error| {
                div()
                    .px_2()
                    .text_xs()
                    .text_color(rgb(0xe5c07b))
                    .child(error)
                    .when(annotating, |el| el.invisible())
            }));
        root.child(page).children(annotation_dock.map(|dock| {
            div().id("annotation-dock").flex_none().h(px(112.)).overflow_y_scroll().child(dock)
        }))
    }
}

fn utf16_bytes(text: &str, range: Range<usize>) -> Range<usize> {
    let offset = |n| {
        let mut units = 0;
        for (i, ch) in text.char_indices() {
            if units >= n {
                return i;
            }
            units += ch.len_utf16();
        }
        text.len()
    };
    offset(range.start)..offset(range.end.max(range.start))
}

fn utf16_selection(text: &str, bytes: Range<usize>) -> Range<usize> {
    let start = text[..bytes.start].encode_utf16().count();
    start..start + text[bytes].encode_utf16().count()
}

impl EntityInputHandler for BrowserView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Option<Range<usize>>,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = if self.address_focus.is_focused(window) {
            &self.address
        } else {
            &self.page_preedit.as_ref()?.1
        };
        Some(text[utf16_bytes(text, range)].to_owned())
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = if self.address_focus.is_focused(window) {
            utf16_selection(&self.address, self.selection.clone())
        } else {
            let end = self
                .page_preedit
                .as_ref()
                .map_or(0, |(_, text)| text.encode_utf16().count());
            end..end
        };
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }
    fn marked_text_range(
        &self,
        window: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.address_focus.is_focused(window) {
            self.marked
                .clone()
                .map(|range| utf16_selection(&self.address, range))
        } else {
            self.page_preedit
                .as_ref()
                .map(|(_, text)| 0..text.encode_utf16().count())
        }
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.input_covered || self.annotation_send_pending() { return; }
        self.marked = None;
        self.page_preedit = None;
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.address_input_enabled() || self.annotation.active() && self.annotation.editing().is_none() {
            return;
        }
        if self.address_focus.is_focused(window) {
            self.start_address(window);
            self.edit_address(range, text);
            self.marked = None;
            cx.notify();
        } else if self.page_focus.is_focused(window)
            && let Some(target) = self.displayed().map(|frame| frame.target.clone())
        {
            let committed = if let Some((previous, mut marked)) = self.page_preedit.take() {
                if previous != target {
                    return;
                }
                let bytes = range.map_or(0..marked.len(), |r| utf16_bytes(&marked, r));
                marked.replace_range(bytes, text);
                marked
            } else {
                text.to_owned()
            };
            if !committed.is_empty() {
                self.send(
                    BrowserViewOp::Text {
                        target: &target,
                        text: &committed,
                    },
                    cx,
                );
            }
            cx.notify();
        }
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.address_input_enabled() || self.annotation.active() && self.annotation.editing().is_none() { return; }
        if self.address_focus.is_focused(window) {
            self.start_address(window);
            let bytes = self.edit_address(range, text);
            if let Some(selected) = selected {
                let local = utf16_bytes(&self.address[bytes.clone()], selected);
                self.selection = bytes.start + local.start..bytes.start + local.end;
            }
            self.marked = (!bytes.is_empty()).then_some(bytes);
            cx.notify();
        } else if self.page_focus.is_focused(window)
            && let Some(target) = self.displayed().map(|frame| frame.target.clone())
        {
            let (_, mut marked) = self
                .page_preedit
                .take()
                .filter(|(old, _)| old == &target)
                .unwrap_or_default();
            let bytes = range.map_or(0..marked.len(), |r| utf16_bytes(&marked, r));
            marked.replace_range(bytes, text);
            self.page_preedit = (!marked.is_empty()).then_some((target, marked));
            cx.notify();
        }
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

fn dom_key(key: &Keystroke) -> Option<String> {
    let name = match key.key.as_str() {
        "backspace" => "Backspace",
        "delete" => "Delete",
        "enter" => "Enter",
        "escape" => "Escape",
        "tab" => "Tab",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "insert" => "Insert",
        "space" if key.key_char.is_none() => " ",
        name if name
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n)) =>
        {
            return Some(name.to_ascii_uppercase());
        }
        name if (key.modifiers.control || key.modifiers.platform) && name.chars().count() == 1 => {
            name
        }
        _ => return None,
    };
    Some(name.into())
}

fn zoom_step(index: usize, step: i32) -> usize {
    match step {
        -1 => index.saturating_sub(1),
        1 => (index + 1).min(ZOOM_LEVELS.len() - 1),
        _ => DEFAULT_ZOOM,
    }
}

fn valid_logical_viewport((w, h): (u32, u32)) -> bool {
    (32..=8192).contains(&w) && (32..=8192).contains(&h) && w * h <= 16_777_216
}

fn zoomed_viewport(viewport: Size<Pixels>, index: usize) -> Option<(u32, u32)> {
    let scale = 100. / f32::from(ZOOM_LEVELS[index]);
    let w = (f32::from(viewport.width) * scale).round() as u32;
    let h = (f32::from(viewport.height) * scale).round() as u32;
    valid_logical_viewport((w, h)).then_some((w, h))
}

fn frame_coordinates(
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    width: u32,
    height: u32,
) -> Option<(f32, f32)> {
    let u = (position.x - bounds.origin.x) / bounds.size.width;
    let v = (position.y - bounds.origin.y) / bounds.size.height;
    ((0. ..1.).contains(&u) && (0. ..1.).contains(&v))
        .then(|| (u * width as f32, v * height as f32))
}

fn decode(frame: &BrowserFrame) -> Option<Arc<RenderImage>> {
    if frame.jpeg.len() > MAX_VIEW_JPEG {
        return None;
    }
    use image::ImageDecoder as _;
    let jpeg = STANDARD.decode(&frame.jpeg).ok()?;
    let mut decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(jpeg)).ok()?;
    let dimensions = decoder.dimensions();
    if !valid_preview_dimensions(dimensions, (frame.width, frame.height)) { return None; }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(dimensions.0);
    limits.max_image_height = Some(dimensions.1);
    limits.max_alloc = Some(32 * 1024 * 1024);
    decoder.set_limits(limits).ok()?;
    let mut rgba = image::DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
    if rgba.dimensions() != dimensions {
        return None;
    }
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(room_icon::downloaded(rgba))
}

fn release(image: Arc<RenderImage>, cx: &mut App) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::core::prelude::v1::test;


    #[test]
    fn browser_viewport_is_logical_not_the_jpeg_budget() {
        let fit = |w, h| zoomed_viewport(size(px(w), px(h)), DEFAULT_ZOOM);
        assert_eq!(fit(800.6, 600.4), Some((801, 600)));
        assert_eq!(fit(64., 48.), Some((64, 48)));
        assert_eq!(fit(3840., 2160.), Some((3840, 2160)));
        assert_eq!(fit(8192., 2048.), Some((8192, 2048)));
        assert_eq!(fit(8192., 2049.), None);
        assert_eq!(fit(31., 600.), None);
        assert_eq!(fit(800., f32::INFINITY), None);
        let zoom = zoom_step(DEFAULT_ZOOM, 1);
        assert_eq!(ZOOM_LEVELS[zoom], 110);
        assert_eq!(zoomed_viewport(size(px(900.), px(660.)), zoom), Some((818, 600)));
        assert_eq!(zoomed_viewport(size(px(990.), px(660.)), zoom), Some((900, 600)));
        assert_eq!(zoom_step(zoom, 0), DEFAULT_ZOOM);
        assert_eq!(zoom_step(0, -1), 0);
        assert_eq!(zoom_step(ZOOM_LEVELS.len() - 1, 1), ZOOM_LEVELS.len() - 1);
    }

    fn frame_for(stream: ViewStream) -> BrowserFrame {
        BrowserFrame {
            capture_id: Some(stream.id), target: "page".into(), url: String::new(),
            title: String::new(), width: stream.size.0, height: stream.size.1,
            jpeg: "jpeg".into(), tabs: vec![], annotation_revision: None, pointer_epoch: None,
        }
    }

    fn layout(view: &mut BrowserView, width: f32, height: f32) {
        view.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(width), px(height))));
    }

    #[gpui::test]
    fn browser_view_starts_stream_from_first_painted_layout(cx: &mut gpui::TestAppContext) {
        struct Panel(Entity<BrowserView>);
        impl Render for Panel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().flex().flex_col().child(self.0.clone())
            }
        }
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let (panel, window) = cx.add_window_view(|_, cx| Panel(cx.new(|cx| {
            let mut view = BrowserView::new(control, cx);
            view.set_visible(true, false, cx);
            assert!(view.stream.is_none());
            view
        })));
        window.update(|window, app| window.draw(app).clear());
        window.run_until_parked();
        window.update(|_, app| {
            let view = panel.read(app).0.read(app);
            let expected = zoomed_viewport(view.viewport.get().size, DEFAULT_ZOOM).expect("painted panel has a valid viewport");
            assert_eq!(view.stream.map(|stream| stream.size), Some(expected));
        });
    }

    #[gpui::test]
    fn browser_view_stream_accepts_repeated_frames_without_idle_retry(cx: &mut gpui::TestAppContext) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let view = cx.update(|app| app.new(|cx| BrowserView::new(control, cx)));
        let id = cx.update(|app| view.update(app, |view, cx| {
            view.set_visible(true, false, cx);
            view.sync_stream(None, cx);
            assert!(view.stream.is_none(), "wait for the first drawable layout");
            layout(view, 320., 200.);
            view.sync_stream(None, cx);
            let stream = view.stream.unwrap();
            let response = Arc::new(frame_for(stream));
            let image = room_icon::downloaded(image::RgbaImage::new(320, 200));
            for _ in 0..2 {
                assert!(view.accepts_capture(&response));
                view.receive_frame(response.clone(), Some(image.clone()), cx);
                assert!(view.displayed().is_none(), "input must wait for painting");
                view.painted.set(true);
                assert_eq!(view.displayed().unwrap().capture_id, Some(stream.id));
            }
            assert!(view.first_frame.is_none());
            stream.id
        }));
        cx.run_until_parked();
        cx.background_executor.advance_clock(FRAME_TIMEOUT * 3);
        cx.read(|app| assert_eq!(view.read(app).stream.unwrap().id, id));
    }

    #[gpui::test]
    fn browser_view_resize_and_hide_retire_captures(cx: &mut gpui::TestAppContext) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let view = cx.update(|app| app.new(|cx| BrowserView::new(control, cx)));
        let old = cx.update(|app| view.update(app, |view, cx| {
            view.set_visible(true, false, cx);
            layout(view, 320., 200.);
            view.sync_stream(None, cx);
            let old = view.stream.unwrap();
            for width in [500., 800.] {
                layout(view, width, 600.);
                view.layout_stream(cx);
            }
            assert_eq!(view.stream.unwrap().id, old.id, "resize is coalesced");
            assert!(!view.accepts_capture(&frame_for(old)));
            old
        }));
        cx.run_until_parked();
        cx.background_executor.advance_clock(STREAM_RESIZE_DELAY);
        cx.update(|app| view.update(app, |view, cx| {
            let resized = view.stream.unwrap();
            assert!(resized.id > old.id);
            assert_eq!(resized.size, (800, 600));
            assert!(!view.accepts_capture(&frame_for(old)), "late decode after resize");
            assert!(view.accepts_capture(&frame_for(resized)));
            view.set_visible(false, false, cx);
            assert!(view.stream.is_none() && !view.stop_pending, "stop enqueued on hide");
            assert!(!view.accepts_capture(&frame_for(resized)), "late decode after hide");
            view.set_visible(true, false, cx);
            layout(view, 800., 600.);
            view.sync_stream(None, cx);
            assert!(view.stream.unwrap().id > resized.id);
            assert!(!view.accepts_capture(&frame_for(resized)), "tab return is a fresh subscription");
        }));
    }

    #[test]
    fn browser_view_decodes_only_safe_proportional_jpeg_dimensions() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(
                &vec![0; 320 * 200 * 3],
                320,
                200,
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        let mut frame = BrowserFrame {
            capture_id: None,
            target: "page".into(),
            url: String::new(),
            title: String::new(),
            width: 320,
            height: 200,
            jpeg: STANDARD.encode(jpeg),
            tabs: vec![],
            annotation_revision: None, pointer_epoch: None,
        };
        assert!(decode(&frame).is_some());
        frame.width = 640;
        frame.height = 400;
        assert!(decode(&frame).is_some());
        frame.width = 641;
        assert!(decode(&frame).is_some());
        frame.width = 800;
        assert!(decode(&frame).is_none());
        frame.width = 319;
        assert!(decode(&frame).is_none());
        assert!(valid_preview_dimensions((1920, 1080), (3840, 2160)));
        assert!(valid_preview_dimensions((2560, 10), (8192, 32)));
        assert!(!valid_preview_dimensions((1920, 1200), (3840, 2400)));
        assert!(!valid_preview_dimensions((2561, 9), (8192, 32)));
        frame.width = 320;
        frame.height = 200;
        frame.jpeg = "aW52YWxpZA==".into();
        assert!(decode(&frame).is_none());
    }

    #[gpui::test]
    fn browser_hidden_document_commit_clears_handoff_witness(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (control, _) = ddg_agents_transport::service_bridge::browser_control();
            let view = cx.new(|cx| BrowserView::new(control, cx));
            view.update(cx, |view, cx| {
                let mut history = BrowserHistory::default();
                let url = "https://public.example.org/page";
                assert!(history.observe(url));
                view.history = Some(history);
                assert!(!view.input_visible && view.saved_current_is_displayed(url));
                view.view_invalidated(cx);
                assert!(!view.saved_current_is_displayed(url));
                assert_eq!(view.history.as_ref().unwrap().current_url(), Some(url));
            });
        });
    }

    #[gpui::test]
    fn browser_view_private_transition_clears_and_restarts_stream(cx: &mut gpui::TestAppContext) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        cx.update(|app| {
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.set_visible(true, false, cx);
                layout(view, 320., 200.);
                view.sync_stream(None, cx);
                let old = view.stream.unwrap();
                let mut wire = frame_for(old);
                wire.url = "https://example.org/".into();
                wire.title = "Old metadata".into();
                view.receive_frame(Arc::new(wire), Some(room_icon::downloaded(image::RgbaImage::new(320, 200))), cx);
                view.address = "Old address".into();
                view.set_host_viewable(false, cx);
                assert!(!view.input_visible);
                assert!(view.frame.is_none() && view.agent_metadata.is_none());
                assert!(view.address.is_empty() && view.sidebar_title.is_empty());
                assert!(!view.accepts_capture(&frame_for(old)));
                view.set_host_viewable(true, cx);
                view.set_visible(true, false, cx);
                layout(view, 320., 200.);
                view.sync_stream(None, cx);
                assert!(view.stream.unwrap().id > old.id);
                assert!(!view.accepts_capture(&frame_for(old)));
            });
        });
    }

    #[gpui::test]
    fn browser_view_retries_missing_first_frame_only_once(cx: &mut gpui::TestAppContext) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let view = cx.update(|app| app.new(|cx| BrowserView::new(control, cx)));
        let first = cx.update(|app| view.update(app, |view, cx| {
            view.set_visible(true, false, cx);
            layout(view, 320., 200.);
            view.sync_stream(None, cx);
            view.stream.unwrap()
        }));
        cx.run_until_parked();
        cx.background_executor.advance_clock(FRAME_TIMEOUT);
        let retry = cx.read(|app| {
            let view = view.read(app);
            assert!(!view.accepts_capture(&frame_for(first)));
            let retry = view.stream.unwrap();
            assert!(retry.id > first.id);
            retry
        });
        cx.background_executor.advance_clock(FRAME_TIMEOUT * 2);
        cx.read(|app| {
            let view = view.read(app);
            assert_eq!(view.stream.unwrap().id, retry.id);
            assert_eq!(view.error.as_deref(), Some(STREAM_TIMEOUT_ERROR));
            assert!(view.first_frame.is_none());
        });
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[gpui::test]
    fn browser_fast_escape_and_unfocused_go_cannot_submit_an_address(
        cx: &mut gpui::TestAppContext,
    ) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut view = BrowserView::new(control, cx);
            view.fast = Some(FastBrowser {
                ..Default::default()
            });
            view.set_visible(true, false, cx);
            view.start_address(window);
            view.edit_address(None, "http://localhost/discarded");
            view
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            view.update(app, |view, cx| {
                assert!(view.address.is_empty());
                assert!(view.address_target.is_none());
                view.address = "http://localhost/stale".into();
                view.address_target = Some(String::new());
                view.navigate(window, cx);
                assert!(
                    view.fast
                        .as_ref()
                        .unwrap()
                        .page
                        .requested_url
                        .is_none()
                );
                assert!(view.address.is_empty());
                assert!(view.address_focus.is_focused(window));
            });
        });
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[gpui::test]
    fn browser_annotation_ignores_page_zoom_shortcuts_in_both_backends(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            for cef in [false, true] {
                let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
                let view = app.new(|cx| BrowserView::new(control, cx));
                view.update(app, |view, cx| {
                    if cef { view.fast = Some(FastBrowser::default()); }
                    view.set_visible(true, false, cx);
                    layout(view, 320., 200.);
                    let zoom = zoom_step(DEFAULT_ZOOM, 1);
                    view.zoom_index = zoom;
                    for key in ["+", "-", "0"] {
                        view.activate_annotation((42, "pi"), window);
                        assert!(view.page_focus.is_focused(window));
                        let mut keystroke = gpui::Keystroke::parse("cmd-0").unwrap();
                        keystroke.key = key.into();
                        view.key_down(&KeyDownEvent { keystroke, is_held: false }, window, cx);
                        assert!(view.annotation.active(), "zoom key {key}, CEF={cef}");
                        assert_eq!(view.zoom_index, zoom);
                    }
                });
            }
        });
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[gpui::test]
    fn browser_fast_address_paste(cx: &mut gpui::TestAppContext) {
        let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut view = BrowserView::new(control, cx);
            view.fast = Some(FastBrowser {
                ..Default::default()
            });
            view.set_visible(true, false, cx);
            view.focus_page(window);
            view
        });
        let url = "http://localhost:3000/";
        cx.update(|_, app| app.write_to_clipboard(ClipboardItem::new_string(url.into())));
        cx.simulate_keystrokes("cmd-l cmd-v");
        cx.update(|_, app| assert_eq!(view.read(app).address, url));
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[gpui::test]
    fn browser_fast_mode_skips_node_streams_and_respects_overlays(cx: &mut gpui::TestAppContext) {
        cx.update(|app| {
            let (control, _commands) = ddg_agents_transport::service_bridge::browser_control();
            let view = app.new(|cx| BrowserView::new(control, cx));
            view.update(app, |view, cx| {
                view.set_visible(true, false, cx);
                assert!(view.address_input_enabled());
                view.fast = Some(FastBrowser {
                    ..Default::default()
                });
                view.set_visible(true, false, cx);
                assert!(view.address_input_enabled());
                view.viewport
                    .set(Bounds::new(point(px(0.), px(0.)), size(px(320.), px(200.))));
                view.sync_stream(None, cx);
                assert!(view.stream.is_none());
                view.receive_frame(
                    Arc::new(BrowserFrame {
                        capture_id: None,
                        target: "page".into(),
                        url: "http://localhost:8000".into(),
                        title: String::new(),
                        width: 320,
                        height: 200,
                        jpeg: String::new(),
                        tabs: vec![],
                        annotation_revision: None, pointer_epoch: None,
                    }),
                    None,
                    cx,
                );
                assert!(view.frame.is_none());
                assert!(view.error.is_none());
                view.set_visible(true, true, cx);
                assert!(!view.address_input_enabled());
            });
        });
    }

    #[test]
    fn browser_view_coordinates_skip_letterboxing_and_scale_to_css_pixels() {
        let surface = Bounds::new(point(px(10.), px(20.)), size(px(300.), px(300.)));
        let image = ObjectFit::Contain.get_bounds(
            surface,
            size(gpui::DevicePixels(600), gpui::DevicePixels(300)),
        );
        let coords = |x, y| frame_coordinates(image, point(px(x), px(y)), 600, 300);
        assert_eq!(coords(160., 94.), None);
        assert_eq!(coords(160., 170.), Some((300., 150.)));
        assert_eq!(coords(310., 170.), None);
    }
}
