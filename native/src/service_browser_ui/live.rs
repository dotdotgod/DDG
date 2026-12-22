use super::*;
use ddg_agents_proto::host::{
    browser_live::{BrowserLiveMode, BrowserLiveOp, FEATURE_BROWSER_LIVE_ANNOTATION_V1, FEATURE_BROWSER_LIVE_V1},
    browser_tabs::{BrowserTab, BrowserTabLocation as Location, FEATURE_BROWSER_TABS_V1, MAX_BROWSER_TABS},
};
use ddg_agents_transport::service_bridge::live::{LiveControl, LiveMode, LiveTab, host_view_with_annotations};
use crate::browser_view::annotation::{Recipient, RecipientBinding};
use ddg_agents_transport::NativeConnection;
use session::SessionRoom;

// Host Live needs a saved record; a split's backing record is not a room tab.
const SPLIT_HOST_PROFILE: &str = "ddg-split-host";

pub(super) fn is_split_host_record(tab: &BrowserTab) -> bool {
    tab.location == Location::Host && tab.profile == SPLIT_HOST_PROFILE
}

#[derive(Default)]
pub(super) struct LiveBrowsers {
    opening: HashMap<SessionRoom, OpeningHost>,
    // Native-only association: neither browser's page state goes into the other ticket.
    pairs: HashMap<u64, BrowserPair>,
    host: HashMap<u64, HostView>,
    device: HashMap<SessionRoom, DeviceArm>,
    next_attempt: u64,
    confirm: Option<DeviceConsent>,
    closing: HashSet<u64>,
}

#[derive(Clone)]
enum BrowserLocationSwitch {
    Local(u64),
    Remote(SessionRoom, NativeConnection),
}

struct BrowserPair {
    local: u64,
    remote_active: bool,
    child_room: Option<SessionRoom>,
}

struct OpeningHost {
    ticket: u64,
    connection: NativeConnection,
    source: u64,
    select_on_ack: bool,
}

fn can_select_opened_remote(source: u64, room_matches: bool, selected: Option<u64>, blocked: bool) -> bool {
    room_matches && selected == Some(source) && !blocked
}

struct HostView {
    control: LiveControl,
    pending: Option<(u64, HostAction)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostAction {
    User,
    Private,
    Agent,
    Arm,
    Disarm,
    Detach,
    Close,
}

#[derive(Clone, PartialEq, Eq)]
struct LiveGrant {
    run: ParentRun,
    agent: crate::browser_view::annotation::AnnotationAgent,
}

#[derive(Clone, PartialEq, Eq)]
struct DeviceConsent {
    room: SessionRoom,
    ticket: u64,
    revision: u64,
    url: String,
    grant: LiveGrant,
}

struct DeviceArm {
    consent: DeviceConsent,
    tab: LiveTab,
    attempt: u64,
    phase: DevicePhase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DevicePhase {
    Arming(Option<bool>),
    Armed,
    Uncertain,
    Disarming,
}

impl DevicePhase {
    fn begin_revoke(&mut self, detach: bool) -> bool {
        match self {
            Self::Arming(queued) => {
                *queued = Some(detach || *queued == Some(true));
                false
            }
            Self::Disarming => false,
            _ => {
                *self = Self::Disarming;
                true
            }
        }
    }
}

impl DeviceArm {
    fn is_attempt(&self, attempt: u64, pin: &ddg_agents_transport::NativeConnection) -> bool {
        self.attempt == attempt && self.tab.connection.same_connection(pin) && pin.is_current()
    }
}

impl Desktop {
    fn pin_browser_live(
        &self,
        key: &SessionRoom,
    ) -> Option<(ddg_agents_transport::NativeConnection, BrowserParent)> {
        let machine = self.machine(&key.0.host_id)?;
        let ConnectionState::Connected {
            host_id, conn_id, ..
        } = &machine.conn_state
        else {
            return None;
        };
        if host_id != &key.1 || !machine.rooms.iter().any(|room| room.id == key.0.room_id) {
            return None;
        }
        let transport = &machine.profile.transport;
        let pin = &machine.profile.expected_host_id;
        if matches!(
            transport,
            HostTransport::CloudMesh { .. }
        ) && pin.as_deref() != Some(host_id.as_str())
        {
            return None;
        }
        let client = self.bridge.client(&key.0.host_id)?;
        if !client.supports_feature(FEATURE_BROWSER_LIVE_V1)
            || !client.supports_feature(FEATURE_BROWSER_TABS_V1)
        {
            return None;
        }
        Some((
            client.pin_native_connection(host_id, *conn_id)?,
            BrowserParent {
                host: machine.profile.id.clone(),
                run: (String::new(), 0),
                transport: transport.clone(),
                pin: pin.clone(),
            },
        ))
    }

    fn open_host_browser(
        &mut self,
        key: SessionRoom,
        connection: NativeConnection,
        source: u64,
        cx: &mut Context<Self>,
    ) {
        let child_room = self.browser_child(source).filter(|handle| handle.standalone.is_none()).map(|_| key.clone());
        let state = &mut self.service_browsers;
        if state.live.opening.contains_key(&key) {
            self.notice = Some("A Remote browser is already opening in this room.".into());
            cx.notify();
            return;
        }
        let session = state.sessions.entry(key.clone()).or_default();
        if session.stale || session.tabs.len() >= MAX_BROWSER_TABS {
            self.notice = Some("This room cannot save another browser tab.".into());
            cx.notify();
            return;
        }
        let Some(tab) = new_remote_tab(child_room.is_some()) else {
            self.notice = Some("Could not create a Remote browser tab.".into());
            cx.notify();
            return;
        };
        state.ticket += 1;
        let ticket = state.ticket;
        session.tabs.push((Some(ticket), tab));
        state.live.pairs.insert(ticket, BrowserPair { local: source, remote_active: false, child_room });
        self.save_remote_mode(key, connection, source, ticket, cx);
    }

    fn save_remote_mode(
        &mut self, key: SessionRoom, connection: NativeConnection, source: u64, ticket: u64,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.service_browsers;
        let room = state.sessions.get_mut(&key).unwrap();
        if room.failed.as_ref().is_some_and(|failed| failed.same_connection(&connection)) {
            // Explicit retry must read the authoritative state before resending an uncertain save.
            room.failed = None;
            room.connection = None;
        }
        state.live.opening.insert(key.clone(), OpeningHost {
            ticket, connection, source, select_on_ack: true,
        });
        self.request_browser_session(key, cx);
        self.refresh_browser_location(Some(source), cx);
        cx.notify();
    }

