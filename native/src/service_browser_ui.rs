use super::*;
use super::browser_view::BrowserView;
use ddg_agents_transport::{
    mesh::Scope,
    quic_service::{self, Service, ServiceTarget},
    service_bridge::{BrowserControl, browser_control, run_bundled_browser, validate_services},
};
use tokio::sync::oneshot;

mod annotation;
mod control;
mod live;
pub(crate) mod session;

type ParentRun = (TabId, u64);
const MAX_BROWSER_CHILDREN_PER_PARENT: usize = 12;

#[derive(Clone, Copy)]
enum ParentBrowserMode {
    DefaultSplit,
    NewLocalSplit,
    Cli,
}

impl ParentBrowserMode {
    fn allows_cef(self, legacy_allows_cef: bool) -> bool {
        match self {
            Self::DefaultSplit | Self::NewLocalSplit => true,
            Self::Cli => legacy_allows_cef,
        }
    }

    fn allows_pointer(self, local_child: bool, pinned_cli: bool) -> bool {
        local_child && match self {
            Self::DefaultSplit | Self::NewLocalSplit => false,
            Self::Cli => pinned_cli,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum BrowserShortcut {
    New,
    Close,
    Select(TabAction),
}

impl BrowserShortcut {
    pub(super) fn allows_repeat(self) -> bool {
        matches!(self, Self::Select(_))
    }
}

pub(super) fn browser_shortcut_for(key: &str, modifiers: Modifiers, modal: bool) -> Option<BrowserShortcut> {
    if modal && modal_dismiss_key(key, modifiers) {
        return Some(BrowserShortcut::Close);
    }
    if modifiers == (Modifiers { platform: true, ..Modifiers::none() }) {
        match key {
            "t" => return Some(BrowserShortcut::New),
            "w" => return Some(BrowserShortcut::Close),
            _ => {}
        }
    }
    match tab_action(key, modifiers, cfg!(target_os = "macos"))? {
        action @ (TabAction::Previous | TabAction::Next | TabAction::Number(_)) => Some(BrowserShortcut::Select(action)),
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BrowserParent {
    host: String,
    run: ParentRun,
    transport: HostTransport,
    pin: Option<String>,
}

impl BrowserParent {
    fn from_tab(machine: &MachineView, tab: &TabView) -> Self {
        Self {
            host: machine.profile.id.clone(),
            run: (tab.id.clone(), tab.run_generation),
            transport: machine.profile.transport.clone(),
            pin: machine.profile.expected_host_id.clone(),
        }
    }

    fn matches_machine(&self, machine: &MachineView) -> bool {
        self.host == machine.profile.id && self.transport == machine.profile.transport
            && self.pin == machine.profile.expected_host_id
    }

    fn cloud(&self) -> bool {
        matches!(self.transport, HostTransport::CloudMesh { .. })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct BrowserActionParent {
    parent: BrowserParent,
    connection: (String, u64),
}

impl BrowserActionParent {
    pub(super) fn capture(machine: &MachineView, tab: &TabView) -> Option<Self> {
        let ConnectionState::Connected { host_id, conn_id, .. } = &machine.conn_state else { return None };
        Some(Self { parent: BrowserParent::from_tab(machine, tab), connection: (host_id.clone(), *conn_id) })
    }
}

struct ServiceBridgeHandle {
    parent: BrowserParent,
    cli: Option<control::BrowserIdentity>,
    title: String,
    top_tab: bool,
    standalone: Option<session::SessionRoom>,
    scope: Option<Scope>,
    control: BrowserControl,
    view: Entity<BrowserView>,
    pointer_connection: Option<(String, u64)>,
    annotation_connection: Option<ddg_agents_transport::NativeConnection>,
    revoke_focus: HashMap<String, FocusHandle>,
    // Dropping the only sender cancels even an in-flight startup or approval.
    _stop: oneshot::Sender<()>,
}

impl ServiceBridgeHandle {
    fn start(
        parent: BrowserParent,
        remote: Option<(Scope, ServiceTarget)>,
        services: Vec<Service>,
        desktop: &mut Desktop,
        ticket: u64,
        cli: Option<control::BrowserIdentity>,
        url: Option<String>,
        mode: ParentBrowserMode,
        standalone: Option<(session::SessionRoom, Result<browser_settings::Launch, String>, Option<ddg_agents_proto::host::browser_tabs::BrowserTab>)>,
        cx: &mut Context<Desktop>,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let (control, commands) = browser_control();
        let (scope, target) = match remote {
            Some((scope, target)) => (Some(scope), Some(target)),
            None => (None, None),
        };
        let room_scope = standalone.as_ref().map(|(key, _, _)| key.clone());
        let local_transport = matches!(parent.transport, HostTransport::Local { .. });
        let renderer_parent = (standalone.is_none() && scope.is_none()
            && (local_transport || !matches!(mode, ParentBrowserMode::Cli)))
            .then(|| running_parent(&desktop.machines, &parent)).flatten();
        let local_parent = renderer_parent.filter(|_| local_transport);
        let local_connection = local_parent.and_then(|(machine, tab)| {
            if tab.plugin_owned { return None; }
            let ConnectionState::Connected { host_id, conn_id, .. } = &machine.conn_state else { return None; };
            Some((host_id, *conn_id))
        });
        let tools_parent = if let Some(key) = room_scope.as_ref() {
            desktop.standalone_tools_parent(key)
        } else if matches!(mode, ParentBrowserMode::DefaultSplit | ParentBrowserMode::NewLocalSplit) {
            local_parent.filter(|(_, tab)| !tab.plugin_owned)
                .and_then(|(machine, tab)| BrowserActionParent::capture(machine, tab))
        } else {
            None
        };
        let panel = cx.weak_entity();
        let view = cx.new(|cx| {
            let mut view = BrowserView::new(control.clone(), cx).with_panel(panel, ticket);
            view.tools_parent = tools_parent.clone();
            if let Some((_, launch, tab)) = standalone {
                view.configure_browser_profile(launch, true, tab);
            } else if let Some((machine, tab)) = renderer_parent {
                let room = machine.rooms.iter().find(|room| room.tabs.iter().any(|t| std::ptr::eq(t, tab)));
                let legacy_cef = !(local_connection.is_some() && tab.runtime_agent().is_some())
                    && tab.agent_profile.is_none() && !tab.plugin_owned;
                view.configure_browser_profile(
                    browser_settings::launch(room.map(|r| r.id.as_str())), mode.allows_cef(legacy_cef), None,
                );
            }
            if let Some(url) = url {
                view.set_initial_url(url, cx);
            }
            view
        });
        if let Some(pin) = &tools_parent {
            let cooldown = desktop.service_browsers.pointer_cooldown(&pin.connection.0, &pin.parent.run);
            let active = desktop.service_browsers.tools_run(pin);
            view.update(cx, |view, _| {
                view.set_local_agent_cooldown(cooldown);
                view.tools_run = Some(active);
            });
        }
        if view.read(cx).uses_cef() || view.read(cx).needs_profile() {
            #[cfg(all(target_os = "macos", debug_assertions))]
            view.update(cx, |view, _| view.prepare_cef_tools(commands, desktop.bridge.cloud_runtime()));
            return Self {
                parent, cli, scope, control, view, pointer_connection: None, annotation_connection: None,
                title: String::new(), top_tab: room_scope.is_some(), standalone: room_scope,
                revoke_focus: HashMap::new(),
                _stop: stop,
            };
        }
        // This pin is only for explicit annotation delivery; it never enters the pointer bridge.
        let annotation_connection = local_connection.and_then(|(host_id, conn_id)| {
            desktop.bridge.client(&parent.host)?.pin_native_connection(host_id, conn_id)
        });
        let connection = mode.allows_pointer(local_parent.is_some(), cli.is_some())
            .then(|| connected_agent_parent(&desktop.machines, &parent)).flatten();
        let parent_binding = connection.and_then(|(host_id, conn_id)| {
            if let Some(identity) = &cli {
                return identity.connection.bind_browser_parent(parent.run.0.clone(), parent.run.1);
            }
            desktop.bridge.client(&parent.host)?.bind_browser_parent(
                host_id, conn_id, parent.run.0.clone(), parent.run.1,
            )
        });
        let pointer_connection = connection.filter(|_| parent_binding.is_some())
            .map(|(host_id, conn_id)| (host_id.to_owned(), conn_id));
        let runtime = desktop.bridge.cloud_runtime();
        let cooldown = pointer_connection.as_ref().map(|(host_id, _)| desktop.service_browsers.pointer_cooldown(host_id, &parent.run));
        if let Some((binding, cooldown)) = parent_binding.clone().zip(cooldown) {
            view.update(cx, |view, _| view.bind_agent_pointer(binding, runtime.clone(), cooldown));
        }
        // Relay validated pointer replies for the exact local parent, but don't grant
        // the fallback renderer any pointer authority until the toolbar opt-in.
        let parent_binding = parent_binding.or_else(|| {
            let pin = tools_parent?;
            desktop.bridge.client(&pin.parent.host)?.bind_browser_parent(
                &pin.connection.0, pin.connection.1, pin.parent.run.0, pin.parent.run.1,
            )
        });
        let (done, finished) = std::sync::mpsc::channel();
        desktop.service_browsers.finished.insert(ticket, finished);
        let task = runtime.spawn(async move {
            let _done = done;
            run_bundled_browser(target, services, stopped, commands, parent_binding).await
        });
        if scope.is_some() {
            let mut state = control.state.clone();
            let run = parent.run.clone();
            cx.spawn(async move |desktop, cx| {
                while state.changed().await.is_ok() {
                    let ids: Vec<_> = state
                        .borrow_and_update()
                        .grants
                        .iter()
                        .map(|grant| grant.service.service_id.clone())
                        .collect();
                    if !matches!(
                        desktop.update(cx, |d, cx| {
                            let Some(handle) = d
                                .service_browsers
                                .active
                                .get_mut(&run)
                                .and_then(|handles| handles.get_mut(&ticket))
                            else {
                                return false;
                            };
                            for id in ids {
                                handle
                                    .revoke_focus
                                    .entry(id)
                                    .or_insert_with(|| cx.focus_handle().tab_stop(true));
                            }
                            cx.notify();
                            true
                        }),
                        Ok(true)
                    ) {
                        break;
                    }
                }
            })
            .detach();
        }
        let run = parent.run.clone();
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                d.service_browsers.finished.remove(&ticket);
                let Some(handles) = d.service_browsers.active.get_mut(&run) else {
                    return;
                };
                let Some(handle) = handles.get(&ticket) else { return; };
                let error = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(error) => Some(error.to_string()),
                };
                handle.view.update(cx, |view, cx| {
                    view.set_visible(false, false, cx);
                    view.disconnect_agent_pointer(cx);
                });
                handles.remove(&ticket);
                if d.service_browsers.selected == Some(ticket) {
                    d.service_browsers.selected = None;
                    d.service_browsers.restore_focus = true;
                }
                if handles.is_empty() {
                    d.service_browsers.active.remove(&run);
                }
                d.agent_ui.invalidate();
                if let Some(error) = error {
                    d.notice = Some(format!(
                        "Could not run Browser: {}",
                        sanitize_display_text(&error, 240)
                    ));
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            parent,
            cli,
            title: String::new(),
            top_tab: room_scope.is_some(),
            standalone: room_scope,
            scope,
            control,
            view,
            pointer_connection,
            annotation_connection,
            revoke_focus: HashMap::new(),
            _stop: stop,
        }
    }

    fn start_standalone(
        parent: BrowserParent, desktop: &mut Desktop, ticket: u64, key: session::SessionRoom,
        launch: Result<browser_settings::Launch, String>,
        tab: Option<ddg_agents_proto::host::browser_tabs::BrowserTab>, cx: &mut Context<Desktop>,
    ) -> Self {
        #[cfg(test)]
        if let Some(launches) = &mut desktop.service_browsers.launches {
            let (stop, stopped) = oneshot::channel();
            launches.push((false, vec![], stopped));
            let (control, _) = browser_control();
            let tools_parent = desktop.standalone_tools_parent(&key);
            let panel = cx.weak_entity();
            let view = cx.new(|cx| {
                let mut view = BrowserView::new(control.clone(), cx).with_panel(panel, ticket);
                view.tools_parent = tools_parent;
                view.configure_browser_profile(launch, false, tab);
                view
            });
            return Self {
                parent, cli: None, scope: None, control, view, pointer_connection: None, annotation_connection: None,
                title: String::new(), top_tab: true, standalone: Some(key),
                revoke_focus: HashMap::new(), _stop: stop,
            };
        }
        Self::start(parent, None, vec![], desktop, ticket, None, None, ParentBrowserMode::DefaultSplit, Some((key, launch, tab)), cx)
    }
}

#[derive(Default)]
pub(super) struct ServiceBrowsers {
    ticket: u64,
    selected: Option<u64>,
    focus_child: bool,
    split_axis: Option<SplitAxis>,
    pub(super) divider_drag: Option<(SplitAxis, f32)>,
    pub(super) terminal_ratio: Option<f32>,
    terminal_focused: bool,
    active: HashMap<ParentRun, HashMap<u64, ServiceBridgeHandle>>,
    sessions: HashMap<session::SessionRoom, session::BrowserSession>,
    live: live::LiveBrowsers,
    pointer_cooldowns: HashMap<(String, ParentRun), Rc<Cell<Option<Instant>>>>,
    tool_runs: HashMap<(String, ParentRun), std::rc::Weak<Cell<bool>>>,
    finished: HashMap<u64, std::sync::mpsc::Receiver<()>>,
    pub(super) restore_focus: bool,
    #[cfg(all(target_os = "macos", debug_assertions))]
    cef_exit: Option<BrowserExit>,
    #[cfg(test)]
    launches: Option<Vec<(bool, Vec<Service>, oneshot::Receiver<()>)>>,
}

impl ServiceBrowsers {
    fn tools_run(&mut self, pin: &BrowserActionParent) -> Rc<Cell<bool>> {
        self.tool_runs.retain(|_, active| active.strong_count() != 0);
        let run = self.tool_runs.entry((pin.parent.host.clone(), pin.parent.run.clone())).or_default();
        if let Some(active) = run.upgrade() { return active; }
        let active = Rc::new(Cell::new(true));
        *run = Rc::downgrade(&active);
        active
    }

    fn pointer_cooldown(&mut self, host_id: &str, run: &ParentRun) -> Rc<Cell<Option<Instant>>> {
        let now = Instant::now();
        self.pointer_cooldowns.retain(|_, until| Rc::strong_count(until) > 1 || until.get().is_some_and(|until| until > now));
        self.pointer_cooldowns.entry((host_id.to_owned(), run.clone())).or_default().clone()
    }

    fn select(&mut self, ticket: u64, axis: Option<SplitAxis>) {
        self.selected = Some(ticket);
        self.divider_drag = None;
        self.split_axis = axis;
        self.terminal_focused = false;
        self.focus_child = true;
    }
}

#[cfg(all(target_os = "macos", debug_assertions))]
#[derive(Clone, Copy)]
enum BrowserExit {
    Close(AnyWindowHandle),
    Quit,
}

pub(super) struct ServiceConsent {
    ticket: u64,
    source: u64,
    management: bool,
    parent: BrowserActionParent,
    machine_name: String,
    machine_id: String,
    cancel_focus: FocusHandle,
    approve_focus: FocusHandle,
    state: ConsentState,
    scope: Scope,
    selected: Vec<usize>,
    error: Option<String>,
}

enum ConsentState {
    Loading { _stop: oneshot::Sender<()> },
    Ready { choices: Vec<ServiceChoice> },
    Failed(&'static str),
}

const SERVICE_DISCOVERY_FAILED: &str = "Could not discover services. Reopen Browser to retry.";

fn service_discovery_message(error: quic_service::Error) -> &'static str {
    use quic_service::Error;

    match error {
        Error::Denied => "The host couldn’t verify service access for this terminal. Reopen Browser to retry, or try from a new terminal.",
        Error::Dial(_) | Error::Io(_) | Error::Timeout => "Could not connect to discover services. Check the Cloud connection and reopen Browser.",
        Error::Frame => "Browser couldn’t read the service list. Check for DDG app and host updates.",
        Error::Unsupported => "The host doesn’t support this service request. Check for DDG app and host updates.",
    }
}

impl ConsentState {
    fn discovered(mut services: Vec<Service>, cx: &mut Context<Desktop>) -> Self {
        services.sort_by(|a, b| (a.port, &a.service_id).cmp(&(b.port, &b.service_id)));
        Self::Ready {
            choices: services
                .into_iter()
                .filter(|service| service.protocol == "tcp")
                .map(|service| ServiceChoice {
                    service,
                    focus: cx.focus_handle().tab_stop(true),
                })
                .collect(),
        }
    }
}

struct ServiceChoice {
    service: Service,
    focus: FocusHandle,
}

fn running_parent<'a>(machines: &'a [MachineView], parent: &BrowserParent) -> Option<(&'a MachineView, &'a TabView)> {
    let machine = machines.iter().find(|m| parent.matches_machine(m))?;
    let tab = machine.rooms.iter().flat_map(|room| &room.tabs)
        .chain(machine.background.iter().map(|(_, tab)| tab))
        .find(|tab| tab.id == parent.run.0 && tab.run_generation == parent.run.1
            && tab.is_running() && !tab.closing)?;
    Some((machine, tab))
}

fn still_running(machines: &[MachineView], parent: &BrowserParent) -> bool {
    running_parent(machines, parent).is_some()
}

fn connected_agent_parent<'a>(machines: &'a [MachineView], parent: &BrowserParent) -> Option<(&'a str, u64)> {
    let (machine, tab) = running_parent(machines, parent)?;
    if !matches!(machine.profile.transport, HostTransport::Local { .. }) || tab.agent_profile.is_none() || tab.plugin_owned {
        return None;
    }
    let ConnectionState::Connected { host_id, conn_id, .. } = &machine.conn_state else { return None };
    Some((host_id, *conn_id))
}

impl Desktop {
    fn browser_children_for<'a>(
        &'a self,
        machine: &'a MachineView,
        tab: &TabView,
    ) -> impl Iterator<Item = (u64, &'a ServiceBridgeHandle)> {
        self.service_browsers
            .active
            .get(&(tab.id.clone(), tab.run_generation))
            .filter(|_| tab.is_running() && !tab.closing)
            .into_iter()
            .flatten()
            .filter_map(move |(&ticket, handle)| {
                handle.parent.matches_machine(machine).then_some((ticket, handle))
            })
    }

    pub(super) fn has_browser_children(&self, machine: &MachineView, tab: &TabView) -> bool {
        self.browser_children_for(machine, tab).next().is_some()
    }

    pub(super) fn browser_rows(&self, machine: &MachineView, tab: &TabView) -> Vec<(u64, String)> {
        let mut rows: Vec<_> = self.browser_children_for(machine, tab)
            .filter(|(id, _)| !self.is_remote_browser_child(*id))
            .map(|(id, handle)| {
                let ticket = self.active_browser_child_mode(id);
                let title = self.browser_handle(ticket).map_or(&handle.title, |h| &h.title);
                (id, (ticket, if title.is_empty() { "Browser".into() } else { title.clone() }))
            })
            .collect();
        rows.sort_unstable_by_key(|(local, _)| *local);
        rows.into_iter().map(|(_, row)| row).collect()
    }

    pub(super) fn browser_is_top_tab(&self, ticket: u64) -> bool {
        self.service_browsers.active.values().any(|children| {
            children.get(&ticket).is_some_and(|handle| handle.top_tab)
        })
    }

    pub(super) fn browser_workspace_ticket(&self) -> Option<u64> {
        self.selected_browser_ticket().filter(|&ticket| self.browser_is_top_tab(ticket))
    }

    fn assign_browser_tab(&mut self, ticket: u64, assigned: bool) {
        let other = self.other_browser_child_mode(ticket);
        for (&id, handle) in self.service_browsers.active.values_mut().flatten() {
            if id == ticket || Some(id) == other {
                handle.top_tab = assigned || handle.standalone.is_some();
            }
        }
    }

    fn background_browser(&mut self, ticket: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.assign_browser_tab(ticket, false);
        if self.service_browsers.selected == Some(ticket) {
            self.hide_browser(window, cx);
        }
    }

    pub(super) fn top_browser_parent(&self, key: &RoomKey, ticket: u64) -> Option<TabId> {
        if !self.show_tab_controls() || self.active_host_id != key.host_id || !self.browser_is_top_tab(ticket) {
            return None;
        }
        let machine = self.active_machine()?;
        let room = self.room().filter(|room| room.id == key.room_id)?;
        room.tabs.iter().find(|tab| {
            tab.worktree_scope == room.active_scope
                && self.browser_children_for(machine, tab).any(|(id, _)| id == ticket)
        }).map(|tab| tab.id.clone())
    }

    pub(super) fn update_browser_title(&mut self, ticket: u64, title: String, cx: &mut Context<Self>) {
        if let Some(handle) = self.service_browsers.active.values_mut().find_map(|children| children.get_mut(&ticket)) {
            handle.title = title;
            self.agent_ui.sidebar.take();
            cx.notify();
        }
    }

    fn browser_handle(&self, ticket: u64) -> Option<&ServiceBridgeHandle> {
        self.service_browsers.active.values().find_map(|handles| handles.get(&ticket))
    }

    fn browser_child(&self, ticket: u64) -> Option<&ServiceBridgeHandle> {
        if let Some(handle) = self.browser_handle(ticket) && let Some(key) = &handle.standalone {
            return (self.browser_session_room().as_ref() == Some(key)).then_some(handle);
        }
        let (machine, tab) = self.service_browser_parent()?;
        self.browser_children_for(machine, tab)
            .find_map(|(id, handle)| (id == ticket).then_some(handle))
    }

    pub(super) fn browser_split_axis(&self) -> Option<SplitAxis> {
        let axis = self.service_browsers.split_axis?;
        self.browser_child(self.service_browsers.selected?)?;
        Some(axis)
    }

    pub(super) fn selected_browser_ticket(&self) -> Option<u64> {
        self.service_browsers.selected.filter(|&id| self.browser_child(id).is_some())
    }

    pub(super) fn browser_modal_ticket(&self) -> Option<u64> {
        if self.service_browsers.split_axis.is_some()
            || self.active_overlay.is_some()
            || self.recovery_review_has_input()
        {
            return None;
        }
        self.selected_browser_ticket().filter(|&ticket| !self.browser_is_top_tab(ticket))
    }

    pub(super) fn browser_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ticket) = self.selected_browser_ticket() else { return false };
        let key = &event.keystroke;
        let modal = self.browser_modal_ticket() == Some(ticket);
        let Some(shortcut) = browser_shortcut_for(&key.key, key.modifiers, modal) else { return false };
        let dismiss_modal = modal && matches!(shortcut, BrowserShortcut::Close);
        if !self.browser_owns_input() || self.active_overlay.is_some()
            || self.recovery_review_has_input() || !window.is_window_active()
            || (!dismiss_modal && !self.browser_child(ticket).is_some_and(|h| h.view.read(cx).has_focus(window)))
        {
            return false;
        }
        if !event.is_held || shortcut.allows_repeat() {
            self.browser_shortcut(ticket, shortcut, false, window, cx);
        }
        cx.stop_propagation();
        window.prevent_default();
        true
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn cef_browser_shortcut(
        &mut self,
        ticket: u64,
        shortcut: BrowserShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.browser_child(ticket).is_some_and(|h| h.view.read(cx).fast_has_focus()) {
            self.browser_shortcut(ticket, shortcut, true, window, cx);
        }
    }

    fn browser_shortcut(
        &mut self,
        ticket: u64,
        shortcut: BrowserShortcut,
        native_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_browser_ticket() != Some(ticket) || (!native_focus && !self.browser_owns_input())
            || self.active_overlay.is_some() || self.recovery_review_has_input() || !window.is_window_active()
        {
            return;
        }
        // An AppKit click can move focus directly into CEF without a GPUI mouse event.
        self.service_browsers.terminal_focused = false;
        match shortcut {
            BrowserShortcut::New => {
                self.input_owner_repeat.insert("t".into());
                let handle = self.browser_handle(ticket);
                if handle.is_some_and(|handle| handle.standalone.is_some())
                    && self.can_open_room_browser()
                {
                    self.open_room_browser_with_default(false, window, cx);
                } else {
                    self.open_browser(self.browser_split_axis(), ParentBrowserMode::DefaultSplit, window, cx);
                }
            }
            BrowserShortcut::Close => {
                self.input_owner_repeat.insert("w".into());
                if self.browser_modal_ticket() == Some(ticket) {
                    self.hide_browser(window, cx);
                } else {
                    self.close_browser_child(ticket, window, cx);
                }
            }
            BrowserShortcut::Select(action) => self.run_tab_action(action, window, cx),
        }
        cx.notify();
    }

    pub(super) fn browser_owns_input(&self) -> bool {
        self.service_browsers.selected.and_then(|ticket| self.browser_child(ticket)).is_some()
            && (self.service_browsers.split_axis.is_none() || !self.service_browsers.terminal_focused)
    }

    pub(super) fn select_browser_child(&mut self, ticket: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.show_browser_child(ticket, None, window, cx);
    }

    fn show_browser_child(
        &mut self,
        ticket: u64,
        axis: Option<SplitAxis>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = self.browser_child(ticket) {
            if let Some(previous) = self.selected_browser_ticket()
                && (previous != ticket || axis.is_some())
                && let Some(old) = self.browser_child(previous)
            {
                old.view.update(cx, |view, cx| {
                    if previous != ticket { view.set_visible(false, false, cx); }
                    #[cfg(all(target_os = "macos", debug_assertions))]
                    view.set_fast_shortcuts(0);
                });
            }
            self.select_browser_pointer_target(&handle.parent.run, ticket, cx);
            self.service_browsers.select(ticket, axis);
            self.sync_terminal_interaction(Some(window), cx);
            cx.notify();
        }
    }

    pub(super) fn focus_split_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.browser_split_axis().is_some() {
            if let Some(handle) = self.selected_browser_ticket().and_then(|ticket| self.browser_child(ticket)) {
                handle.view.update(cx, |view, cx| {
                    view.stop_local_agent(cx);
                    #[cfg(all(target_os = "macos", debug_assertions))]
                    if !view.annotation_active() { view.blur_fast(); }
                });
            }
            self.service_browsers.terminal_focused = true;
            self.service_browsers.focus_child = false;
            self.focus.focus(window);
            cx.notify();
        }
    }

    fn focus_browser_panel(&mut self, ticket: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.service_browsers.selected == Some(ticket) && self.service_browsers.terminal_focused
            && let Some(view) = self.browser_child(ticket).map(|handle| handle.view.clone())
        {
            self.service_browsers.terminal_focused = false;
            view.update(cx, |view, _| view.focus_page(window));
            self.sync_terminal_interaction(Some(window), cx);
            cx.notify();
        }
    }

    fn select_browser_pointer_target(&self, run: &ParentRun, ticket: u64, cx: &mut Context<Self>) {
        let handles = &self.service_browsers.active[run];
        let next = &handles[&ticket];
        // Retire the previous target, even if this DDG window no longer displays it.
        for (&id, handle) in handles {
            if id != ticket && (handle.parent == next.parent
                || handle.pointer_connection.as_ref().zip(next.pointer_connection.as_ref())
                    .is_some_and(|(old, new)| old.0 == new.0))
            {
                handle.view.update(cx, |view, cx| view.set_agent_pointer_target(false, cx));
            }
        }
        if let Some((host_id, conn_id)) = &next.pointer_connection
            && connected_agent_parent(&self.machines, &next.parent) == Some((host_id.as_str(), *conn_id))
        {
            next.view.update(cx, |view, cx| view.set_agent_pointer_target(true, cx));
        }
    }

    pub(super) fn hide_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ticket) = self.service_browsers.selected.take() {
            if let Some(handle) = self.browser_child(ticket) {
                handle.view.update(cx, |view, cx| {
                    view.set_visible(false, false, cx);
                });
            }
            self.focus.focus(window);
            self.sync_terminal_interaction(Some(window), cx);
            cx.notify();
        }
    }

    pub(super) fn close_browser_child(&mut self, ticket: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(local) = self.remote_browser_child_source(ticket) {
            self.remove_browser_child(local, window, cx);
        } else if !self.close_live_browser(ticket, cx) {
            self.remove_browser_child(ticket, window, cx);
        }
    }

    fn remove_browser_child(&mut self, ticket: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_paired_browser_child(ticket, cx);
        let closed = self.close_browser_session(ticket, cx);
        let Some((run, handles)) = self.service_browsers.active.iter_mut()
            .find(|(_, handles)| handles.contains_key(&ticket))
        else {
            if closed { cx.notify(); }
            return;
        };
        let handle = handles.remove(&ticket).unwrap();
        handle.view.update(cx, |view, cx| {
            view.set_visible(false, false, cx);
            view.disconnect_agent_pointer(cx);
            #[cfg(all(target_os = "macos", debug_assertions))]
            view.close_fast();
        });
        if handles.is_empty() {
            let run = run.clone();
            self.service_browsers.active.remove(&run);
        }
        self.agent_ui.invalidate();
        if self.service_browsers.selected == Some(ticket) {
            self.hide_browser(window, cx);
        }
        cx.notify();
    }

    pub(super) fn browser_defers_toasts(&self, cx: &App) -> bool {
        self.selected_browser_ticket().and_then(|ticket| self.browser_child(ticket))
            .is_some_and(|child| {
                let view = child.view.read(cx);
                view.uses_cef() && view.annotation_active()
            })
    }

    pub(super) fn render_browser_children(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        browser_overlay: bool,
        has_toasts: bool,
    ) -> Option<Div> {
        let selected = self.service_browsers.selected.and_then(|ticket| {
            self.browser_child(ticket).map(|handle| (ticket, handle.view.clone()))
        });
        if selected.is_none()
            && self.service_browsers.selected.take().is_some()
            && self.active_overlay.is_none()
        {
            self.focus.focus(window);
        }
        let desktop_uncovered = self.active_overlay.is_none() && !self.recovery_review_has_input();
        let input = desktop_uncovered && window.is_window_active();
        let covered = !desktop_uncovered || browser_overlay;
        #[cfg(all(target_os = "macos", debug_assertions))]
        let covered = covered || self.service_browsers.cef_exit.is_some();
        let owns_input = selected.is_some()
            && (self.service_browsers.split_axis.is_none() || !self.service_browsers.terminal_focused);
        let focus = input && !covered && owns_input && std::mem::take(&mut self.service_browsers.focus_child);
        let remote_annotation = selected.as_ref()
            .and_then(|(ticket, _)| self.remote_browser_annotation_recipient(*ticket).ok());
        for handle in self.service_browsers.active.values().flat_map(|handles| handles.values()) {
            let displayed = selected.as_ref().is_some_and(|(_, view)| *view == handle.view);
            handle.view.update(cx, |view, cx| {
                if let Some((host_id, conn_id)) = &handle.pointer_connection
                    && connected_agent_parent(&self.machines, &handle.parent) != Some((host_id.as_str(), *conn_id))
                {
                    view.disconnect_agent_pointer(cx);
                }
                // Temporary cover/inactivation must not retire the selected annotation’s stream.
                let annotating = view.annotation_active();
                view.set_presentation(displayed && (input || annotating), covered, has_toasts, cx);
                if view.pending_local_agent().is_some() {
                    view.revalidate_local_agent_foreground(
                        view.tools_parent.as_ref().and_then(|pin| self.default_browser_agent(pin)), cx,
                    );
                }
                if view.is_host_backed() { view.revalidate_remote_annotation(remote_annotation.as_ref().filter(|_| displayed), cx); }
                #[cfg(all(target_os = "macos", debug_assertions))]
                view.set_fast_shortcuts(if displayed && input && !covered && !has_toasts && !annotating {
                    if self.browser_modal_ticket().is_some() { 3 } else { 1 }
                } else {
                    0
                });
                if displayed && input && !covered && owns_input && !annotating
                    && (focus || (self.focus.is_focused(window) && !view.has_focus(window)))
                {
                    view.focus_page(window);
                }
            });
        }
        let (ticket, view) = selected?;
        Some(div()
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(dev_ui::Style::current(cx).map_or(0x242a33, |style| style.browser_bar_color)))
            .occlude()
            .when(!covered, |panel| panel.capture_any_mouse_down(cx.listener(move |this, _, window, cx| {
                this.focus_browser_panel(ticket, window, cx);
            })))
            .children(self.live_browser_toolbar(ticket, cx))
            .child(view)
            .when(covered, |panel| panel.child(div().absolute().inset_0().occlude())))
    }

    pub(super) fn browser_panel_controls(
        desktop: &WeakEntity<Self>,
        ticket: u64,
        host_backed: bool,
        cx: &mut Context<BrowserView>,
    ) -> Option<Div> {
        let (split, assigned, services, standalone, tooltip_max_width) = desktop.read_with(cx, |this, _| {
            (
                this.browser_split_axis().is_some(),
                this.browser_is_top_tab(ticket),
                (!host_backed).then(|| this.service_browser_source(ticket)).flatten(),
                this.browser_child(ticket).is_some_and(|h| h.standalone.is_some()),
                this.scale.current.px(100.),
            )
        }).ok()?;
        let mode_label = if split { "Modal" } else { "Split" };
        let hide = desktop.clone();
        let mode = desktop.clone();
        let close = desktop.clone();
        let tab = desktop.clone();
        let manage = desktop.clone();
        let glyph = div()
            .relative()
            .w(px(12.))
            .h(px(10.))
            .rounded_sm()
            .border_1()
            .border_color(rgb(0xdbe5f6))
            .child(div().absolute().bg(rgb(0xdbe5f6)).when_else(
                split,
                |line| line.left_0().right_0().top(px(2.)).h(px(1.)),
                |line| line.top_0().bottom_0().left(px(4.)).w(px(1.)),
            ));
        // The native webview can cover GPUI's cursor-positioned tooltips below this row.
        let toolbar_tooltip = |button: Stateful<Div>,
                               id: &'static str,
                               label: &'static str,
                               cx: &mut Context<BrowserView>| {
            button.debug_selector(move || id.into()).group(id).child(
                div().absolute().right(relative(1.)).top_0().bottom_0()
                    .flex().items_center().whitespace_nowrap()
                    .invisible().group_hover(id, |style| style.visible())
                    .child(cx.new(|_| AgentTooltip(label.into(), tooltip_max_width))),
            )
        };
        Some(
            div().flex().flex_none().ml_auto().items_center().gap_1()
                .debug_selector(|| "browser-panel-controls".into())
                .when_some(services, |bar, (parent, management)| bar.child(
                    widgets::action_button(cx, "browser-services", "Services", move |_, window, cx| {
                        let manage = manage.clone();
                        let parent = parent.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = manage.update(cx, |this, cx| this.manage_browser_services(ticket, &parent, management, window, cx));
                        });
                    })
                ))
                .child(toolbar_tooltip(
                    widgets::action_button(cx, "browser-panel-hide", "−", move |_, window, cx| {
                        let hide = hide.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = hide.update(cx, |this, cx| {
                                this.background_browser(ticket, window, cx);
                            });
                        });
                    }),
                    "browser-panel-hide", "Hide browser", cx,
                ))
                .when(!standalone, |bar| bar.child(toolbar_tooltip(
                    widgets::action_button(cx, "browser-panel-mode", glyph, move |_, window, cx| {
                        let mode = mode.clone();
                        // Desktop may update the BrowserView that dispatched the click.
                        window.defer(cx, move |window, cx| {
                            let _ = mode.update(cx, |this, cx| {
                                let axis = (!split).then_some(SplitAxis::Horizontal);
                                if this.selected_browser_ticket() == Some(ticket) {
                                    this.assign_browser_tab(ticket, false);
                                    this.show_browser_child(ticket, axis, window, cx);
                                }
                            });
                        });
                    }),
                    "browser-panel-mode", mode_label, cx,
                )))
                .when(!standalone, |bar| bar.child(toolbar_tooltip(
                    widgets::action_button(cx, "browser-panel-tab", "▢", move |_, window, cx| {
                        let tab = tab.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = tab.update(cx, |this, cx| {
                                if this.selected_browser_ticket() == Some(ticket) {
                                    this.assign_browser_tab(ticket, !assigned);
                                    this.show_browser_child(ticket, None, window, cx);
                                }
                            });
                        });
                    }),
                    "browser-panel-tab", if assigned { "Modal" } else { "Workspace tab" }, cx,
                )))
                .child(toolbar_tooltip(
                    widgets::action_button(cx, "browser-panel-close", "×", move |_, window, cx| {
                        let close = close.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = close.update(cx, |this, cx| this.close_browser_child(ticket, window, cx));
                        });
                    }),
                    "browser-panel-close", "Close browser", cx,
                )),
        )
    }

    pub(super) fn service_browser_parent(&self) -> Option<(&MachineView, &TabView)> {
        if !self.show_tab_controls() {
            return None;
        }
        let tab = self.room()?.focused_tab()?;
        (tab.is_running() && !tab.closing).then_some((self.machine(&self.active_host_id)?, tab))
    }

    pub(crate) fn can_open_room_browser(&self) -> bool {
        self.show_tab_controls()
    }

    fn browser_action_is_current(&self, ticket: u64, window: &Window) -> bool {
        window.is_window_active() && self.selected_browser_ticket() == Some(ticket) && self.active_overlay.is_none()
            && !self.recovery_review_has_input()
    }

    fn service_browser_source(&self, ticket: u64) -> Option<(BrowserActionParent, bool)> {
        let child = self.browser_child(ticket)?;
        let (machine, tab) = self.service_browser_parent()?;
        let management = child.scope.is_some();
        if !child.parent.cloud() || !child.parent.matches_machine(machine) || !machine.has_live_catalog()
            || (!management && ((child.standalone.is_none() && child.parent != BrowserParent::from_tab(machine, tab))
                || self.saved_browser(ticket).is_some_and(|tab|
                    tab.location == ddg_agents_proto::host::browser_tabs::BrowserTabLocation::Host)))
        {
            return None;
        }
        Some((BrowserActionParent::capture(machine, tab)?, management))
    }

    fn manage_browser_services(&mut self, ticket: u64, parent: &BrowserActionParent, management: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.browser_action_is_current(ticket, window)
            || self.browser_child(ticket).is_some_and(|child| child.view.read(cx).is_host_backed())
            || !self.service_browser_source(ticket).is_some_and(|(current, manage)| current == *parent && manage == management)
        {
            return;
        }
        let machine = self.machine(&parent.parent.host).unwrap();
        let Some((name, id, scope, target)) = self.mesh_ui.browser_target(&machine.profile, &parent.parent.run.0, parent.parent.run.1) else {
            self.notice = Some("Browser requires the parent's active Cloud connection. Check Cloud sign-in and try again.".into());
            cx.notify();
            return;
        };
        if management && !self.browser_child(ticket).is_some_and(|h| h.scope.as_ref() == Some(&scope)) {
            return;
        }
        self.service_browsers.ticket += 1;
        self.show_service_consent(ServiceConsent {
            ticket: self.service_browsers.ticket,
            source: ticket,
            management,
            parent: parent.clone(),
            machine_name: name,
            machine_id: id,
            scope,
            selected: Vec::new(),
            error: None,
            state: ConsentState::Failed(SERVICE_DISCOVERY_FAILED),
            cancel_focus: cx.focus_handle().tab_stop(true),
            approve_focus: cx.focus_handle().tab_stop(true),
        }, window, cx);
        self.discover_browser_services(target, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn open_service_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_browser(None, ParentBrowserMode::DefaultSplit, window, cx);
    }

    #[cfg(test)]
    fn open_split_browser(&mut self, axis: SplitAxis, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(anchor) = split_picker::SplitAnchor::capture(self) {
            self.open_pinned_split_browser(anchor.parent, axis, window, cx);
        }
    }

    pub(super) fn open_pinned_split_browser(&mut self, pin: BrowserActionParent, axis: SplitAxis, window: &mut Window, cx: &mut Context<Self>) {
        if !self.service_browser_parent().and_then(|(machine, tab)| BrowserActionParent::capture(machine, tab)).is_some_and(|current| current == pin) {
            self.notice = Some("Browser needs a running parent session".into());
            return;
        }
        self.open_parent_browser(pin.parent, Some(axis), ParentBrowserMode::NewLocalSplit, window, cx);
    }

    fn open_browser(
        &mut self,
        axis: Option<SplitAxis>,
        mode: ParentBrowserMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((machine, tab)) = self.service_browser_parent() else { return };
        self.open_parent_browser(BrowserParent::from_tab(machine, tab), axis, mode, window, cx);
    }

    fn open_parent_browser(&mut self, parent: BrowserParent, axis: Option<SplitAxis>, mode: ParentBrowserMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.browser_parent_has_capacity(&parent) {
            self.start_service_browser(parent, None, vec![], axis, mode, cx);
            self.sync_terminal_interaction(Some(window), cx);
        } else {
            cx.notify();
        }
    }

    fn browser_parent_has_capacity(&mut self, parent: &BrowserParent) -> bool {
        let Some((machine, tab)) = running_parent(&self.machines, parent) else { return false };
        if self.browser_children_for(machine, tab).filter(|(id, _)| !self.is_remote_browser_child(*id)).count() < MAX_BROWSER_CHILDREN_PER_PARENT {
            return true;
        }
        self.notice = Some(format!("This parent already has {MAX_BROWSER_CHILDREN_PER_PARENT} Browser pages. Close a page before opening another."));
        false
    }

    fn discover_browser_services(&mut self, target: ServiceTarget, cx: &mut Context<Self>) {
        let Some(ActiveOverlay::ServiceConsent(consent)) = &mut self.active_overlay else {
            return;
        };
        let ticket = consent.ticket;
        let (stop, stopped) = oneshot::channel();
        consent.state = ConsentState::Loading { _stop: stop };
        let task = self.bridge.cloud_runtime().spawn(async move {
            tokio::select! {
                biased;
                _ = stopped => None,
                result = target.list() => Some(result),
            }
        });
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |d, cx| {
                let Some(consent) = d.service_consent_mut(ticket) else {
                    return;
                };
                consent.state = match result {
                    Ok(Some(Ok(services))) => ConsentState::discovered(services, cx),
                    Ok(Some(Err(error))) => ConsentState::Failed(service_discovery_message(error)),
                    _ => ConsentState::Failed(SERVICE_DISCOVERY_FAILED),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn show_service_consent(
        &mut self,
        consent: ServiceConsent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        consent.cancel_focus.focus(window);
        self.active_overlay = Some(ActiveOverlay::ServiceConsent(Box::new(consent)));
        self.sync_terminal_interaction(Some(window), cx);
    }

    fn service_consent_mut(&mut self, ticket: u64) -> Option<&mut ServiceConsent> {
        match &mut self.active_overlay {
            Some(ActiveOverlay::ServiceConsent(consent)) if consent.ticket == ticket => {
                Some(consent)
            }
            _ => None,
        }
    }

    fn current_browser_target(&self, consent: &ServiceConsent) -> Option<ServiceTarget> {
        let (parent, management) = self.service_browser_source(consent.source)?;
        if self.selected_browser_ticket() != Some(consent.source) || consent.parent != parent
            || consent.management != management
        {
            return None;
        }
        let machine = self.machine(&parent.parent.host)?;
        let (_, _, scope, target) = self.mesh_ui.browser_target(
            &machine.profile,
            &parent.parent.run.0,
            parent.parent.run.1,
        )?;
        (scope == consent.scope).then_some(target)
    }

    fn browser_launch(
        &self,
        consent: &ServiceConsent,
        launch: u64,
    ) -> Option<&ServiceBridgeHandle> {
        if !consent.management || consent.source != launch {
            return None;
        }
        self.browser_child(launch)
            .filter(|h| h.parent == consent.parent.parent && h.scope.as_ref() == Some(&consent.scope))
    }

    fn revoke_browser_service(&mut self, ticket: u64, launch: u64, id: &str) {
        let Some(ActiveOverlay::ServiceConsent(consent)) = &self.active_overlay else {
            return;
        };
        if consent.ticket != ticket || !consent.management || consent.source != launch {
            return;
        }
        let result = match (
            self.current_browser_target(consent),
            self.browser_launch(consent, launch),
        ) {
            (Some(_), Some(handle)) => handle.control.revoke(id.to_owned()),
            _ => Err(std::io::Error::other(
                "Browser or its parent connection changed. Reopen Browser.",
            )),
        };
        self.service_consent_mut(ticket).unwrap().error = result.err().map(|e| e.to_string());
    }

    fn approve_service_browser(
        &mut self,
        ticket: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active() {
            return;
        }
        let Some(ActiveOverlay::ServiceConsent(consent)) = &self.active_overlay else {
            return;
        };
        if consent.ticket != ticket || consent.selected.is_empty() {
            return;
        }
        let ConsentState::Ready { choices } = &consent.state else {
            return;
        };
        let parent = consent.parent.parent.clone();
        let scope = consent.scope.clone();
        let target = self.current_browser_target(consent);
        let ids: Vec<_> = consent
            .selected
            .iter()
            .map(|&i| choices[i].service.service_id.as_str())
            .collect();
        let catalog: Vec<_> = choices
            .iter()
            .map(|choice| choice.service.clone())
            .collect();
        let result = validate_services(&catalog, &ids);
        if consent.management {
            let result = match (target, self.browser_launch(consent, consent.source), result) {
                (None, _, _) | (_, None, _) => Err(std::io::Error::other(
                    "Browser or its parent connection changed. Reopen Browser.",
                )),
                (_, _, Err(error)) => Err(error),
                (Some(_), Some(handle), Ok(mut services)) => {
                    let state = handle.control.state.borrow();
                    if services.len() != 1
                        || !state.ready
                        || state.pending.is_some()
                        || state.has_used(&services[0])
                    {
                        return;
                    }
                    handle.control.approve(services.remove(0))
                }
            };
            let consent = self.service_consent_mut(ticket).unwrap();
            consent.error = result.err().map(|e| e.to_string());
            if consent.error.is_none() {
                consent.selected.clear();
                consent.cancel_focus.focus(window);
            }
            return;
        }
        self.dismiss_service_consent(window);
        match (target, result) {
            (None, _) => self.notice = Some("The Browser or its Cloud connection changed. Open Services to try again.".into()),
            (Some(target), Ok(services)) => {
                if self.browser_parent_has_capacity(&parent) {
                    self.start_service_browser(parent, Some((scope, target)), services, None, ParentBrowserMode::DefaultSplit, cx);
                    self.sync_terminal_interaction(Some(window), cx);
                }
            }
            (_, Err(error)) => self.notice = Some(format!("Browser service selection is invalid: {}", sanitize_display_text(&error.to_string(), 240))),
        }
        cx.notify();
    }

    fn start_service_browser(
        &mut self,
        parent: BrowserParent,
        remote: Option<(Scope, ServiceTarget)>,
        services: Vec<Service>,
        axis: Option<SplitAxis>,
        mode: ParentBrowserMode,
        cx: &mut Context<Self>,
    ) {
        let cli = self.cli_browser_identity(&parent).ok();
        let run = parent.run.clone();
        // A child dies with its run; saving it as a room tab could restore it
        // with a different agent, or send Local navigation to a remote host.
        let ticket = self.spawn_parent_browser(parent, remote, services, cli, None, mode, cx);
        if let Some(previous) = self.selected_browser_ticket().and_then(|ticket| self.browser_child(ticket)) {
            previous.view.update(cx, |view, cx| view.set_visible(false, false, cx));
        }
        if matches!(mode, ParentBrowserMode::NewLocalSplit)
            && let Some(child) = self.browser_handle(ticket)
        {
            self.arm_new_local_browser(&child.view, cx);
        }
        self.select_browser_pointer_target(&run, ticket, cx);
        self.service_browsers.select(ticket, axis);
    }

    fn spawn_service_browser(
        &mut self,
        parent: BrowserParent,
        remote: Option<(Scope, ServiceTarget)>,
        services: Vec<Service>,
        cli: Option<control::BrowserIdentity>,
        url: Option<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.spawn_parent_browser(parent, remote, services, cli, url, ParentBrowserMode::Cli, cx)
    }

    fn spawn_parent_browser(
        &mut self,
        parent: BrowserParent,
        remote: Option<(Scope, ServiceTarget)>,
        services: Vec<Service>,
        cli: Option<control::BrowserIdentity>,
        url: Option<String>,
        mode: ParentBrowserMode,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.service_browsers.ticket += 1;
        let ticket = self.service_browsers.ticket;
        let run = parent.run.clone();
        #[cfg(test)]
        let panel = cx.weak_entity();
        #[cfg(test)]
        let tools_parent = (remote.is_none() && matches!(parent.transport, HostTransport::Local { .. })
            && matches!(mode, ParentBrowserMode::DefaultSplit | ParentBrowserMode::NewLocalSplit))
            .then(|| running_parent(&self.machines, &parent)).flatten()
            .filter(|(_, tab)| !tab.plugin_owned)
            .and_then(|(machine, tab)| BrowserActionParent::capture(machine, tab));
        #[cfg(test)]
        let handle = if let Some(launches) = &mut self.service_browsers.launches {
            let (stop, stopped) = oneshot::channel();
            launches.push((remote.is_some(), services, stopped));
            let (control, _) = browser_control();
            let view = cx.new(|cx| {
                let mut view = BrowserView::new(control.clone(), cx).with_panel(panel, ticket);
                view.tools_parent = tools_parent;
                if let Some(url) = url { view.set_initial_url(url, cx); }
                view
            });
            ServiceBridgeHandle {
                parent,
                cli,
                title: String::new(),
                top_tab: false,
                standalone: None,
                scope: remote.map(|(scope, _)| scope),
                view,
                control,
                pointer_connection: None,
                annotation_connection: None,
                revoke_focus: HashMap::new(),
                _stop: stop,
            }
        } else {
            ServiceBridgeHandle::start(parent, remote, services, self, ticket, cli, url, mode, None, cx)
        };
        #[cfg(not(test))]
        let handle = ServiceBridgeHandle::start(parent, remote, services, self, ticket, cli, url, mode, None, cx);
        self.service_browsers
            .active
            .entry(run.clone())
            .or_default()
            .insert(ticket, handle);
        self.agent_ui.invalidate();
        cx.notify();
        ticket
    }

    fn retain_service_browsers(&mut self, keep: impl Fn(&[MachineView], &BrowserParent) -> bool) {
        let machines = &self.machines;
        let mut removed = false;
        self.service_browsers.active.retain(|_, handles| {
            let before = handles.len();
            handles.retain(|_, handle| keep(machines, &handle.parent));
            removed |= handles.len() != before;
            !handles.is_empty()
        });
        if removed {
            self.agent_ui.invalidate();
        }
        if self.service_browsers.selected.is_some_and(|ticket| {
            !self.service_browsers.active.values().any(|handles| handles.contains_key(&ticket))
        }) {
            self.service_browsers.selected = None;
            self.service_browsers.restore_focus = true;
        }
        if matches!(&self.active_overlay, Some(ActiveOverlay::ServiceConsent(consent)) if !keep(machines, &consent.parent.parent))
        {
            self.active_overlay = None;
            self.service_browsers.restore_focus = true;
        }
    }

    pub(super) fn prune_service_browsers(&mut self) {
        self.retain_service_browsers(|machines, parent| {
            if parent.run.0.is_empty() {
                machines.iter().any(|m| m.profile.id == parent.host && m.profile.transport == parent.transport
                    && m.profile.expected_host_id == parent.pin && m.has_live_catalog())
            } else {
                still_running(machines, parent)
            }
        });
    }

    pub(super) fn stop_service_browser_run(&mut self, host: &str, tab: &str, generation: u64) {
        if let Some(active) = self.service_browsers.tool_runs.get(&(host.to_owned(), (tab.to_owned(), generation)))
            .and_then(std::rc::Weak::upgrade) {
            active.set(false);
        }
        self.retain_service_browsers(|_, parent| {
            parent.host != host || parent.run.0 != tab || parent.run.1 != generation
        });
    }

    pub(super) fn stop_cloud_service_browsers(&mut self) {
        self.retain_service_browsers(|_, parent| !parent.cloud());
    }


    /// A close request must return to AppKit before CEF can finish closing its children.
    #[cfg(all(target_os = "macos", debug_assertions))]
    pub(super) fn defer_cef_exit(&mut self, close: Option<AnyWindowHandle>, cx: &mut Context<Self>) -> bool {
        if !cef_view::loaded() {
            return false;
        }
        if self.service_browsers.cef_exit.is_some() {
            if close.is_none() {
                self.service_browsers.cef_exit = Some(BrowserExit::Quit);
            }
            return true;
        }
        self.service_browsers.cef_exit = Some(close.map_or(BrowserExit::Quit, BrowserExit::Close));
        self.for_each_browser(cx, |view, cx| {
            view.set_visible(false, false, cx);
            view.close_fast();
        });
        cx.notify();
        cx.spawn(async move |desktop, cx| {
            // Yield to the native run loop; this also waits for children removed from `active`.
            loop {
                cx.background_executor().timer(Duration::from_millis(16)).await;
                // DDG has one native window. Shut CEF down before losing its parent,
                // even when closing the window does not terminate the application.
                if cef_view::try_shutdown() {
                    break;
                }
            }
            let _ = cx.update(|cx| {
                let exit = desktop.update(cx, |this, _| {
                    let exit = this.service_browsers.cef_exit.take();
                    this.stop_all_service_browsers();
                    exit
                }).ok().flatten();
                if let Some(exit) = exit {
                    match exit {
                        BrowserExit::Close(window) => {
                            let _ = window.update(cx, |_, window, _| window.remove_window());
                        }
                        BrowserExit::Quit => cx.quit(),
                    }
                }
            });
        }).detach();
        true
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    fn for_each_browser(&self, cx: &mut Context<Self>, mut f: impl FnMut(&mut BrowserView, &mut Context<BrowserView>)) {
        for handle in self.service_browsers.active.values().flat_map(|handles| handles.values()) {
            handle.view.update(cx, &mut f);
        }
    }

    pub(super) fn stop_all_service_browsers(&mut self) {
        self.retain_service_browsers(|_, _| false);
        // GPUI gives async quit observers only 100 ms; keep the bridge runtime alive here.
        let deadline = Instant::now() + Duration::from_secs(6);
        for (_, finished) in self.service_browsers.finished.drain() {
            let _ = finished.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }

    fn dismiss_service_consent(&mut self, window: &mut Window) {
        self.active_overlay = None;
        self.focus.focus(window);
    }

    fn toggle_service_choice(&mut self, ticket: u64, index: usize) {
        let Some(ActiveOverlay::ServiceConsent(consent)) = &self.active_overlay else {
            return;
        };
        if consent.ticket != ticket {
            return;
        }
        let ConsentState::Ready { choices } = &consent.state else {
            return;
        };
        let Some(choice) = choices.get(index) else {
            return;
        };
        if consent.management {
            let Some(handle) = self.browser_launch(consent, consent.source) else {
                return;
            };
            let state = handle.control.state.borrow();
            if !state.ready || state.pending.is_some() || state.has_used(&choice.service) {
                return;
            }
        }
        if let Some(consent) = self.service_consent_mut(ticket) {
            if let Some(position) = consent
                .selected
                .iter()
                .position(|&selected| selected == index)
            {
                consent.selected.remove(position);
            } else {
                if consent.management {
                    consent.selected.clear();
                }
                consent.selected.push(index);
            }
        }
    }

    pub(super) fn service_consent_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ActiveOverlay::ServiceConsent(consent)) = &self.active_overlay else {
            return;
        };
        let ticket = consent.ticket;
        match event.keystroke.key.as_str() {
            "escape" if !event.is_held => self.dismiss_service_consent(window),
            "enter" | "space" if !event.is_held && !event.keystroke.modifiers.modified() => {
                if consent.cancel_focus.is_focused(window) {
                    self.dismiss_service_consent(window);
                } else if consent.approve_focus.is_focused(window) {
                    self.approve_service_browser(ticket, window, cx);
                } else if let Some((launch, id)) = (|| {
                    let launch = consent.source;
                    let handle = self.browser_launch(consent, launch)?;
                    let (id, _) = handle
                        .revoke_focus
                        .iter()
                        .find(|(_, focus)| focus.is_focused(window))?;
                    Some((launch, id.clone()))
                })() {
                    self.revoke_browser_service(ticket, launch, &id);
                } else if let ConsentState::Ready { choices } = &consent.state
                    && let Some(index) = choices
                        .iter()
                        .position(|choice| choice.focus.is_focused(window))
                {
                    self.toggle_service_choice(ticket, index);
                }
            }
            "tab" if event.keystroke.modifiers.shift => window.focus_prev(),
            "tab" => window.focus_next(),
            _ => {}
        }
        cx.stop_propagation();
        window.prevent_default();
        cx.notify();
    }

    pub(super) fn service_consent_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(ActiveOverlay::ServiceConsent(consent)) = &self.active_overlay else {
            return None;
        };
        let ticket = consent.ticket;
        let scale = self.scale.current;
        let mut body = div().flex().flex_col().gap_2();
        let management = consent.management;
        let handle = self.browser_launch(consent, consent.source);
        let state = handle.map(|handle| handle.control.state.borrow());
        if let Some(state) = &state {
            let launch = consent.source;
            body = body.child(format!("Browser #{launch} · Service access"));
            if !state.ready {
                body = body.child("Browser is starting…");
            }
            for (index, grant) in state.grants.iter().enumerate() {
                let publishing = state.pending.as_ref() == Some(&grant.service);
                let active = state.ready && !publishing && grant.active();
                let status = if grant.revoking {
                    "Revoking…"
                } else if publishing || !state.ready {
                    "Approving…"
                } else if active {
                    "Approved"
                } else {
                    "Access ended"
                };
                let mut row = div().flex().items_center().justify_between().gap_2().child(
                    div()
                        .child(format!("TCP port {} · {status}", grant.service.port))
                        .child(div().text_xs().child(grant.service.service_id.clone())),
                );
                if active
                    && let Some(focus) =
                        handle.and_then(|h| h.revoke_focus.get(&grant.service.service_id))
                {
                    let id = grant.service.service_id.clone();
                    row = row.child(
                        Self::action_button(
                            cx,
                            ("service-consent-revoke", index),
                            "Revoke",
                            move |d, _, _| d.revoke_browser_service(ticket, launch, &id),
                        )
                        .track_focus(focus)
                        .focus(|style| style.bg(rgb(0x394354))),
                    );
                }
                body = body.child(row);
            }
            if let Some(service) = &state.pending {
                body = body.child(format!("Approving TCP port {}…", service.port));
            }
            if let Some(error) = &state.error {
                body = body.child(sanitize_display_text(error, 240));
            }
        } else if management {
            body = body.child("This Browser has closed. Reopen the dialog to choose another.");
        }
        if let Some(error) = &consent.error {
            body = body.child(error.clone());
        }
        let mut can_approve = false;
        match &consent.state {
            ConsentState::Loading { .. } => body = body.child("Discovering TCP services…"),
            ConsentState::Failed(message) => body = body.child(*message),
            ConsentState::Ready { choices, .. } if choices.is_empty() => body = body.child("No TCP services are available for this parent yet."),
            ConsentState::Ready { choices, .. } => {
                let available = |choice: &ServiceChoice| !management || state.as_ref().is_some_and(|s| s.ready && s.pending.is_none() && !s.has_used(&choice.service));
                can_approve = consent.selected.iter().any(|&index| available(&choices[index]));
                body = body.child(if management {
                    "Select a new companion service. Previously granted IDs and ports cannot be approved again in this Browser."
                } else {
                    "Only checked services are allowed. The first one you check opens in a separate Browser. Access ends when that Browser or its parent run ends."
                });
                for (index, choice) in choices.iter().enumerate().filter(|(_, choice)| available(choice)) {
                    let selected = consent.selected.contains(&index);
                    let status = if !management && consent.selected.first() == Some(&index) { "Start page" } else if selected { "Checked" } else { "Unchecked" };
                    let label = format!("TCP port {} · {status}", choice.service.port);
                    let checkbox = div().size(px(14.)).flex_none().border_1().border_color(rgb(0x8db7ff)).rounded_sm()
                        .when(selected, |el| el.bg(rgb(0x8db7ff)).border_2().border_color(rgb(0x30456b)));
                    body = body.child(Self::action_button(cx, ("service-consent-choice", index),
                        div().flex().items_start().gap_2().child(checkbox)
                            .child(div().min_w_0().child(label).child(div().text_color(rgb(0xc2c8d0))
                                .child(sanitize_display_text(&choice.service.service_id, DISPLAY_TEXT_LIMIT)))),
                        move |d, _, _| d.toggle_service_choice(ticket, index))
                        .debug_selector(move || format!("service-consent-choice:{index}"))
                        .track_focus(&choice.focus).focus(|style| style.bg(rgb(0x394354))));
                }
            }
        }
        let cancel = Self::action_button(
            cx,
            "service-consent-cancel",
            if management { "Close" } else { "Cancel" },
            move |d, window, _| {
                if d.service_consent_mut(ticket).is_some() {
                    d.dismiss_service_consent(window);
                }
            },
        )
        .track_focus(&consent.cancel_focus)
        .focus(|style| style.bg(rgb(0x394354)))
        .debug_selector(|| "service-consent-cancel".into());
        let approve = Self::action_button_with_style(
            cx,
            "service-consent-approve",
            if management {
                "Approve Service"
            } else {
                "Approve & Open Browser"
            },
            can_approve,
            |button| widgets::primary_action(button, can_approve),
            move |d, window, cx| d.approve_service_browser(ticket, window, cx),
        )
        .when(can_approve, |el| {
            el.track_focus(&consent.approve_focus)
                .focus(|style| style.bg(rgb(0x394354)))
        })
        .debug_selector(|| "service-consent-approve".into());
        Some(deferred(
            div()
                .absolute()
                .inset_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000aa))
                .occlude()
                .p_2()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("service-consent-panel")
                        .debug_selector(|| "service-consent-panel".into())
                        .tab_group()
                        .w(px(scale.px(450.)))
                        .max_w_full()
                        .max_h_full()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(0x252525))
                        .border_1()
                        .border_color(rgb(0x505050))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if management {
                                    "Manage Browser service access"
                                } else {
                                    "Allow Browser to access remote services?"
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xc2c8d0))
                                .child(format!(
                                    "Machine: {} ({})",
                                    sanitize_display_text(
                                        &consent.machine_name,
                                        DISPLAY_TEXT_LIMIT
                                    ),
                                    consent.machine_id
                                ))
                                .child(div().child(format!(
                                    "Parent: {} · Run {}",
                                    sanitize_display_text(
                                        &consent.parent.parent.run.0,
                                        DISPLAY_TEXT_LIMIT
                                    ),
                                    consent.parent.parent.run.1
                                ))),
                        )
                        .child(body)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .gap_2()
                                .child(cancel)
                                .child(approve),
                        ),
                ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::headless::desktop;
    use ::core::prelude::v1::test;

    #[test]
    fn discovery_errors_offer_safe_next_steps() {
        use quic_service::Error;

        assert!(service_discovery_message(Error::Denied).contains("new terminal"));
        let io = service_discovery_message(Error::Io(std::io::Error::other("private detail")));
        assert_eq!(io, service_discovery_message(Error::Timeout));
        assert!(io.contains("Cloud connection") && !io.contains("private detail"));
        for error in [Error::Frame, Error::Unsupported] {
            assert!(service_discovery_message(error).contains("updates"));
        }
    }

    #[test]
    fn default_split_allows_cef_even_when_legacy_would_choose_node() {
        assert!(ParentBrowserMode::DefaultSplit.allows_cef(false));
        assert!(!ParentBrowserMode::Cli.allows_cef(false));
        assert!(ParentBrowserMode::Cli.allows_cef(true));
    }

    #[test]
    fn parent_pointer_policy_does_not_inherit_cli_identity_or_renderer() {
        use ParentBrowserMode::*;
        assert!(!DefaultSplit.allows_pointer(true, true), "ordinary Node fallback can have a CLI identity for layout and close");
        assert!(!NewLocalSplit.allows_pointer(true, true), "new local consent must not use the CLI pointer shortcut");
        assert!(Cli.allows_pointer(true, true));
        assert!(!Cli.allows_pointer(true, false));
        for mode in [DefaultSplit, Cli] {
            assert!(!mode.allows_pointer(false, true), "Cloud services and standalone browsers do not bind pointers");
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    fn browser_tools_require_original_foreground_and_keep_same_ticket(cx: &mut TestAppContext) {
        use ddg_agents_proto::rpc::{Request, Response};
        use ddg_agents_proto::terminal::{ForegroundHint, PROTOCOL_VERSION};
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("host.sock");
        let (view, cx) = desktop(cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (pending, peer) = cx.update(|window, app| view.update(app, |d, cx| {
            let mut bridge = HostBridge::new(&[]);
            let mut inbox = bridge.take_inbox();
            let runtime = bridge.cloud_runtime();
            let listener = {
                let _guard = runtime.enter();
                UnixListener::bind(&socket).unwrap()
            };
            let peer = runtime.spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: Request = serde_json::from_str(&line).unwrap();
                assert_eq!(request.method, "hello");
                let reply = Response::ok(request.id, json!({
                    "protocol_version": PROTOCOL_VERSION, "host_id": "local", "conn_id": 1,
                    "boot_generation": 1, "features": [],
                }));
                stream.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes()).await.unwrap();
                std::future::pending::<()>().await;
            });
            d.machines[0].profile.transport = HostTransport::Local { sock_path: Some(socket.to_str().unwrap().into()) };
            bridge.add_or_update_machine(d.machines[0].profile.clone());
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let event = inbox.recv().await.unwrap().message;
                        if matches!(event, BridgeMessage::Host(_, _, BridgeEvent::StateChanged(ConnectionState::Connected { .. }))) {
                            break;
                        }
                    }
                }).await.unwrap();
            });
            d.bridge = bridge;

            let (_, parent) = d.service_browser_parent().unwrap();
            let id = parent.id.clone();
            let mut activity = TabActivity {
                tab_id: id.clone(), run_generation: parent.run_generation,
                activity_seq: 0, seen_seq: 0,
                agent_status: Some(crate::tests::headless::status(AgentState::Working, Some("pi"))),
                foreground: None,
            };
            // A profiled parent receives no default pointer binding, even in Node fallback.
            d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = Some("pi".into());
            d.split_focused(SplitAxis::Horizontal);
            d.finish_split(split_picker::Choice::Browser, window, cx);
            let default = d.selected_browser_ticket().unwrap();
            let child = d.browser_child(default).unwrap();
            #[cfg(all(target_os = "macos", target_arch = "aarch64", debug_assertions))]
            let cef = cef_view::local_mode(std::env::var_os("DDG_CEF_LOCAL").as_deref(), cef_view::staged_available);
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64", debug_assertions)))]
            let cef = false;
            assert_eq!(child.view.read(cx).uses_cef(), cef);
            assert_eq!(d.service_browsers.finished.contains_key(&default), !cef);
            assert!(child.pointer_connection.is_none());
            let pin = child.view.read(cx).tools_parent.clone().unwrap();
            assert!(!child.view.read(cx).local_agent_enabled());
            assert_eq!(child.view.read(cx).pending_local_agent(), None, "without a foreground PID at creation");
            assert_eq!(child.annotation_connection.is_none(), cef);
            let source_view = child.view.clone();
            let parent = child.parent.clone();
            let identity = d.cli_browser_identity(&parent).unwrap();
            let cli = d.spawn_service_browser(parent, None, vec![], Some(identity), None, cx);
            assert!(d.browser_child(cli).unwrap().pointer_connection.is_some());
            d.close_browser_child(cli, window, cx);
            d.show_browser_child(default, Some(SplitAxis::Horizontal), window, cx);
            d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = None;
            d.apply_activity("local", activity.clone(), cx);
            assert!(d.has_visible_working_spinner(), "legacy hosts can still show activity");
            assert!(d.browser_tools_recipient(default, &pin, false).is_err(), "legacy status alone does not identify a live agent");
            activity.foreground = Some(ForegroundHint { pid: 42, comm: "node".into(), script_hint: Some("pi".into()) });
            d.apply_activity("local", activity.clone(), cx);
            assert!(d.build_agent_rows().iter().any(|row| row.entry.tab == id && row.entry.state == AgentState::Working));
            let mut stale = pin.clone();
            stale.connection.1 += 1;
            assert!(d.browser_tools_recipient(default, &stale, false).is_err());
            assert_eq!(d.browser_tools_recipient(default, &pin, false).unwrap().agent, (42, "pi"));
            assert!(d.browser_tools_recipient(default, &pin, true).is_err(), "manual agent is annotation-only");
            assert_eq!(d.selected_browser_ticket(), Some(default));
            assert!(d.browser_child(default).is_some_and(|h| h.view == source_view));
            assert_eq!(d.browser_split_axis(), Some(SplitAxis::Horizontal));

            for (comm, expected_name) in [(None, "Terminal"), (Some("node"), "node"), (Some("zsh"), "zsh")] {
                activity.foreground = comm.map(|comm| ForegroundHint { pid: 43, comm: comm.into(), script_hint: None });
                d.apply_activity("local", activity.clone(), cx);
                let (machine, tab) = d.service_browser_parent().unwrap();
                assert!(tab.agent_profile.is_none() && tab.runtime_agent().is_none());
                assert!(d.browser_tools_recipient(default, &pin, false).is_err());
                assert_eq!(d.resolve_tab_identity(machine, tab).name.as_ref(), expected_name);
                assert!(!d.has_visible_working_spinner());
                assert!(Desktop::aggregate_badge_entries(std::iter::once(tab)).is_empty());
                assert!(!d.build_agent_rows().iter().any(|row| row.entry.tab == id));
                assert_eq!(d.selected_browser_ticket(), Some(default), "Browser child stays open");
            }
            activity.foreground = Some(ForegroundHint { pid: 44, comm: "node".into(), script_hint: Some("pi".into()) });
            d.apply_activity("local", activity.clone(), cx);
            assert_eq!(d.default_browser_agent(&pin), None, "manual Pi is not pre-authorized");
            d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = Some("pi".into());
            assert_eq!(d.default_browser_agent(&pin), Some((44, "pi")));
            assert_eq!(d.default_browser_agent(&stale), None, "not after reconnect");
            d.open_split_browser(SplitAxis::Horizontal, window, cx);
            let next = d.browser_child(d.selected_browser_ticket().unwrap()).unwrap().view.clone();
            assert_eq!(next.read(cx).pending_local_agent(), Some((44, "pi")));
            assert!(!next.read(cx).local_agent_enabled(), "no initial page yet");
            activity.foreground.as_mut().unwrap().pid = 45;
            d.apply_activity("local", activity, cx);
            assert_eq!(next.read(cx).pending_local_agent(), None, "same agent type but changed PID");
            // Keep the actual pinned host binding but drive fallback frames without launching a renderer.
            d.service_browsers.launches = Some(vec![]);
            d.open_room_browser(window, cx);
            let standalone = d.browser_child(d.selected_browser_ticket().unwrap()).unwrap().view.clone();
            assert_eq!(standalone.read(cx).pending_local_agent(), Some((45, "pi")));
            standalone.update(cx, |view, cx| view.stop_local_agent(cx));
            assert_eq!(standalone.read(cx).pending_local_agent(), None, "Stop works on a blank page");
            d.open_room_browser(window, cx);
            (d.browser_child(d.selected_browser_ticket().unwrap()).unwrap().view.clone(), peer)
        }));
        cx.update(|window, app| {
            pending.update(app, |browser, cx| {
                browser.test_local_browser_commits(1, cx);
                browser.test_local_browser_frame(None, cx);
                assert_eq!(browser.pending_local_agent(), Some((45, "pi")), "loading frame cannot grant control");
                assert!(!browser.local_agent_enabled());
                browser.test_local_browser_frame(Some(1), cx);
                assert!(browser.local_agent_enabled(), "first settled page enables the exact pin");
                assert_eq!(browser.pending_local_agent(), None, "pending is consumed");
                browser.test_local_browser_frame(Some(2), cx);
                assert!(!browser.local_agent_enabled(), "same-URL reload revokes control");
                browser.test_local_browser_frame(Some(2), cx);
                assert!(!browser.local_agent_enabled(), "later frames never regrant");
            });
            let multiple = view.update(app, |d, cx| {
                d.open_room_browser(window, cx);
                d.browser_child(d.selected_browser_ticket().unwrap()).unwrap().view.clone()
            });
            multiple.update(app, |browser, cx| {
                assert!(browser.pending_local_agent().is_some());
                browser.test_local_browser_commits(2, cx);
                assert_eq!(browser.pending_local_agent(), None, "a second commit revokes before the first settled frame");
                browser.test_local_browser_frame(Some(2), cx);
                assert!(!browser.local_agent_enabled());
            });
            view.update(app, |d, _| d.bridge.remove_machine("local"));
            peer.abort();
        });
    }

    #[gpui::test]
    fn service_browser_agent_binding_requires_exact_connected_agent_run(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|_, app| {
            view.update(app, |d, _| {
                let (machine, tab) = d.service_browser_parent().unwrap();
                let mut parent = BrowserParent {
                    host: machine.profile.id.clone(),
                    run: (tab.id.clone(), tab.run_generation),
                    transport: machine.profile.transport.clone(),
                    pin: machine.profile.expected_host_id.clone(),
                };
                d.machines[0].conn_state = ConnectionState::Connecting;
                d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = Some("pi".into());
                assert_eq!(connected_agent_parent(&d.machines, &parent), None);
                d.machines[0].conn_state = ConnectionState::Connected {
                    host_id: "actual-host".into(), conn_id: 42, features: vec![],
                };
                assert_eq!(connected_agent_parent(&d.machines, &parent), Some(("actual-host", 42)));
                d.room_mut().unwrap().focused_tab_mut().unwrap().plugin_owned = true;
                assert_eq!(connected_agent_parent(&d.machines, &parent), None);
                d.room_mut().unwrap().focused_tab_mut().unwrap().plugin_owned = false;
                parent.run.1 += 1;
                assert_eq!(connected_agent_parent(&d.machines, &parent), None);
                parent.run.1 -= 1;
                d.room_mut().unwrap().focused_tab_mut().unwrap().closing = true;
                assert_eq!(connected_agent_parent(&d.machines, &parent), None);
                let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                tab.closing = false;
                tab.agent_profile = None;
                assert_eq!(connected_agent_parent(&d.machines, &parent), None);
            });
        });
    }

    #[gpui::test]
    fn service_browser_local_offline_denied_remote_and_parent_cleanup(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.service_browsers.launches = Some(Vec::new());
                let room = d.active_room_id.take();
                let enabled = |d: &Desktop| {
                    d.tab_add_rows()
                        .into_iter()
                        .find(|row| row.id == TabAddMenuItemId::Browser)
                        .unwrap()
                        .enabled
                };
                assert!(!enabled(d));
                d.active_room_id = room;
                let connected = std::mem::replace(
                    &mut d.machines[0].conn_state,
                    ConnectionState::Disconnected("test".into()),
                );
                assert!(!enabled(d));
                d.machines[0].conn_state = connected;
                for tab in &mut d.room_mut().unwrap().tabs {
                    tab.closing = true;
                }
                assert!(!enabled(d));
                for tab in &mut d.room_mut().unwrap().tabs {
                    tab.closing = false;
                }
                let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                let runtime =
                    std::mem::replace(&mut tab.runtime, TabRuntimeState::StoppedAfterReboot);
                assert!(enabled(d));
                d.open_split_browser(SplitAxis::Horizontal, window, cx);
                assert!(d.service_browsers.launches.as_ref().unwrap().is_empty());
                d.room_mut().unwrap().focused_tab_mut().unwrap().runtime = runtime;
                assert!(enabled(d));
                d.open_service_browser(window, cx);
                let (remote, services, mut stop) =
                    d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                assert!(!remote && services.is_empty());
                let tab = d.room().unwrap().focused_tab().unwrap();
                let (id, generation) = (tab.id.clone(), tab.run_generation);
                let mut inbox = HostBridge::new(&[]).take_inbox();
                d.handle_host_event(
                    "local",
                    None,
                    BridgeEvent::SessionExited {
                        session_id: id,
                        run_generation: generation,
                        room_id: d.active_room_id.clone().unwrap(),
                        exit_code: Some(0),
                    },
                    &mut inbox,
                    cx,
                );
                assert!(matches!(
                    stop.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed)
                ));
                d.room_mut().unwrap().focused_tab_mut().unwrap().runtime =
                    crate::tests::tab_rec(3, true).runtime;
                d.open_service_browser(window, cx);
                let (_, _, mut stop) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                d.room_mut()
                    .unwrap()
                    .focused_tab_mut()
                    .unwrap()
                    .run_generation += 1;
                d.prune_service_browsers();
                assert!(matches!(
                    stop.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed)
                ));
                d.machines[0].profile.transport = HostTransport::CloudMesh { cloud_origin: "https://cloud.example.com".into(), organization_id: "org".into(), machine_id: "fixture".into() };
                assert!(enabled(d));
                d.open_split_browser(SplitAxis::Horizontal, window, cx);
                assert!(d.active_overlay.is_none());
                assert_eq!(d.browser_split_axis(), Some(SplitAxis::Horizontal));
                let child = d.browser_child(d.selected_browser_ticket().unwrap()).unwrap();
                assert!(child.standalone.is_none() && child.pointer_connection.is_none());
                assert!(child.cli.is_none() && child.annotation_connection.is_none());
                let (remote, services, _) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                assert!(!remote && services.is_empty());
            })
        });
    }

    #[gpui::test]
    fn split_picker_browser_binds_exact_selected_pi_on_every_transport(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            let selected = crate::tests::tab_rec(3, true).id;
            for transport in [
                HostTransport::Local { sock_path: None },
                HostTransport::CloudMesh { cloud_origin: "https://cloud.invalid".into(), organization_id: "org".into(), machine_id: "host".into() },
            ] {
                d.machines[0].profile.transport = transport;
                for tab in &mut d.room_mut().unwrap().tabs { tab.agent_profile = Some("pi".into()); }
                assert!(d.room_mut().unwrap().select_tab_by_id(&selected));
                let (machine, parent) = d.service_browser_parent().unwrap();
                let expected = BrowserParent::from_tab(machine, parent);
                let local = matches!(expected.transport, HostTransport::Local { .. });
                for axis in [SplitAxis::Horizontal, SplitAxis::Vertical] {
                    d.service_browsers.launches = Some(Vec::new());
                    d.split_focused(axis);
                    assert!(d.split_picker_bounds().is_some());
                    d.finish_split(split_picker::Choice::Browser, window, cx);
                    assert!(d.active_overlay.is_none(), "no automatic discovery or consent dialog");
                    assert_eq!(d.browser_split_axis(), Some(axis));
                    let ticket = d.selected_browser_ticket().unwrap();
                    let child = d.browser_child(ticket).unwrap();
                    assert!(child.parent == expected);
                    assert!(child.standalone.is_none() && !child.top_tab && child.scope.is_none());
                    assert_eq!(child.view.read(cx).tools_parent.is_some(), local);
                    assert!(child.pointer_connection.is_none() && child.annotation_connection.is_none());
                    assert!(!child.view.read(cx).local_agent_enabled());
                    let (remote, services, mut stop) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                    assert!(!remote && services.is_empty());
                    assert!(d.test_launch_requests.is_empty());
                    d.stop_service_browser_run(&expected.host, &expected.run.0, expected.run.1);
                    assert!(d.browser_handle(ticket).is_none());
                    assert!(matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
                }
            }
        }));
    }

    #[gpui::test]
    fn split_shortcut_then_b_opens_the_selected_child_and_shows_annotate(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.service_browsers.launches = Some(Vec::new());
            d.focus_ctl.window_active = true;
            d.focus.focus(window);
            d.room_mut().unwrap().focused_tab_mut().unwrap().mode = ControlMode::Control;
            cx.notify();
        }));
        cx.run_until_parked();
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-d" } else { "ctrl-shift-d" });
        cx.update(|_, app| assert!(view.read(app).split_picker_bounds().is_some()));
        cx.simulate_keystrokes("b");
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            let (_, parent) = d.service_browser_parent().unwrap();
            let child = d.browser_child(d.selected_browser_ticket().unwrap()).unwrap();
            assert_eq!(child.parent.run, (parent.id.clone(), parent.run_generation));
            assert_eq!(d.browser_split_axis(), Some(SplitAxis::Horizontal));
            assert!(d.active_overlay.is_none());
        });
        assert!(cx.debug_bounds("browser-annotate").is_some());
    }

    #[gpui::test]
    fn split_picker_cancels_without_retargeting_when_anchor_changes(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.service_browsers.launches = Some(Vec::new());
            let original = d.room().unwrap().focused_tab_id().unwrap().to_owned();
            let other = crate::tests::tab_rec(1, true).id;
            let before = d.active_room_id.clone();
            let record = crate::tests::split_room_rec();
            let mut alternative = RoomView::from_record(&record,
                record.tabs.iter().map(|tab| TabView::from_record(tab, (80, 24))).collect());
            alternative.id = "rm_test_other".into();
            assert!(alternative.select_tab_by_id(&original));
            d.machines[0].rooms.push(alternative);
            for change in 0..4 {
                d.split_focused(SplitAxis::Horizontal);
                assert!(d.split_picker_bounds().is_some());
                match change {
                    0 => assert!(d.room_mut().unwrap().select_tab_by_id(&other)),
                    1 => d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation += 1,
                    2 => {
                        let ConnectionState::Connected { conn_id, .. } = &mut d.machines[0].conn_state else { panic!() };
                        *conn_id += 1;
                    }
                    _ => {
                        let generation = d.room().unwrap().focused_tab().unwrap().run_generation;
                        d.active_room_id = Some("rm_test_other".into());
                        d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation = generation;
                    }
                }
                assert!(d.split_picker_bounds().is_none());
                d.finish_split(split_picker::Choice::Browser, window, cx);
                assert!(d.active_overlay.is_none());
                assert!(d.service_browsers.launches.as_ref().unwrap().is_empty());
                assert!(d.service_browsers.active.is_empty());
                assert_eq!(d.notice.as_deref(), Some("Split parent changed. Open New split again."));
                d.active_room_id = before.clone();
                assert!(d.room_mut().unwrap().select_tab_by_id(&original));
            }
        }));
    }

    #[gpui::test]
    fn browser_divider_resizes_both_axes(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1200.), px(840.)));
        for (parked, axis) in [
            (false, SplitAxis::Horizontal), (false, SplitAxis::Vertical),
            (true, SplitAxis::Horizontal), (true, SplitAxis::Vertical),
        ] {
            cx.update(|window, app| view.update(app, |d, cx| {
                if parked && !d.child_modal_open() {
                    let room = d.room_mut().unwrap();
                    let id = room.tabs[2].id.clone();
                    assert!(room.select_tab_by_id(&id));
                    assert!(room.place_child(&id, true));
                    assert!(room.select_tab_by_id(&id));
                    assert!(d.child_modal_open());
                }
                d.service_browsers.launches = Some(Vec::new());
                d.open_split_browser(axis, window, cx);
                cx.notify();
            }));
            cx.run_until_parked();
            let bounds = cx.debug_bounds("browser-divider").unwrap();
            let canvas = cx.update(|_, app| view.read(app).layout.canvas);
            let delta = match axis {
                SplitAxis::Horizontal => f32::from(bounds.left()) - canvas.x - canvas.w,
                SplitAxis::Vertical => f32::from(bounds.top()) - canvas.y - canvas.h,
            };
            assert!(delta.abs() <= 1., "parked={parked}, {axis:?}, delta={delta}");
            let offset = |start: Point<Pixels>, delta| match axis {
                SplitAxis::Horizontal => point(start.x + px(delta), start.y),
                SplitAxis::Vertical => point(start.x, start.y + px(delta)),
            };
            let drag_move = |cx: &mut VisualTestContext, position| {
                cx.simulate_event(gpui::MouseMoveEvent {
                    position,
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                });
                cx.run_until_parked();
                cx.debug_bounds("browser-divider").unwrap().center()
            };
            for direction in [1., -1.] {
                let start = cx.debug_bounds("browser-divider").unwrap().center();
                cx.simulate_event(gpui::MouseDownEvent {
                    position: start,
                    button: MouseButton::Left,
                    ..Default::default()
                });
                let mut actual = start;
                for distance in [30., 60.] {
                    let expected = offset(start, direction * distance);
                    actual = drag_move(cx, expected);
                    assert!(
                        f32::from(actual.x - expected.x).abs() <= 1.
                            && f32::from(actual.y - expected.y).abs() <= 1.,
                        "parked={parked}, {axis:?}, direction={direction}, distance={distance}, actual={actual:?}, expected={expected:?}"
                    );
                }
                let panel = offset(actual, 30.);
                cx.simulate_event(gpui::MouseUpEvent {
                    position: panel,
                    button: MouseButton::Left,
                    ..Default::default()
                });
                cx.update(|_, app| assert!(view.read(app).service_browsers.divider_drag.is_none()));
                assert_eq!(drag_move(cx, panel), actual);
            }
        }
    }

    #[gpui::test]
    fn browser_pages_are_sidebar_siblings_and_cmd_shortcuts_preserve_parent(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1200.), px(840.)));
        let (first, page, parent) = cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            d.open_service_browser(window, cx);
            let first = d.selected_browser_ticket().unwrap();
            let (host, id, run) = d.active_tab_key().unwrap();
            (first, d.browser_child(first).unwrap().view.clone(), (host.to_owned(), id.to_owned(), run))
        }));
        cx.run_until_parked();
        assert!(cx.debug_bounds("browser-pages").is_none());
        assert!(cx.debug_bounds("browser-new-page").is_none());
        cx.update(|_, app| page.update(app, |p, cx| p.seed_page_title("  Page\n\u{202e} title  ", cx)));
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-shift-t cmd-t");
        cx.run_until_parked();

        let second = cx.update(|_, app| {
            let d = view.read(app);
            let second = d.selected_browser_ticket().unwrap();
            assert_ne!(first, second);
            let (machine, tab) = d.service_browser_parent().unwrap();
            assert_eq!(d.browser_rows(machine, tab), [(first, "Page title".into()), (second, "Browser".into())]);
            assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), 2);
            assert_eq!(d.browser_child(first).unwrap().view, page);
            second
        });
        assert_eq!(first, 1);
        let row = cx.debug_bounds("browser-tree:1").unwrap();
        cx.simulate_click(row.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, app| view.update(app, |d, cx| {
            assert_eq!(d.selected_browser_ticket(), Some(first));
            d.show_browser_child(first, Some(SplitAxis::Horizontal), window, cx);
        }));
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-w");
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.browser_child(first).is_none());
            assert!(d.browser_child(second).is_some());
            assert!(d.selected_browser_ticket().is_none());
        });

        assert_eq!(second, 2);
        let close = cx.debug_bounds("browser-child-close:2").unwrap();
        cx.simulate_click(close.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert!(d.browser_child(second).is_none());
            assert_eq!(d.active_tab_key(), Some((parent.0.as_str(), parent.1.as_str(), parent.2)));
            assert!(!d.test_tab_requests.iter().any(|r| matches!(r, TestTabRequest::Close(..) | TestTabRequest::CloseCascade { .. })));
            assert!(d.test_launch_requests.is_empty());
        });
    }

    #[gpui::test]
    fn browser_top_tabs_switch_parents_and_close_only_the_scoped_child(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1200.), px(840.)));
        let (first_parent, second_parent, groups, room, other) = cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            let first_parent = d.room().unwrap().focused_tab_id().unwrap().to_owned();
            let second_parent = crate::tests::tab_rec(1, true).id;
            let groups = d.room().unwrap().projected_groups();
            d.open_service_browser(window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(1));
            assert!(d.top_browser_rows(d.room().unwrap()).is_empty());
            d.assign_browser_tab(1, true);
            assert!(d.room_mut().unwrap().select_tab_by_id(&second_parent));
            d.open_service_browser(window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(2));
            assert_eq!(d.top_browser_rows(d.room().unwrap()), [(1, "Browser".into())]);
            d.assign_browser_tab(2, true);
            let room = d.active_room_id.clone().unwrap();
            let record = crate::tests::room_rec(2, vec![crate::tests::tab_rec(4, true)]);
            let tabs = record.tabs.iter().map(|tab| TabView::from_record(tab, (80, 24))).collect();
            d.machines[0].rooms.push(RoomView::from_record(&record, tabs));
            (first_parent, second_parent, groups, room, record.id)
        }));
        cx.run_until_parked();
        assert!(cx.debug_bounds("browser-workspace").is_some());
        cx.update(|_, app| assert!(view.read(app).terminal_layers.is_empty()));
        assert!(cx.debug_bounds("browser-modal-backdrop").is_none());
        let first = cx.debug_bounds("top-browser-tab:1").unwrap();
        cx.simulate_click(point(first.left() + px(4.), first.center().y), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(d.selected_browser_ticket(), Some(1));
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(first_parent.as_str()));
            assert!(d.browser_owns_input());
            assert!(!d.terminal_key_context());
        });
        let close = cx.debug_bounds("top-browser-close:2").unwrap();
        cx.simulate_click(close.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| view.update(app, |d, cx| {
            let key = RoomKey { host_id: d.active_host_id.clone(), room_id: room.clone() };
            assert!(d.top_browser_parent(&key, 2).is_none());
            assert_eq!(d.selected_browser_ticket(), Some(1));
            assert_eq!(d.top_browser_parent(&key, 1).as_ref(), Some(&first_parent));
            assert!(d.room().unwrap().tabs.iter().any(|tab| tab.id == second_parent));
            assert_eq!(d.room().unwrap().projected_groups(), groups);
            assert!(!d.test_tab_requests.iter().any(|r| matches!(r, TestTabRequest::Close(..) | TestTabRequest::CloseCascade { .. })));
            d.active_room_id = Some(other);
            assert!(d.top_browser_parent(&key, 1).is_none());
            assert!(d.selected_browser_ticket().is_none());
            let machine = d.active_machine().unwrap();
            assert!(d.room().unwrap().tabs.iter().all(|tab| d.browser_rows(machine, tab).is_empty()));
            cx.notify();
        }));
    }

    #[gpui::test]
    fn browser_shared_navigation_preserves_terminal_numbers_and_wraps(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        let modifier = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };
        cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            d.open_service_browser(window, cx);
            d.assign_browser_tab(1, true);
            d.open_service_browser(window, cx);
            d.assign_browser_tab(2, true);
            d.hide_browser(window, cx);
        }));
        cx.run_until_parked();
        for (key, group, ticket) in [
            (format!("{modifier}-1"), 0, None),
            ("ctrl-tab".into(), 1, None),
            ("ctrl-tab".into(), 1, Some(1)),
            ("ctrl-tab".into(), 1, Some(2)),
            ("ctrl-tab".into(), 0, None),
            ("ctrl-shift-tab".into(), 1, Some(2)),
            (format!("{modifier}-3"), 1, Some(1)),
            (format!("{modifier}-2"), 1, None),
        ] {
            cx.simulate_keystrokes(&key);
            cx.run_until_parked();
            cx.update(|_, app| {
                let d = view.read(app);
                assert_eq!(d.selected_browser_ticket(), ticket, "after {key}");
                assert_eq!(d.room().unwrap().selected_group, group, "after {key}");
                assert_eq!(d.browser_owns_input(), ticket.is_some());
            });
        }
    }

    #[gpui::test]
    fn browser_verified_native_focus_overrides_split_latch_not_ticket_or_overlay(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            d.open_split_browser(SplitAxis::Horizontal, window, cx);
        }));
        cx.run_until_parked();
        cx.update(|window, app| view.update(app, |d, cx| {
            assert_eq!(d.selected_browser_ticket(), Some(1));
            d.focus_split_terminal(window, cx);
            assert!(!d.browser_owns_input());
            d.browser_shortcut(1, BrowserShortcut::New, false, window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(1));
            d.browser_shortcut(1, BrowserShortcut::New, true, window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(2));
            assert_eq!(d.browser_split_axis(), Some(SplitAxis::Horizontal));
            d.browser_shortcut(1, BrowserShortcut::Close, true, window, cx);
            assert!(d.browser_child(1).is_some());
            assert_eq!(d.selected_browser_ticket(), Some(2));

            d.open_tab_add_menu(window, cx);
            assert!(d.active_overlay.is_some());
            d.browser_shortcut(2, BrowserShortcut::Close, true, window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(2));
            d.close_tab_add_menu(window);
            d.focus_split_terminal(window, cx);
            d.browser_shortcut(2, BrowserShortcut::Close, true, window, cx);
            assert!(d.browser_child(2).is_none());
            d.select_browser_child(1, window, cx);
            assert_eq!(d.browser_modal_ticket(), Some(1));
            d.browser_shortcut(1, BrowserShortcut::Close, true, window, cx);
            assert!(d.selected_browser_ticket().is_none());
            assert!(d.browser_child(1).is_some());
        }));
    }

    #[gpui::test]
    fn browser_page_limit_is_per_parent_and_releases_on_close(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.service_browsers.launches = Some(Vec::new());
            for _ in 0..MAX_BROWSER_CHILDREN_PER_PARENT {
                d.open_service_browser(window, cx);
            }
            let original = d.selected_browser_ticket().unwrap();
            d.open_service_browser(window, cx);
            assert_eq!(d.selected_browser_ticket(), Some(original));
            assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), MAX_BROWSER_CHILDREN_PER_PARENT);
            d.close_browser_child(original, window, cx);
            d.open_service_browser(window, cx);
            let replacement = d.selected_browser_ticket().unwrap();
            assert_ne!(replacement, original);
            assert!(d.room_mut().unwrap().select_tab_by_id(&crate::tests::tab_rec(1, true).id));
            d.open_service_browser(window, cx);
            let (machine, parent) = d.service_browser_parent().unwrap();
            assert_eq!(d.browser_rows(machine, parent).len(), 1);
        }));
    }

    #[gpui::test]
    fn service_browser_panel_tooltips_stay_in_toolbar_in_modal_and_split(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1000.), px(720.)));
        cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            d.open_service_browser(window, cx);
        }));
        cx.run_until_parked();

        for (mode_tooltip, next_split) in [
            ("agent-tooltip:Split", Some(SplitAxis::Horizontal)),
            ("agent-tooltip:Modal", None),
        ] {
            let toolbar = cx.debug_bounds("browser-panel-controls").unwrap();
            for (id, label) in [
                ("browser-panel-hide", "agent-tooltip:Hide browser"),
                ("browser-panel-close", "agent-tooltip:Close browser"),
                ("browser-panel-mode", mode_tooltip),
            ] {
                let button = cx.debug_bounds(id).unwrap();
                cx.simulate_mouse_move(button.center(), None, Modifiers::none());
                cx.run_until_parked();
                let tooltip = cx.debug_bounds(label).expect(label);
                assert!(tooltip.top() >= toolbar.top() && tooltip.bottom() <= toolbar.bottom(),
                    "{label}: {tooltip:?} outside toolbar row {toolbar:?}");
                assert!((tooltip.right() - button.left()).abs() < px(1.),
                    "{label}: tooltip is not immediately left of its button");
            }
            let mode = cx.debug_bounds("browser-panel-mode").unwrap().center();
            cx.simulate_click(mode, Modifiers::none());
            cx.run_until_parked();
            cx.update(|_, app| assert_eq!(view.read(app).browser_split_axis(), next_split));
        }
    }

    #[gpui::test]
    fn service_browser_modal_backdrop_and_close_shortcuts_minimize(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.simulate_resize(size(px(1000.), px(720.)));
        let (ticket, browser, mut stopped, parent) = cx.update(|window, app| view.update(app, |d, cx| {
            window.activate_window();
            d.service_browsers.launches = Some(Vec::new());
            d.open_service_browser(window, cx);
            let ticket = d.selected_browser_ticket().unwrap();
            let browser = d.browser_child(ticket).unwrap().view.clone();
            let (_, _, stopped) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
            let (host, id, run) = d.active_tab_key().unwrap();
            (ticket, browser, stopped, (host.to_owned(), id.to_owned(), run))
        }));
        cx.run_until_parked();

        let backdrop = cx.debug_bounds("browser-modal-backdrop").unwrap();
        let backdrop = point(backdrop.left() + px(1.), backdrop.center().y);
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Right, position: backdrop, click_count: 1,
            modifiers: Modifiers::none(), first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Right, position: backdrop, click_count: 1,
            modifiers: Modifiers::none(),
        });
        cx.run_until_parked();
        cx.update(|_, app| assert_eq!(view.read(app).selected_browser_ticket(), Some(ticket)));

        cx.simulate_click(backdrop, Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, app| view.update(app, |d, cx| {
            assert_eq!(d.selected_browser_ticket(), None);
            assert!(d.active_overlay.is_none(), "backdrop clicked through to settings");
            assert!(d.focus.is_focused(window));
            assert!(matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
            d.select_browser_child(ticket, window, cx);
        }));
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(d.selected_browser_ticket(), Some(ticket));
            assert_eq!(d.browser_child(ticket).unwrap().view, browser);
        });
        cx.run_until_parked();

        let ctrl_w = |is_held| KeyDownEvent { keystroke: Keystroke::parse("ctrl-w").unwrap(), is_held };
        cx.simulate_keystrokes("cmd-shift-w ctrl-shift-w ctrl-alt-w");
        cx.simulate_event(ctrl_w(true));
        cx.run_until_parked();
        cx.update(|_, app| assert_eq!(view.read(app).selected_browser_ticket(), Some(ticket)));

        let mode = cx.debug_bounds("browser-panel-mode").unwrap().center();
        cx.simulate_click(mode, Modifiers::none());
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-w");
        cx.run_until_parked();
        cx.update(|_, app| {
            let d = view.read(app);
            assert_eq!(d.selected_browser_ticket(), Some(ticket));
            assert_eq!(d.browser_split_axis(), Some(SplitAxis::Horizontal));
        });
        let mode = cx.debug_bounds("browser-panel-mode").unwrap().center();
        cx.simulate_click(mode, Modifiers::none());
        cx.run_until_parked();
        for chord in ["ctrl-w", "cmd-w"] {
            cx.simulate_keystrokes("ctrl-l"); // GPUI address input is focused, not the page.
            let w = |is_held| KeyDownEvent { keystroke: Keystroke::parse(chord).unwrap(), is_held };
            cx.simulate_event(w(false));
            cx.run_until_parked();
            cx.simulate_event(w(true));
            cx.run_until_parked();
            cx.update(|window, app| view.update(app, |d, cx| {
                assert_eq!(d.selected_browser_ticket(), None);
                assert_eq!(d.browser_child(ticket).unwrap().view, browser);
                assert_eq!(d.active_tab_key(), Some((parent.0.as_str(), parent.1.as_str(), parent.2)));
                assert!(d.test_tab_requests.is_empty());
                assert!(d.input_owner_repeat.contains("w"));
                assert!(d.focus.is_focused(window));
                assert!(matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
                d.select_browser_child(ticket, window, cx);
            }));
            cx.run_until_parked();
        }
        let close = cx.debug_bounds("browser-panel-close").unwrap().center();
        cx.simulate_click(close, Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| assert!(view.read(app).browser_child(ticket).is_none()));
        assert!(matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    }

    #[gpui::test]
    fn terminal_drop_preserves_split_browser_focus_and_annotation(cx: &mut TestAppContext) {
        use crate::file_drop::tests::integration::{activate, setup};
        use crate::tests::headless::observe_input;

        let (desktop, cx) = desktop(cx);
        activate(cx);
        let (browser, ticket, left, background, sent) = cx.update(|window, app| {
            desktop.update(app, |d, cx| {
                let (background, left, _) = setup(d);
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                d.service_browsers.launches = Some(Vec::new());
                d.open_split_browser(SplitAxis::Horizontal, window, cx);
                let ticket = d.selected_browser_ticket().unwrap();
                let browser = d.browser_child(ticket).unwrap().view.clone();
                (browser, ticket, left, background, observe_input(d))
            })
        });
        cx.run_until_parked();
        let comment_focus = cx.update(|window, app| {
            browser.update(app, |browser, cx| browser.seed_annotation_draft(window, cx))
        });
        cx.run_until_parked();

        cx.update(|window, app| {
            desktop.update(app, |d, cx| {
                assert!(d.browser_owns_input() && comment_focus.is_focused(window));
                let canvas = d.layout.canvas;
                d.on_platform_file_drop(
                    crate::file_drop::PlatformDropEvent::Hover {
                        x: canvas.x + 10.,
                        y: canvas.y + 10.,
                    },
                    window,
                    cx,
                );
                assert!(!d.handle_file_drop(&left, &["relative".into()], window, cx));
                assert!(!d.handle_file_drop(&background, &["/tmp/file".into()], window, cx));
                assert!(d.browser_owns_input() && comment_focus.is_focused(window));
                browser.read(cx).assert_annotation_draft();
                assert!(sent.borrow().is_empty());

                assert!(d.handle_file_drop(&left, &["/tmp/Drop fixture.png".into()], window, cx));
            })
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let d = desktop.read(app);
            assert_eq!(d.selected_browser_ticket(), Some(ticket));
            assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
            assert!(d.browser_owns_input() && comment_focus.is_focused(window));
            assert!(!d.terminal_has_keyboard());
            browser.read(app).assert_annotation_draft();
            assert_eq!(sent.borrow().as_slice(), &[b"/tmp/Drop\\ fixture.png".to_vec()]);
        });
    }

    #[gpui::test]
    fn drops_do_not_target_a_terminal_covered_by_browser(cx: &mut TestAppContext) {
        use crate::file_drop::{PlatformDropEvent, tests::integration::{activate, setup}};
        use crate::tests::headless::observe_input;

        let (desktop, cx) = desktop(cx);
        activate(cx);
        cx.update(|window, app| {
            desktop.update(app, |d, cx| {
                let (_, left, _) = setup(d);
                let sent = observe_input(d);
                d.service_browsers.launches = Some(Vec::new());
                d.open_service_browser(window, cx);
                assert!(d.browser_modal_ticket().is_some());
                let canvas = d.layout.canvas;
                d.on_platform_file_drop(
                    PlatformDropEvent::Started { drop_id: 1, x: canvas.x + 10., y: canvas.y + 10. },
                    window,
                    cx,
                );
                assert!(d.file_drop.pending_platform_drops.is_empty());
                assert!(!d.handle_file_drop(&left, &["/tmp/file".into()], window, cx));
                assert!(d.browser_owns_input());
                assert_eq!(d.room().unwrap().focused_tab_id(), Some(left.as_str()));
                assert!(sent.borrow().is_empty());
            });
        });
    }

    #[gpui::test]
    fn browser_annotation_survives_activation_toast_and_overlay_but_not_hiding(cx: &mut TestAppContext) {
        use ddg_agents_proto::terminal::{AgentState, AgentStatus};
        let (desktop, cx) = desktop(cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        let (browser, comment_focus) = cx.update(|window, app| desktop.update(app, |d, cx| {
            d.service_browsers.launches = Some(Vec::new());
            d.open_service_browser(window, cx);
            let ticket = d.selected_browser_ticket().unwrap();
            let browser = d.browser_child(ticket).unwrap().view.clone();
            assert!(d.render_browser_children(window, cx, false, false).is_some());
            let comment_focus = browser.update(cx, |browser, cx| {
                let focus = browser.seed_annotation_draft(window, cx);
                #[cfg(all(target_os = "macos", debug_assertions))]
                browser.test_native_surface();
                focus
            });
            (browser, comment_focus)
        }));
        cx.run_until_parked();

        cx.deactivate_window();
        cx.update(|window, app| desktop.update(app, |d, cx| {
            assert!(!window.is_window_active() && !d.focus_ctl.window_active);
            assert!(d.render_browser_children(window, cx, false, false).is_some());
            browser.read(cx).assert_annotation_draft();
        }));

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| desktop.update(app, |d, cx| {
            assert!(window.is_window_active() && d.focus_ctl.window_active);
            assert!(d.render_browser_children(window, cx, false, false).is_some());
            assert!(comment_focus.is_focused(window));
            browser.read(cx).assert_annotation_draft();

            let host = d.active_host_id.clone();
            let mut catalog = Catalog::empty("local");
            catalog.rooms.push(crate::tests::split_room_rec());
            let tab = &mut d.room_mut().unwrap().tabs[0];
            tab.agent_profile = Some("pi".into());
            let activity = TabActivity {
                tab_id: tab.id.clone(),
                run_generation: tab.run_generation,
                agent_status: Some(AgentStatus {
                    state: AgentState::Done, kind: None, progress: None, app: None,
                    title: None, msg: None, records: Vec::new(), status_ms: 0,
                }),
                foreground: None, activity_seq: 1, seen_seq: 0,
            };
            assert!(!d.tab_is_visible(&host, &activity.tab_id));
            d.notifications.notification_tracker.seed_subscription(&host, "local", &catalog, &[]);
            d.deliver_live_notification(&host, &activity, cx);
            cx.notify();
        }));
        cx.run_until_parked();
        cx.update(|window, app| {
            assert_eq!(desktop.read(app).notifications.in_app_notifications.cards.len(), 1);
            browser.read(app).assert_annotation_draft();
            #[cfg(all(target_os = "macos", debug_assertions))]
            assert!(browser.read(app).test_native_surface_visible());
            assert!(comment_focus.is_focused(window));
        });
        assert_eq!(cx.debug_bounds("in-app-notif-card").is_some(), !cfg!(all(target_os = "macos", debug_assertions)));

        cx.update(|window, app| desktop.update(app, |d, cx| {
            assert!(d.open_settings_modal(SettingsTab::Machines, window, cx));
        }));
        cx.run_until_parked();
        cx.update(|window, app| desktop.update(app, |d, cx| {
            browser.read(cx).assert_annotation_draft();
            #[cfg(all(target_os = "macos", debug_assertions))]
            assert!(!browser.read(cx).test_native_surface_visible());
            d.close_settings_modal(window, cx);
        }));
        cx.run_until_parked();
        cx.update(|window, app| desktop.update(app, |d, cx| {
            #[cfg(all(target_os = "macos", debug_assertions))]
            assert!(browser.read(cx).test_native_surface_visible());
            // An unrelated focus owner must not trigger an automatic page refocus.
            d.focus.focus(window);
            assert!(d.render_browser_children(window, cx, false, false).is_some());
            assert!(d.focus.is_focused(window));
            browser.read(cx).assert_annotation_draft();

            d.hide_browser(window, cx);
            assert!(!browser.read(cx).annotation_active());
            assert!(d.render_browser_children(window, cx, false, true).is_none());
        }));
        cx.run_until_parked();
        assert!(cx.debug_bounds("in-app-notif-card").is_some(), "the queued toast is shown again after annotation");
    }

    #[gpui::test]
    fn service_browser_panel_focus_hide_reopen_and_close_preserve_parent(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.service_browsers.launches = Some(Vec::new());
                let parent = d.active_tab_key().map(|(host, id, run)| (host.to_owned(), id.to_owned(), run));
                let original_count = d.room().unwrap().tabs.len();
                let has_children = |d: &Desktop| {
                    let (machine, tab) = d.service_browser_parent().unwrap();
                    d.has_browser_children(machine, tab)
                };
                assert!(!has_children(d));
                d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = Some("pi".into());
                let entry = d.build_agent_rows().into_iter()
                    .find(|row| row.entry.tab == parent.as_ref().unwrap().1).unwrap().entry;
                d.open_service_browser(window, cx);
                let ticket = d.service_browsers.selected.unwrap();
                assert!(has_children(d));
                assert_eq!(d.browser_split_axis(), None);
                assert!(d.browser_owns_input());
                let rows = d.sidebar_session_rows();
                let browser = rows.iter().find(|row| row.entry.browser == Some(ticket)).unwrap();
                assert_eq!(browser.entry.parent.as_ref(), Some(&entry.key));
                let root = rows.iter().find(|row| row.entry.key == entry.key).unwrap();
                assert_eq!(browser.depth, root.depth + 1);
                d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation += 1;
                assert!(!has_children(d));
                assert!(!d.browser_owns_input());
                d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation -= 1;
                assert!(d.render_browser_children(window, cx, false, false).is_some());
                assert_eq!(d.room().unwrap().tabs.len(), original_count);
                assert_eq!(d.active_tab_key(), parent.as_ref().map(|(host, id, run)| (host.as_str(), id.as_str(), *run)));

                d.hide_browser(window, cx);
                assert!(has_children(d));
                assert!(!d.browser_owns_input());
                assert!(d.render_browser_children(window, cx, false, false).is_none());
                d.show_browser_child(ticket, Some(SplitAxis::Vertical), window, cx);
                assert_eq!(d.browser_split_axis(), Some(SplitAxis::Vertical));
                assert!(d.browser_owns_input());
                assert_eq!(d.service_browsers.selected, Some(ticket));
                assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), 1);

                d.focus_split_terminal(window, cx);
                assert!(!d.browser_owns_input());
                assert!(d.render_browser_children(window, cx, false, false).is_some());
                assert!(d.focus.is_focused(window));
                d.focus_browser_panel(ticket, window, cx);
                assert!(d.browser_owns_input());
                assert!(!d.focus.is_focused(window));
                d.focus_split_terminal(window, cx);
                d.select_browser_child(ticket, window, cx);
                assert_eq!(d.browser_split_axis(), None);
                assert!(d.browser_owns_input());

                let room = d.active_room_id.take();
                assert!(!d.browser_owns_input());
                assert!(d.render_browser_children(window, cx, false, false).is_none());
                d.active_room_id = room;
                d.select_browser_child(ticket, window, cx);
                let (_, _, mut stop) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                d.close_browser_child(ticket, window, cx);
                assert!(!has_children(d));
                assert!(matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
            });
        });
    }

    fn open_cloud_standalone(d: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>) -> u64 {
        d.open_room_browser(window, cx);
        let ticket = d.selected_browser_ticket().unwrap();
        let child = d.browser_child(ticket).unwrap();
        assert!(child.standalone.is_some() && child.scope.is_none());
        assert!(d.active_overlay.is_none());
        assert_eq!(d.browser_split_axis(), None);
        let (remote, services, _) = d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
        assert!(!remote && services.is_empty());
        ticket
    }

    fn open_services(d: &mut Desktop, source: u64, window: &mut Window, cx: &mut Context<Desktop>) {
        let (parent, management) = d.service_browser_source(source).unwrap();
        d.manage_browser_services(source, &parent, management, window, cx);
    }

    fn show_catalog(d: &mut Desktop, source: u64, window: &mut Window, cx: &mut Context<Desktop>) -> u64 {
        let before = d.service_browsers.launches.as_ref().unwrap().len();
        open_services(d, source, window, cx);
        let ticket = d.service_browsers.ticket;
        let state = ConsentState::discovered(
            [8000, 4000]
                .into_iter()
                .map(|port| Service {
                    service_id: format!("svc_00000000-0000-4000-8000-{port:012}"),
                    protocol: "tcp".into(),
                    port,
                })
                .collect(),
            cx,
        );
        let consent = d
            .service_consent_mut(ticket)
            .expect("Cloud begins with consent, not launch");
        assert!(matches!(consent.state, ConsentState::Loading { .. }));
        assert!(consent.selected.is_empty());
        consent.state = state;
        assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), before);
        ticket
    }

    #[gpui::test]
    fn add_menu_opens_standalone_browser_without_discovery(cx: &mut TestAppContext) {
        use TabAddMenuItemId::*;

        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = desktop(cx);
        cx.update(|window, app| view.update(app, |d, cx| {
            d.service_browsers.launches = Some(Vec::new());
            let runtime = std::mem::replace(
                &mut d.room_mut().unwrap().focused_tab_mut().unwrap().runtime,
                TabRuntimeState::Exited { status: "done".into() },
            );
            assert!(d.service_browser_parent().is_none());
            let check = |d: &mut Desktop, window: &mut Window, cx: &mut Context<Desktop>| {
                d.open_tab_add_menu(window, cx);
                let rows = d.tab_add_rows();
                let footer = &rows[rows.len() - 4..];
                assert_eq!(
                    footer.iter().map(|row| &row.id).collect::<Vec<_>>(),
                    [&MoreLaunchOptions, &PluginCommands, &Browser, &AgentSettings],
                );
                assert!(footer[2].enabled);
                let Some(ActiveOverlay::TabAddMenu(menu)) = &mut d.active_overlay else {
                    panic!("expected add menu");
                };
                menu.present(rows);
                for key in ["end", "up", "enter"] {
                    d.tab_add_menu_key(&KeyDownEvent {
                        keystroke: Keystroke::parse(key).unwrap(),
                        is_held: false,
                    }, window, cx);
                }
                assert!(d.active_overlay.is_none());
                assert_eq!(d.browser_split_axis(), None);
                let ticket = d.selected_browser_ticket().unwrap();
                let started = d.browser_handle(ticket).unwrap();
                assert!(started.standalone.is_some());
                assert!(started.scope.is_none() && started.pointer_connection.is_none());
                let launches = d.service_browsers.launches.as_mut().unwrap();
                assert_eq!(launches.len(), 1);
                let (remote, services, _) = launches.pop().unwrap();
                assert!(!remote && services.is_empty());
                d.close_browser_child(ticket, window, cx);
            };
            check(d, window, cx);

            mesh_ui::service_browser_cloud_fixture(d, dir.path().into());
            d.room_mut().unwrap().focused_tab_mut().unwrap().runtime = runtime;
            assert!(d.service_browser_parent().is_some());
            check(d, window, cx);
        }));
    }

    #[gpui::test]
    fn service_browser_cloud_consent_cancel_order_and_stale_route(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = desktop(cx);
        let key = |key| KeyDownEvent {
            keystroke: Keystroke::parse(key).unwrap(),
            is_held: false,
        };
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.service_browsers.launches = Some(Vec::new());
                mesh_ui::service_browser_cloud_fixture(d, dir.path().into());
                d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = Some("pi".into());
                let (machine, tab) = d.service_browser_parent().unwrap();
                let cloud_parent = BrowserParent::from_tab(machine, tab);
                assert_eq!(connected_agent_parent(&d.machines, &cloud_parent), None);
                let source = open_cloud_standalone(d, window, cx);
                let (parent, _) = d.service_browser_source(source).unwrap();
                d.hide_browser(window, cx);
                d.manage_browser_services(source, &parent, false, window, cx);
                assert!(d.active_overlay.is_none(), "stale toolbar ticket must not discover");
                d.select_browser_child(source, window, cx);
                let ConnectionState::Connected { conn_id, .. } = &mut d.machines[0].conn_state else { panic!() };
                *conn_id += 1;
                d.manage_browser_services(source, &parent, false, window, cx);
                assert!(d.active_overlay.is_none(), "stale toolbar connection must not discover");
                d.room_mut().unwrap().focused_tab_mut().unwrap().run_generation += 1;
                let mut prior_run = parent;
                prior_run.connection.1 += 1;
                d.manage_browser_services(source, &prior_run, false, window, cx);
                assert!(d.active_overlay.is_none(), "stale toolbar parent run must not discover");
                show_catalog(d, source, window, cx);
                d.service_consent_key(&key("enter"), window, cx); // Cancel has initial focus.
                assert!(d.active_overlay.is_none());
                assert!(d.service_browsers.launches.as_ref().unwrap().is_empty());

                let ticket = show_catalog(d, source, window, cx);
                let ConsentState::Ready { choices } = &d.service_consent_mut(ticket).unwrap().state
                else {
                    panic!()
                };
                assert_eq!(
                    choices.iter().map(|c| c.service.port).collect::<Vec<_>>(),
                    [4000, 8000]
                );
                choices[1].focus.focus(window);
                d.service_consent_key(&key("space"), window, cx);
                d.toggle_service_choice(ticket, 0);
                d.service_consent_mut(ticket)
                    .unwrap()
                    .approve_focus
                    .focus(window);
                d.service_consent_key(&key("enter"), window, cx);
                let (remote, services, mut stop) =
                    d.service_browsers.launches.as_mut().unwrap().pop().unwrap();
                assert!(remote);
                assert_eq!(d.browser_split_axis(), None);
                assert_ne!(d.selected_browser_ticket(), Some(source));
                assert!(d.room_browser_available(source));
                assert_eq!(
                    services.iter().map(|s| s.port).collect::<Vec<_>>(),
                    [8000, 4000]
                );

                d.close_browser_child(d.selected_browser_ticket().unwrap(), window, cx);
                assert!(matches!(
                    stop.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed)
                ));
                d.select_browser_child(source, window, cx);
                let ticket = show_catalog(d, source, window, cx);
                d.toggle_service_choice(ticket, 0);
                let ConnectionState::Connected { conn_id, .. } = &mut d.machines[0].conn_state else { panic!() };
                *conn_id += 1;
                d.approve_service_browser(ticket, window, cx);
                assert!(d.active_overlay.is_none());
                assert!(d.notice.as_deref().unwrap().contains("connection changed"));
                assert!(d.service_browsers.launches.as_ref().unwrap().is_empty());

                // Even if a saved Remote record disappears, the attached Host view cannot discover services.
                let page = d.browser_child(source).unwrap().view.clone();
                page.update(cx, |page, cx| page.set_host_viewable(false, cx));
                let (parent, _) = d.service_browser_source(source).unwrap();
                d.manage_browser_services(source, &parent, false, window, cx);
                assert!(d.active_overlay.is_none());
            })
        });
    }

    #[gpui::test]
    fn service_browser_management_is_bound_to_dialog_and_launch(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = desktop(cx);
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, app| {
            view.update(app, |d, cx| {
                d.service_browsers.launches = Some(Vec::new());
                mesh_ui::service_browser_cloud_fixture(d, dir.path().into());
                let source = open_cloud_standalone(d, window, cx);
                let ticket = show_catalog(d, source, window, cx);
                d.toggle_service_choice(ticket, 0);
                let Some(ActiveOverlay::ServiceConsent(consent)) = &d.active_overlay else {
                    panic!()
                };
                let parent = consent.parent.parent.clone();
                let scope = consent.scope.clone();
                let target = d.current_browser_target(consent).unwrap();
                d.approve_service_browser(ticket, window, cx);
                let first = d.service_browsers.ticket;
                open_services(d, first, window, cx);
                let ticket = d.service_browsers.ticket;
                let consent = d.service_consent_mut(ticket).unwrap();
                assert!(consent.management && consent.source == first);
                d.dismiss_service_consent(window);
                d.select_browser_child(source, window, cx);
                open_services(d, source, window, cx);
                let fresh = d.service_browsers.ticket;
                let consent = d.service_consent_mut(fresh).unwrap();
                assert!(!consent.management && consent.source == source);
                assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), 1);
                d.dismiss_service_consent(window);

                d.start_service_browser(parent.clone(), Some((scope, target)), vec![], None, ParentBrowserMode::DefaultSplit, cx);
                let second = d.service_browsers.ticket;
                open_services(d, second, window, cx);
                let selected = d.service_browsers.ticket;
                let consent = d.service_consent_mut(selected).unwrap();
                assert!(consent.management && consent.source == second);
                d.revoke_browser_service(ticket, second, "stale dialog");
                d.revoke_browser_service(selected, first, "wrong launch");
                assert!(d.service_consent_mut(selected).unwrap().error.is_none());
                // The fixture has no writer; only an action for the selected launch reaches it.
                d.revoke_browser_service(selected, second, "current");
                assert_eq!(
                    d.service_consent_mut(selected).unwrap().error.as_deref(),
                    Some("Browser has closed")
                );
                d.machines[0].profile.expected_host_id = Some("wrong pin".into());
                d.revoke_browser_service(selected, second, "current");
                assert!(
                    d.service_consent_mut(selected)
                        .unwrap()
                        .error
                        .as_deref()
                        .unwrap()
                        .contains("parent connection changed")
                );
                d.prune_service_browsers();
                assert!(d.active_overlay.is_none());
                assert!(d.service_browsers.active.get(&parent.run).is_none());
                assert_eq!(d.service_browsers.launches.as_ref().unwrap().len(), 2);
            })
        });
    }

    #[gpui::test]
    fn service_browser_quit_waits_for_already_cancelled_cleanup(cx: &mut TestAppContext) {
        let (view, cx) = desktop(cx);
        cx.update(|_, app| {
            view.update(app, |d, _| {
                let (done, finished) = std::sync::mpsc::channel();
                let (stop, stopped) = oneshot::channel::<()>();
                let (cleaned, cleaned_up) = std::sync::mpsc::channel();
                d.bridge.cloud_runtime().spawn(async move {
                    let _ = stopped.await;
                    cleaned.send(()).unwrap();
                    drop(done);
                });
                d.service_browsers.finished.insert(1, finished);
                drop(stop);
                d.stop_all_service_browsers();
                assert!(cleaned_up.try_recv().is_ok());
            })
        });
    }
}