    pub(super) fn maybe_attach_new_host_browser(
        &mut self,
        key: &SessionRoom,
        cx: &mut Context<Self>,
    ) {
        let browsers = &mut self.service_browsers;
        let Some(opening) = browsers.live.opening.get(key) else {
            return;
        };
        let (ticket, pinned) = (opening.ticket, &opening.connection);
        let Some(room) = browsers.sessions.get(key) else {
            return;
        };
        if !pinned.is_current()
            || !room.tabs.iter().any(|(id, _)| *id == Some(ticket))
            || room.stale
            || room
                .failed
                .as_ref()
                .is_some_and(|failed| failed.same_connection(pinned))
        {
            let pinned = pinned.clone();
            self.cancel_browser_open(key, &pinned, cx);
            return;
        }
        let ack = room
            .tabs
            .iter()
            .any(|(id, tab)| *id == Some(ticket) && room.saved.contains(tab))
            && room
                .connection
                .as_ref()
                .is_some_and(|actual| actual.same_connection(pinned));
        if !ack {
            return;
        }
        let opening = browsers.live.opening.remove(key).unwrap();
        if opening.select_on_ack && can_select_opened_remote(
            opening.source, self.browser_session_room().as_ref() == Some(key),
            self.selected_browser_ticket(),
            self.active_overlay.is_some() || self.recovery_review_has_input(),
        ) && self.remote_mode_connection(key).is_some_and(|pin| pin.same_connection(&opening.connection))
            && self.attach_live_browser(ticket, cx)
        {
            let axis = self.browser_split_axis();
            if let Some(source) = self.browser_child(opening.source) {
                source.view.update(cx, |view, cx| view.set_visible(false, false, cx));
            }
            self.service_browsers.select(ticket, axis);
        }
        self.refresh_browser_location(Some(opening.source), cx);
    }

    fn refresh_browser_location(&self, ticket: Option<u64>, cx: &mut Context<Self>) {
        if let Some(view) = ticket.and_then(|id| self.browser_handle(id)).map(|h| &h.view) {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    pub(super) fn cancel_browser_open(&mut self, key: &SessionRoom, connection: &NativeConnection, cx: &mut Context<Self>) {
        let opening = &mut self.service_browsers.live.opening;
        if opening.get(key).is_some_and(|open| open.connection.same_connection(connection)) {
            let source = opening.remove(key).map(|open| open.source);
            self.refresh_browser_location(source, cx);
            cx.notify();
        }
    }

    pub(super) fn unpair_closed_browser(&mut self, ticket: u64, cx: &mut Context<Self>) {
        let other = self.service_browsers.live.pairs.get(&ticket).map(|pair| pair.local)
            .or_else(|| self.paired_remote(ticket));
        self.service_browsers.unpair_browser(ticket);
        self.refresh_browser_location(other, cx);
    }

    fn acknowledged_live_tab(
        &self,
        key: &SessionRoom,
        ticket: u64,
    ) -> Option<(LiveTab, BrowserParent, Location)> {
        let (connection, parent) = self.pin_browser_live(key)?;
        let room = self.service_browsers.sessions.get(key)?;
        if room.stale || !room.connection.as_ref()?.same_connection(&connection) {
            return None;
        }
        let (_, tab) = room
            .tabs
            .iter()
            .find(|(id, tab)| *id == Some(ticket) && room.saved.contains(tab))?;
        Some((
            LiveTab {
                connection,
                room_id: key.0.room_id.clone(),
                tab_id: tab.id.clone(),
            },
            parent,
            tab.location,
        ))
    }

    fn acknowledged_remote_tab(&self, key: &SessionRoom, ticket: u64) -> Option<(LiveTab, BrowserParent)> {
        let connection = self.remote_mode_connection(key)?;
        let (tab, parent, Location::Host) = self.acknowledged_live_tab(key, ticket)? else { return None };
        tab.connection.same_connection(&connection).then_some((tab, parent))
    }

    pub(super) fn attach_live_browser(&mut self, ticket: u64, cx: &mut Context<Self>) -> bool {
        if self.service_browsers.live.closing.contains(&ticket) {
            return false;
        }
        let Some(key) = self.browser_session_room() else {
            return false;
        };
        let Some((tab, parent)) = self.acknowledged_remote_tab(&key, ticket) else {
            self.notice = Some("Host Browser needs a saved tab and a connected, pinned Host with Browser Live support.".into());
            cx.notify();
            return false;
        };
        let Some(record) = self.saved_browser(ticket) else { return false };
        let (parent, top_tab, standalone) = if is_split_host_record(record) {
            let Some(pair) = self.service_browsers.live.pairs.get(&ticket).filter(|p| p.child_room.as_ref() == Some(&key)) else { return false };
            let source = pair.local;
            let Some(local) = self.browser_child(source) else { return false };
            (local.parent.clone(), local.top_tab, None)
        } else {
            (parent, true, Some(key.clone()))
        };
        if let Some(host) = self.service_browsers.live.host.get(&ticket) {
            return host.control.tab.connection.is_current()
                && host.control.tab.connection.same_connection(&tab.connection);
        }
        let (control, commands) = browser_control();
        let (stop, stopped) = oneshot::channel();
        let annotation = self.bridge.client(&key.0.host_id)
            .is_some_and(|client| client.supports_feature(FEATURE_BROWSER_LIVE_ANNOTATION_V1));
        let (live, worker) = host_view_with_annotations(tab, false, stopped, commands, annotation);
        let mut status = live.status.clone();
        let (done, finished) = std::sync::mpsc::channel();
        self.service_browsers.finished.insert(ticket, finished);
        let task = self.bridge.cloud_runtime().spawn(async move {
            let _done = done;
            worker.await;
        });
        let panel = cx.weak_entity();
        let view = cx.new(|cx| {
            let mut view = BrowserView::new(control.clone(), cx).with_panel(panel, ticket);
            view.set_host_viewable(false, cx);
            view
        });
        let handle = ServiceBridgeHandle {
            parent,
            cli: None,
            title: String::new(),
            top_tab,
            standalone,
            scope: None,
            control,
            view,
            pointer_connection: None,
            annotation_connection: None,
            revoke_focus: HashMap::new(),
            _stop: stop,
        };
        self.service_browsers
            .active
            .entry(handle.parent.run.clone())
            .or_default()
            .insert(ticket, handle);
        self.service_browsers.live.host.insert(
            ticket,
            HostView {
                control: live,
                pending: None,
            },
        );
        cx.spawn(async move |desktop, cx| {
            let mut mode = LiveMode::Detached;
            while status.changed().await.is_ok() {
                let event = *status.borrow_and_update();
                let mode_changed = std::mem::replace(&mut mode, event.mode) != event.mode;
                let _ = desktop.update(cx, |d, cx| {
                    let Some(host) = d
                        .service_browsers
                        .live
                        .host
                        .get_mut(&ticket)
                        .filter(|host| host.control.status.same_channel(&status))
                    else {
                        return;
                    };
                    let pending = if host
                        .pending
                        .is_some_and(|(sequence, _)| sequence == event.completed)
                    {
                        host.pending.take().map(|(_, action)| action)
                    } else {
                        None
                    };
                    let viewable = event.viewable && !event.busy && host.pending.is_none();
                    if let Some(view) = d.browser_handle(ticket).map(|handle| handle.view.clone()) {
                        view.update(cx, |view, cx| {
                            if mode_changed { view.set_host_viewable(false, cx); }
                            view.set_host_viewable(viewable, cx);
                        });
                    }
                    if !event.busy && event.mode == LiveMode::Detached && event.error.is_none() {
                        d.retire_host_browser(ticket, cx);
                        if pending == Some(HostAction::Close) {
                            d.close_browser_session(ticket, cx);
                        }
                    } else if let Some(error) = event.error {
                        d.notice = Some(error.into());
                    }
                    cx.notify();
                });
            }
            let _ = task.await;
            let _ = desktop.update(cx, |d, cx| {
                if d.service_browsers
                    .finished
                    .get(&ticket)
                    .is_some_and(|done| {
                        matches!(
                            done.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Disconnected)
                        )
                    })
                {
                    d.service_browsers.finished.remove(&ticket);
                }
                if d.service_browsers
                    .live
                    .host
                    .get(&ticket)
                    .is_some_and(|host| host.control.status.same_channel(&status))
                {
                    d.retire_host_browser(ticket, cx);
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    fn retire_host_browser(&mut self, ticket: u64, cx: &mut Context<Self>) {
        if let Some(handle) = self.browser_handle(ticket) {
            handle.view.update(cx, |view, cx| view.set_visible(false, false, cx));
        }
        self.service_browsers.live.host.remove(&ticket);
        self.service_browsers.active.retain(|_, handles| {
            handles.remove(&ticket);
            !handles.is_empty()
        });
        if self.service_browsers.selected == Some(ticket) {
            let local = self.service_browsers.live.pairs.get(&ticket).map(|pair| pair.local);
            if let Some(local) = local.filter(|&id| self.browser_child(id).is_some()) {
                let axis = self.service_browsers.split_axis;
                self.service_browsers.select(local, axis);
            } else {
                self.service_browsers.selected = None;
                self.service_browsers.restore_focus = true;
            }
        }
    }

    pub(super) fn sync_live_browsers(&mut self, cx: &mut Context<Self>) {
        let orphaned: Vec<_> = self.service_browsers.live.pairs.values().filter_map(|pair| {
            (pair.child_room.is_some() && self.browser_handle(pair.local).is_none()).then_some(pair.local)
        }).collect();
        for local in orphaned {
            self.close_paired_browser_child(local, cx);
        }
        let key = self.browser_session_room();
        let selected = self.selected_browser_ticket();
        let blocked = self.active_overlay.is_some() || self.recovery_review_has_input();
        let browsers = &mut self.service_browsers;
        let mut cancelled = Vec::new();
        browsers.live.opening.retain(|room, opening| {
            opening.select_on_ack &= can_select_opened_remote(opening.source, key.as_ref() == Some(room), selected, blocked);
            if opening.connection.is_current() {
                true
            } else {
                cancelled.push(opening.source);
                false
            }
        });
        browsers
            .live
            .device
            .retain(|_, arm| arm.tab.connection.is_current());
        let active = &browsers.active;
        browsers.live.host.retain(|ticket, _| active.values().any(|handles| handles.contains_key(ticket)));
        for (&remote, pair) in &mut browsers.live.pairs {
            if selected == Some(remote) {
                pair.remote_active = true;
            } else if selected == Some(pair.local) {
                pair.remote_active = false;
            }
        }
        for ticket in cancelled {
            self.refresh_browser_location(Some(ticket), cx);
        }
    }

    fn remote_mode_connection(&self, key: &SessionRoom) -> Option<NativeConnection> {
        let (connection, parent) = self.pin_browser_live(key)?;
        can_use_remote_mode(&parent.transport, parent.pin.as_deref(), &key.1).then_some(connection)
    }

    pub(super) fn paired_remote(&self, local: u64) -> Option<u64> {
        self.service_browsers.live.pairs.iter()
            .find_map(|(&remote, pair)| (pair.local == local).then_some(remote))
    }

    pub(super) fn remote_browser_child_source(&self, remote: u64) -> Option<u64> {
        let pair = self.service_browsers.live.pairs.get(&remote)?;
        pair.child_room.as_ref().map(|_| pair.local)
    }

    pub(crate) fn is_remote_browser_child(&self, ticket: u64) -> bool {
        self.remote_browser_child_source(ticket).is_some()
    }

    pub(super) fn other_browser_child_mode(&self, ticket: u64) -> Option<u64> {
        self.remote_browser_child_source(ticket)
            .or_else(|| self.paired_remote(ticket).filter(|&remote| self.is_remote_browser_child(remote)))
    }

    pub(super) fn active_browser_child_mode(&self, local: u64) -> u64 {
        self.paired_remote(local).filter(|&remote| {
            let pair = &self.service_browsers.live.pairs[&remote];
            pair.child_room.is_some() && self.service_browsers.live.host.contains_key(&remote)
                && (self.service_browsers.selected == Some(remote)
                    || (self.service_browsers.selected != Some(local) && pair.remote_active))
        }).unwrap_or(local)
    }

    pub(super) fn close_paired_browser_child(&mut self, local: u64, cx: &mut Context<Self>) {
        let Some(remote) = self.paired_remote(local) else { return };
        let Some(key) = self.service_browsers.live.pairs[&remote].child_room.clone() else { return };
        self.retire_host_browser(remote, cx);
        // Removing the Host record shuts down the worker on that host. It is not
        // a standalone tab even when the room save has to wait for reconnection.
        if self.service_browsers.sessions.get_mut(&key).is_some_and(|room| room.close(remote)) {
            self.request_browser_session(key, cx);
        }
        self.unpair_closed_browser(remote, cx);
    }

    fn browser_mode_room(&self, ticket: u64) -> Option<SessionRoom> {
        let handle = self.browser_child(ticket)?;
        if let Some(key) = &handle.standalone {
            return Some(key.clone());
        }
        let key = self.browser_session_room()?;
        if self.is_remote_browser_child(ticket) && self.service_browsers.live.pairs[&ticket].child_room.as_ref() != Some(&key) {
            return None;
        }
        Some(key)
    }

    fn remote_mode_ready(&self, key: &SessionRoom, ticket: u64) -> bool {
        !self.service_browsers.live.closing.contains(&ticket)
            && self.acknowledged_remote_tab(key, ticket).is_some_and(|(tab, _)| {
                self.service_browsers.live.host.get(&ticket).is_none_or(|host| {
                    host.control.tab.connection.same_connection(&tab.connection)
                        && host.control.tab.connection.is_current()
                })
            })
    }

    fn remote_mode_retryable(&self, key: &SessionRoom, ticket: u64) -> bool {
        !self.service_browsers.live.opening.contains_key(key)
            && self.service_browsers.sessions.get(key)
                .is_some_and(|room| !room.stale && room.remote_draft(ticket))
    }

    pub(super) fn project_browser_modes(&self, key: &SessionRoom, rows: &mut Vec<(u64, String)>) {
        let Some(connection) = self.remote_mode_connection(key) else { return };
        let live = &self.service_browsers.live;
        let selected = self.selected_browser_ticket();
        for (&remote, pair) in &live.pairs {
            if self.browser_child(pair.local).is_none() {
                continue;
            }
            let pending = live.opening.get(key).is_some_and(|open| {
                open.ticket == remote && open.connection.same_connection(&connection)
            });
            if !pending && !self.remote_mode_ready(key, remote) {
                continue;
            }
            let remote_active = selected == Some(remote) || (selected != Some(pair.local) && pair.remote_active);
            project_browser_pair(rows, pair.local, remote, remote_active);
        }
    }

    fn switch_browser_location(
        &mut self,
        ticket: u64,
        target: &BrowserLocationSwitch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_browser_ticket() != Some(ticket)
            || self.active_overlay.is_some() || self.recovery_review_has_input()
            || !window.is_window_active()
        {
            return;
        }
        match target {
            BrowserLocationSwitch::Local(local) => {
                if self.service_browsers.live.pairs.get(&ticket).is_some_and(|pair| pair.local == *local) {
                    self.show_browser_child(*local, self.browser_split_axis(), window, cx);
                }
            }
            BrowserLocationSwitch::Remote(key, shown) => {
                if self.browser_session_room().as_ref() != Some(key)
                    || !self.remote_mode_connection(key).is_some_and(|pin| shown.same_connection(&pin))
                    || self.browser_mode_room(ticket).as_ref() != Some(key)
                    || self.browser_child(ticket).is_none_or(|h| h.scope.is_some())
                    || self.service_browsers.live.host.contains_key(&ticket)
                {
                    return;
                }
                if let Some(remote) = self.paired_remote(ticket) {
                    if self.remote_mode_ready(key, remote) && self.attach_live_browser(remote, cx) {
                        self.show_browser_child(remote, self.browser_split_axis(), window, cx);
                    } else if self.remote_mode_retryable(key, remote) {
                        self.save_remote_mode(key.clone(), shown.clone(), ticket, remote, cx);
                    }
                } else {
                    self.open_host_browser(key.clone(), shown.clone(), ticket, cx);
                }
            }
        }
    }

    pub(crate) fn browser_location_controls(
        desktop: &WeakEntity<Self>,
        ticket: u64,
        cx: &mut Context<BrowserView>,
    ) -> Option<Div> {
        let (label, switch) = desktop.read_with(cx, |d, _| {
            let local = "Local".to_owned();
            if d.browser_child(ticket).is_none_or(|h| h.scope.is_some()) { return (local, None); }
            let Some(key) = d.browser_mode_room(ticket) else { return (local, None) };
            let live = &d.service_browsers.live;
            if live.host.contains_key(&ticket) {
                let switch = live.pairs.get(&ticket)
                    .filter(|pair| d.browser_child(pair.local).is_some())
                    .map(|pair| (local, Some(BrowserLocationSwitch::Local(pair.local))));
                return (d.saved_host_browser_label(&key), switch);
            }
            let switch = d.remote_mode_connection(&key).map(|connection| {
                let pending = live.opening.get(&key);
                let waiting = pending.is_some_and(|open| open.source == ticket);
                let enabled = !waiting && d.paired_remote(ticket)
                    .is_none_or(|remote| d.remote_mode_ready(&key, remote) || d.remote_mode_retryable(&key, remote));
                let label = if waiting { "Opening Remote…".into() } else { d.saved_host_browser_label(&key) };
                (label, enabled.then(|| BrowserLocationSwitch::Remote(key.clone(), connection)))
            });
            (local, switch)
        }).ok()?;
        let mut controls = div().flex().items_center().gap_1().text_xs()
            .child(div().max_w(rems(10.)).truncate().child(label));
        if let Some((label, target)) = switch {
            let desktop = desktop.clone();
            let enabled = target.is_some();
            controls = controls.child(widgets::action_button_with_style(
                cx, "browser-location-switch", div().max_w(rems(10.)).truncate().child(label), enabled,
                |button| widgets::segmented_choice(button, false, enabled, 0x394354),
                move |_, window, cx| {
                    let Some(target) = target.clone() else { return };
                    let desktop = desktop.clone();
                    // Selecting a browser updates the view that dispatched the click.
                    window.defer(cx, move |window, cx| {
                        let _ = desktop.update(cx, |d, cx| d.switch_browser_location(ticket, &target, window, cx));
                    });
                },
            ));
        }
        Some(controls)
    }

    fn browser_machine_label(&self, key: &SessionRoom) -> String {
        let label = self.machine(&key.0.host_id).map_or(key.0.host_id.as_str(), |m| m.profile.label.as_str());
        let label = sanitize_display_text(label, 24);
        if label.trim().is_empty() { key.0.host_id.clone() } else { label }
    }

    pub(super) fn saved_host_browser_label(&self, key: &SessionRoom) -> String {
        let location = if self.machine(&key.0.host_id)
            .is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. })) { "Host" } else { "Remote" };
        format!("{location} · {}", self.browser_machine_label(key))
    }

    pub(crate) fn remote_browser_annotation_recipient(&self, ticket: u64) -> Result<Recipient, &'static str> {
        const NOT_USER: &str = "Remote annotation requires the selected, attached User-control browser.";
        if self.selected_browser_ticket() != Some(ticket)
            || self.service_browsers.live.closing.contains(&ticket) { return Err(NOT_USER); }
        let key = self.browser_mode_room(ticket).ok_or(NOT_USER)?;
        let (tab, _) = self.acknowledged_remote_tab(&key, ticket).ok_or(NOT_USER)?;
        let host = self.service_browsers.live.host.get(&ticket).ok_or(NOT_USER)?;
        let status = *host.control.status.borrow();
        if status.mode != LiveMode::User || !status.viewable || status.busy || host.pending.is_some()
            || !tab.connection.is_current() || !tab.connection.same_connection(&host.control.tab.connection)
            || tab.tab_id != host.control.tab.tab_id || tab.room_id != host.control.tab.room_id { return Err(NOT_USER); }
        if !self.bridge.client(&key.0.host_id).is_some_and(|client| client.supports_feature(FEATURE_BROWSER_LIVE_ANNOTATION_V1)) {
            return Err("Update the Remote DDG host to annotate on this browser.");
        }
        let LiveGrant { run, agent } = self.browser_live_recipient(ticket)
            .ok_or("Remote annotation needs the selected browser’s running foreground agent.")?;
        Ok(Recipient { binding: RecipientBinding::Remote(tab), runtime: self.bridge.cloud_runtime(), run, agent })
    }

    fn live_grant(&self) -> Option<LiveGrant> {
        let tab = self.room()?.focused_tab()?;
        let agent = annotation::agent_for(tab, tab.activity.as_ref())?;
        (tab.run_generation != 0).then(|| LiveGrant {
            run: (tab.id.clone(), tab.run_generation),
            agent,
        })
    }

    fn browser_live_grant(&self, ticket: u64) -> Option<LiveGrant> {
        if self.is_remote_browser_child(ticket)
            && (self.service_browsers.terminal_focused || self.active_overlay.is_some() || self.recovery_review_has_input())
        {
            return None;
        }
        self.browser_live_recipient(ticket)
    }

    fn browser_live_recipient(&self, ticket: u64) -> Option<LiveGrant> {
        if self.is_remote_browser_child(ticket) {
            if self.selected_browser_ticket() != Some(ticket) {
                return None;
            }
            let key = self.browser_mode_room(ticket)?;
            let (saved, _) = self.acknowledged_remote_tab(&key, ticket)?;
            let host = self.service_browsers.live.host.get(&ticket)?;
            let (machine, tab) = self.service_browser_parent()?;
            if tab.plugin_owned || self.browser_child(ticket)?.parent != BrowserParent::from_tab(machine, tab)
                || !saved.connection.same_connection(&host.control.tab.connection)
                || saved.tab_id != host.control.tab.tab_id || saved.room_id != host.control.tab.room_id
            {
                return None;
            }
        } else if self.saved_browser(ticket).is_some_and(is_split_host_record) {
            return None;
        }
        self.live_grant()
    }

    fn host_browser_action(
        &mut self,
        ticket: u64,
        action: HostAction,
        approved: Option<LiveGrant>,
        cx: &mut Context<Self>,
    ) {
        let split = self.is_remote_browser_child(ticket);
        let grant = approved.filter(|approved| self.browser_live_grant(ticket).as_ref() == Some(approved));
        let Some(host) = self.service_browsers.live.host.get_mut(&ticket) else {
            return;
        };
        let status = *host.control.status.borrow();
        if status.busy || host.pending.is_some() || !host.control.tab.connection.is_current() {
            return;
        }
        let op = match action {
            HostAction::User => BrowserLiveOp::User,
            HostAction::Private => BrowserLiveOp::Private,
            HostAction::Agent if status.mode == LiveMode::User && (!split || status.viewable) => {
                let Some(LiveGrant { run: (session_id, run_generation), .. }) = grant else {
                    return;
                };
                BrowserLiveOp::Agent {
                    session_id,
                    run_generation,
                }
            }
            HostAction::Arm if !split && status.mode == LiveMode::User && status.viewable => {
                let Some(LiveGrant { run: (session_id, run_generation), .. }) = grant else {
                    return;
                };
                BrowserLiveOp::Arm {
                    session_id,
                    run_generation,
                    this_device: false,
                    resume_url: None,
                }
            }
            HostAction::Disarm => BrowserLiveOp::Disarm,
            HostAction::Detach => BrowserLiveOp::Detach,
            HostAction::Close => BrowserLiveOp::Close,
            _ => return,
        };
        if let Some(sequence) = host.control.submit(op) {
            host.pending = Some((sequence, action));
            if let Some(view) = self
                .browser_handle(ticket)
                .map(|handle| handle.view.clone())
            {
                view.update(cx, |view, cx| view.set_host_viewable(false, cx));
            }
            cx.notify();
        }
    }

    pub(super) fn close_live_browser(&mut self, ticket: u64, cx: &mut Context<Self>) -> bool {
        if !self
            .saved_browser(ticket)
            .is_some_and(|tab| tab.location == Location::Host)
        {
            return false;
        }
        if self.service_browsers.live.host.contains_key(&ticket) {
            self.host_browser_action(ticket, HostAction::Close, None, cx);
            return true;
        }
        let Some(key) = self.browser_session_room() else {
            return true;
        };
        let Some((tab, _, _)) = self.acknowledged_live_tab(&key, ticket) else {
            // A draft absent from the last acknowledged snapshot has never started a worker.
            let room = &self.service_browsers.sessions[&key];
            let tab = self.saved_browser(ticket).unwrap();
            if !room.saved.iter().any(|saved| saved.id == tab.id) {
                self.close_browser_session(ticket, cx);
            } else {
                self.notice = Some("Connect to the pinned Host to close this browser.".into());
            }
            return true;
        };
        if !self.service_browsers.live.closing.insert(ticket) {
            return true;
        }
        let task = self
            .bridge
            .cloud_runtime()
            .spawn(async move { tab.call(BrowserLiveOp::Close).await });
        cx.spawn(async move |desktop, cx| {
            let done = matches!(task.await, Ok(Ok(reply)) if matches!(reply.mode, BrowserLiveMode::Detached));
            let _ = desktop.update(cx, |d, cx| {
                d.service_browsers.live.closing.remove(&ticket);
                if done { d.close_browser_session(ticket, cx); }
                else { d.notice = Some("Host browser close was not acknowledged.".into()); }
                cx.notify();
            });
        }).detach();
        true
    }

    fn this_device_consent(&self, ticket: u64, cx: &App) -> Option<DeviceConsent> {
        let key = self.browser_session_room()?;
        let (_, _, Location::ThisDevice) = self.acknowledged_live_tab(&key, ticket)? else {
            return None;
        };
        let session = self.service_browsers.sessions.get(&key)?;
        if session.pending.is_some() {
            return None;
        }
        let url = self
            .saved_browser(ticket)
            .and_then(|tab| tab.history.get(tab.index))?;
        if url.contains(['?', '#', '%'])
            || session::session_url(url).as_ref() != Some(url)
            || !self
                .browser_handle(ticket)?
                .view
                .read(cx)
                .saved_current_is_displayed(url)
        {
            return None;
        }
        Some(DeviceConsent {
            room: key,
            ticket,
            revision: session.revision?,
            url: url.clone(),
            grant: self.live_grant()?,
        })
    }

    fn arm_device(&mut self, consent: DeviceConsent, cx: &mut Context<Self>) {
        self.service_browsers.live.confirm = None;
        if self.this_device_consent(consent.ticket, cx).as_ref() != Some(&consent)
            || self
                .service_browsers
                .live
                .device
                .contains_key(&consent.room)
        {
            self.notice = Some("The current page or agent changed. Review it and re-arm.".into());
            return;
        }
        let Some((tab, _, _)) = self.acknowledged_live_tab(&consent.room, consent.ticket) else {
            return;
        };
        let (session_id, run_generation) = consent.grant.run.clone();
        let op = BrowserLiveOp::Arm {
            session_id,
            run_generation,
            this_device: true,
            resume_url: Some(consent.url.clone()),
        };
        let live = &mut self.service_browsers.live;
        live.next_attempt += 1;
        let attempt = live.next_attempt;
        let pin = tab.connection.clone();
        live.device.insert(
            consent.room.clone(),
            DeviceArm {
                consent: consent.clone(),
                tab: tab.clone(),
                attempt,
                phase: DevicePhase::Arming(None),
            },
        );
        let task = self
            .bridge
            .cloud_runtime()
            .spawn(async move { tab.call(op).await });
        cx.spawn(async move |desktop, cx| {
            let outcome = task.await;
            let _ = desktop.update(cx, |d, cx| {
                let arms = &mut d.service_browsers.live.device;
                let Some(arm) = arms.get_mut(&consent.room).filter(|arm| arm.is_attempt(attempt, &pin)) else { return; };
                let DevicePhase::Arming(revoke) = arm.phase else { return; };
                match outcome {
                    Ok(Ok(reply)) if matches!(reply.mode, BrowserLiveMode::Armed) => arm.phase = DevicePhase::Armed,
                    Ok(Err(error)) if matches!(error.data.kind, ddg_agents_proto::rpc::ErrorKind::Conflict | ddg_agents_proto::rpc::ErrorKind::InvalidParams | ddg_agents_proto::rpc::ErrorKind::PermissionDenied) => {
                        arms.remove(&consent.room);
                        d.notice = Some("Host rejected handoff. Review the saved public URL and active agent before re-arming.".into());
                        cx.notify();
                        return;
                    }
                    _ => {
                        arm.phase = DevicePhase::Uncertain;
                        d.notice = Some("Handoff was not acknowledged and may be armed. Disarm before disconnecting.".into());
                    }
                }
                if let Some(detach) = revoke { d.disarm_device(consent.room, detach, cx); }
                cx.notify();
            });
        }).detach();
    }

    fn disarm_device(&mut self, key: SessionRoom, detach: bool, cx: &mut Context<Self>) {
        let Some(arm) = self.service_browsers.live.device.get_mut(&key) else {
            return;
        };
        if !arm.phase.begin_revoke(detach) {
            return;
        }
        let attempt = arm.attempt;
        let tab = arm.tab.clone();
        let pin = tab.connection.clone();
        let op = if detach {
            BrowserLiveOp::Detach
        } else {
            BrowserLiveOp::Disarm
        };
        let task = self
            .bridge
            .cloud_runtime()
            .spawn(async move { tab.call(op).await });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                let arms = &mut d.service_browsers.live.device;
                let Some(arm) = arms.get_mut(&key).filter(|arm| arm.is_attempt(attempt, &pin)) else { return; };
                if matches!(result, Ok(Ok(reply)) if matches!(reply.mode, BrowserLiveMode::Detached)) {
                    arms.remove(&key);
                } else {
                    arm.phase = DevicePhase::Uncertain;
                    d.notice = Some("Could not confirm handoff is disarmed; retry before disconnecting.".into());
                }
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn live_browser_revision_changed(
        &mut self,
        key: &SessionRoom,
        cx: &mut Context<Self>,
    ) {
        let live = &mut self.service_browsers.live;
        if live
            .confirm
            .as_ref()
            .is_some_and(|confirm| &confirm.room == key)
        {
            live.confirm = None;
        }
        // A save disarms previous grants, but a concurrent Arm might have landed after it.
        if live.device.contains_key(key) {
            self.disarm_device(key.clone(), false, cx);
            self.notice = Some(
                "Browser tabs changed. Review the saved page and re-arm handoff if needed.".into(),
            );
        }
    }

    pub(crate) fn live_browser_location_changed(
        &mut self,
        ticket: u64,
        url: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let live = &mut self.service_browsers.live;
        if live
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.ticket == ticket && Some(confirm.url.as_str()) != url)
        {
            live.confirm = None;
            cx.notify();
        }
        if let Some(key) = live.device.iter().find_map(|(key, arm)| {
            (arm.consent.ticket == ticket && Some(arm.consent.url.as_str()) != url)
                .then(|| key.clone())
        }) {
            self.disarm_device(key, false, cx);
            self.notice =
                Some("Page changed. Review the saved URL and re-arm handoff if needed.".into());
        }
    }

    pub(super) fn live_browser_toolbar(&self, ticket: u64, cx: &mut Context<Self>) -> Option<Div> {
        let toolbar = div()
            .flex_none()
            .px_2()
            .py_1()
            .text_xs()
            .text_color(rgb(0xdbe5f6))
            .bg(rgb(0x252b35));
        if let Some(host) = self.service_browsers.live.host.get(&ticket) {
            let status = *host.control.status.borrow();
            let working = status.busy || host.pending.is_some();
            let label = if working {
                "Host · Working…"
            } else {
                match status.mode {
                    LiveMode::Detached => "Host · Detached",
                    LiveMode::User => "Host · User control",
                    LiveMode::Private => "Host · Private login",
                    LiveMode::Agent => "Host · Agent control",
                    LiveMode::Armed => "Host · Agent handoff armed on disconnect",
                }
            };
            let mut bar = toolbar
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(label);
            if working {
                return Some(bar);
            }
            let split = self.is_remote_browser_child(ticket);
            let grant = self.browser_live_grant(ticket);
            let button = |cx: &mut Context<Self>, id, label: String, action| {
                let approved = grant.clone();
                let shown = host.control.tab.connection.clone();
                widgets::action_button(cx, id, label, move |d, window, cx| {
                    if matches!(action, HostAction::Agent | HostAction::Arm) &&
                        (!window.is_window_active() || !d.service_browsers.live.host.get(&ticket)
                            .is_some_and(|host| host.control.tab.connection.same_connection(&shown)))
                    {
                        return;
                    }
                    d.host_browser_action(ticket, action, approved.clone(), cx)
                })
            };
            if status.mode != LiveMode::User || !status.viewable {
                bar = bar.child(button(
                    cx,
                    "host-browser-user",
                    "Take user control".into(),
                    HostAction::User,
                ));
            }
            if status.mode != LiveMode::Private || !status.viewable {
                bar = bar.child(button(
                    cx,
                    "host-browser-private",
                    "Private login".into(),
                    HostAction::Private,
                ));
            }
            if status.mode == LiveMode::User && (!split || status.viewable)
                && let Some(LiveGrant { run: (id, generation), .. }) = &grant
            {
                bar = bar
                    .child(button(
                        cx,
                        "host-browser-agent",
                        format!("Give control to {id} / run {generation}"),
                        HostAction::Agent,
                    ))
                    .when(!split, |bar| bar.child(button(
                        cx,
                        "host-browser-arm",
                        format!("On disconnect, give control to {id} / run {generation}"),
                        HostAction::Arm,
                    )));
            }
            if status.mode == LiveMode::Armed {
                bar = bar.child(button(
                    cx,
                    "host-browser-disarm",
                    "Disarm handoff".into(),
                    HostAction::Disarm,
                ));
            }
            return Some(bar.child(button(
                cx,
                "host-browser-detach",
                "Detach (keep running)".into(),
                HostAction::Detach,
            )));
        }
        let key = self.browser_session_room()?;
        if let Some(arm) = self.service_browsers.live.device.get(&key) {
            if arm.consent.ticket != ticket {
                return None;
            }
            let label = match arm.phase {
                DevicePhase::Arming(Some(_)) => "Disarm queued…",
                DevicePhase::Arming(None) => "Arming handoff…",
                DevicePhase::Armed => "Host handoff armed on disconnect",
                DevicePhase::Disarming => "Disarming handoff…",
                DevicePhase::Uncertain => "Handoff not confirmed; disarm before disconnecting",
            };
            return Some(toolbar.flex().gap_2().items_center().child(label).when(
                !matches!(
                    arm.phase,
                    DevicePhase::Disarming | DevicePhase::Arming(Some(_))
                ),
                |bar| {
                    let detach_key = key.clone();
                    bar.child(widgets::action_button(
                        cx,
                        "device-browser-disarm",
                        "Disarm",
                        move |d, _, cx| d.disarm_device(key.clone(), false, cx),
                    ))
                    .child(widgets::action_button(
                        cx,
                        "device-browser-detach",
                        "Detach handoff",
                        move |d, _, cx| d.disarm_device(detach_key.clone(), true, cx),
                    ))
                },
            ));
        }
        let consent = self.this_device_consent(ticket, cx)?;
        if self.service_browsers.live.confirm.as_ref() == Some(&consent) {
            return Some(toolbar.flex().flex_wrap().gap_2().items_center()
                .child(format!("On disconnect, the Host may reopen exactly {} and give control to {} / run {}. Login state and input are not copied.", consent.url, consent.grant.run.0, consent.grant.run.1))
                .child(widgets::action_button(cx, "device-browser-confirm", "Approve this exact URL", move |d, _, cx| d.arm_device(consent.clone(), cx)))
                .child(widgets::action_button(cx, "device-browser-cancel", "Cancel", |d, _, _| { d.service_browsers.live.confirm = None; })));
        }
        Some(toolbar.child(widgets::action_button(
            cx,
            "device-browser-arm",
            "Review Host handoff on disconnect…",
            move |d, _, _| {
                d.service_browsers.live.confirm = Some(consent.clone());
            },
        )))
    }
}

fn can_use_remote_mode(transport: &HostTransport, pin: Option<&str>, host_id: &str) -> bool {
    matches!(transport, HostTransport::CloudMesh { .. }) && pin == Some(host_id)
}

fn new_remote_tab(split: bool) -> Option<BrowserTab> {
    let mut tab = session::new_tab(Some(if split { SPLIT_HOST_PROFILE } else { "host" }))?;
    tab.location = Location::Host;
    Some(tab)
}

fn project_browser_pair(rows: &mut Vec<(u64, String)>, local: u64, remote: u64, remote_active: bool) {
    let Some(remote_index) = rows.iter().position(|(ticket, _)| *ticket == remote) else { return };
    let Some(local_index) = rows.iter().position(|(ticket, _)| *ticket == local) else { return };
    if remote_active {
        // Use the same strip position in either mode, including temporary Local tabs.
        rows[local_index] = rows[remote_index].clone();
    }
    rows.remove(remote_index);
}

impl ServiceBrowsers {
    fn unpair_browser(&mut self, ticket: u64) {
        self.live.pairs.retain(|remote, pair| *remote != ticket && pair.local != ticket);
        self.live.opening.retain(|_, opening| {
            if opening.source == ticket {
                opening.select_on_ack = false;
            }
            opening.ticket != ticket
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_mode_requires_a_non_local_machine_and_matching_identity_pin() {
        let local = HostTransport::Local { sock_path: None };
        let cloud = HostTransport::CloudMesh {
            cloud_origin: "https://cloud.test".into(), organization_id: "org".into(), machine_id: "machine".into(),
        };
        assert!(!can_use_remote_mode(&local, Some("host"), "host"));
            assert!(!can_use_remote_mode(&cloud, None, "host"));
            assert!(!can_use_remote_mode(&cloud, Some("replacement"), "host"));
            assert!(can_use_remote_mode(&cloud, Some("host"), "host"));
    }

    #[test]
    fn remote_mode_does_not_copy_the_local_record() {
        let mut local = session::new_tab(Some("personal")).unwrap();
        local.history.push("https://local.test/draft".into());
        for split in [false, true] {
            let remote = new_remote_tab(split).unwrap();
            assert_ne!(remote.id, local.id);
            assert_ne!(remote.profile, local.profile);
            assert_eq!(remote.location, Location::Host);
            assert_eq!(is_split_host_record(&remote), split);
            assert!(remote.history.is_empty());
            assert_eq!(remote.index, 0);
        }
        assert_eq!(local.history, ["https://local.test/draft"]);
    }

    #[gpui::test]
    fn remote_child_record_is_removed_on_parent_restart_without_restoring_or_touching_standalone(cx: &mut TestAppContext) {
        let (view, cx) = crate::tests::headless::desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.machines[0].profile.transport = HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
            d.machines[0].profile.expected_host_id = Some("local".into());
            d.service_browsers.launches = Some(Vec::new());
            d.open_split_browser(SplitAxis::Vertical, window, cx);
            let local = d.selected_browser_ticket().unwrap();
            let key = d.browser_session_room().unwrap();
            let split = 42;
            let standalone = 43;
            let split_record = new_remote_tab(true).unwrap();
            let standalone_record = new_remote_tab(false).unwrap();
            let room = d.service_browsers.sessions.entry(key.clone()).or_default();
            room.tabs = vec![(Some(split), split_record.clone()), (Some(standalone), standalone_record.clone())];
            room.saved = vec![split_record.clone(), standalone_record.clone()];
            d.service_browsers.live.pairs.insert(split, BrowserPair { local, remote_active: false, child_room: Some(key.clone()) });
            assert!(!d.room_browser_available(split));
            assert_eq!(d.saved_browser_rows()[0].0, standalone);
            assert!(d.browser_live_grant(split).is_none(), "a saved pair is not a live grant");

            d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation += 1;
            d.prune_service_browsers();
            d.sync_live_browsers(cx);
            assert!(d.browser_handle(local).is_none());
            assert_eq!(d.service_browsers.sessions[&key].tabs, [(Some(standalone), standalone_record)]);
            assert!(d.paired_remote(local).is_none());

            // A record from a previous app instance is visible for explicit
            // cleanup, but can never remount under the currently focused agent.
            d.service_browsers.sessions.get_mut(&key).unwrap().tabs.push((Some(split), split_record));
            assert!(d.room_browser_available(split));
            assert!(d.saved_browser_rows().iter().any(|(id, label)| *id == split && label.starts_with("Unlinked Remote")));
            d.select_saved_browser(split, window, cx);
            assert!(d.browser_handle(split).is_none());
            assert!(d.browser_live_grant(split).is_none());
            assert!(d.notice.as_deref().is_some_and(|notice| notice.contains("Use × to close")));
        }));
    }

    #[test]
    fn remote_open_ack_only_selects_from_its_initiating_local_context() {
        assert!(can_select_opened_remote(3, true, Some(3), false));
        assert!(!can_select_opened_remote(3, false, Some(3), false));
        assert!(!can_select_opened_remote(3, true, Some(4), false));
        assert!(!can_select_opened_remote(3, true, None, false));
        assert!(!can_select_opened_remote(3, true, Some(3), true));
    }

    #[test]
    fn dropping_either_side_removes_only_its_pair() {
        let mut browsers = ServiceBrowsers::default();
        for (remote, local) in [(2, 1), (4, 3), (6, 5)] {
            browsers.live.pairs.insert(remote, BrowserPair { local, remote_active: false, child_room: None });
        }
        browsers.unpair_browser(2);
        browsers.unpair_browser(3);
        assert_eq!(browsers.live.pairs.keys().copied().collect::<Vec<_>>(), [6]);
    }

    #[test]
    fn reachable_mode_pair_uses_the_local_strip_position_without_consuming_other_rows() {
        let all = vec![(1, "first".into()), (2, "remote".into()), (3, "other".into()), (4, "local".into())];
        let mut rows = all.clone();
        project_browser_pair(&mut rows, 4, 2, true);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 3, 2]);
        let mut rows = all.clone();
        project_browser_pair(&mut rows, 4, 2, false);
        assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 3, 4]);
        let mut rows = all.clone();
        project_browser_pair(&mut rows, 5, 2, false);
        assert_eq!(rows, all, "a missing Local row must not hide Remote");
    }
    use ::core::prelude::v1::test;

    #[test]
    fn browser_device_revocation_waits_for_arm_and_allows_uncertain_retry() {
        let mut phase = DevicePhase::Arming(None);
        assert!(!phase.begin_revoke(false));
        assert!(!phase.begin_revoke(true));
        assert!(!phase.begin_revoke(false));
        assert!(matches!(phase, DevicePhase::Arming(Some(true))));
        phase = DevicePhase::Uncertain;
        assert!(phase.begin_revoke(true));
        assert!(!phase.begin_revoke(false));
    }
}
