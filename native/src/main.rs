mod widgets;
mod agent_launcher;
mod agent_list;
mod agent_modal;
mod attachment_paste;
mod config_watch;
mod cloud_settings;
mod desktop_hosts;
mod host_bridge;
mod mesh_ui;
mod recovery;
mod plugin_overlay;
use plugin_overlay::{PluginCall, PluginPalette, PluginOverlayState};
use crate::host_bridge::PluginConnection;
#[cfg(test)]
use plugin_overlay::{ActionRow, ActionTarget, ViewTarget};
use plugin_overlay::PluginReply;
mod icons;
mod layout;
mod machine_modal;
mod modal_input;
mod room_icon;
mod room_icon_ui;
mod room_list_cache;
mod runner_attach;
mod notifications;
mod platform_clipboard;
mod file_drop;
mod focus;
use focus::{FocusControlState, ScopedClaim, TabControl};
#[cfg(test)]
use focus::peek_release_allowed;
mod platform_ime;
mod settings_modal;
mod tab_add_menu;
mod terminal_canvas;
mod terminal_input;
mod terminal_interaction;
mod ui_scale;
mod update;
mod worktrees;
mod find_input;

use agent_launcher::{AgentLauncher, LaunchTarget};
use agent_list::{
    AgentEntry, Row, StatusGroup, VisibleAgentItem, build_agent_tree, format_relative_age,
    visible_agent_items,
};
use agent_modal::{AgentSettingsModal, PresetDetectionState};
use ddg_agents_proto::frame::MAX_PENDING;
use ddg_agents_proto::host::{
    Catalog, CascadeSkipReason, ChildCloseStatus, CloseTargetRef, ExecutorSpec,
    MAX_TABS_PER_ROOM, PaneNode, ResetNotice, RoomIconMeta, RoomId,
    RoomKind, RoomLayout, RoomRecord, RoomRepoRecord, RoomVisibility, SessionMoveTarget, SplitAxis,
    TabActivity, TabCreateParams, TabId, TabRecord, TabRuntimeState, TabSplitParams, WorktreeScope,
};
use ddg_agents_proto::id::{parse_session_id, sanitize_display_text};
use ddg_agents_proto::process_name::strip_bare_backup_title;
use ddg_agents_proto::terminal::{AgentState, CloseReason, ControlMode};
use ddg_agents_transport::{
    ConnectionState, DialErrorKind, HostProfile, HostTransport, HostsConfig, InstallProgress,
    TabStreamHandle,
};
use ddg_agents_transport::{
    agent::AgentsConfig,
    presets::find_agent_preset,
    programs::{
        ProgramDefinition, ProgramsConfig, is_interpreter_name, normalize_process_name,
        strip_script_extension,
    },
};
use ddg_agents_vt::{self as vt, Vt};
use find_input::{FindTarget, FindTextInput};
use gpui::{prelude::*, *};
use vt::terminal::{SearchHighlight, SearchStatus};
use host_bridge::{
    BridgeEvent, BridgeInbox, BridgeMessage, HostBridge, PresetConnection, QueuedMessage,
    TabCloseCascadeOutcome, TabFrame,
};
use icons::{AppAssets, Icon, icon};
use layout::{ SIDEBAR_PANE_MIN_HEIGHT, effective_sidebar_split_ratio, pane_header_height, pane_body_rect, scaled_pane_grid, usable_sidebar_split_height, TabDrag, TabDragPreview, PaneDrag};
use worktrees::{WorktreeCommand, WorktreeModal, WorktreeState};
#[cfg(test)]
use ddg_agents_proto::host::RepoWorktreesResult;
use ddg_agents_proto::rpc::RpcError;
use worktrees::{WorktreeReply, WorktreeTicket};
use layout::{
    DividerHit, NavDir, PaneRect, TabDragState,
};
use machine_modal::{MachineModal, MachineTab, ModalField, TestState};
use modal_input::ModalTextInput;
use room_icon_ui::{RoomEdit, RoomIcons, release_preview, room_badge};
use room_list_cache::{CachedRoomEntry, RoomListCacheStore};
use notifications::catalog_is_newer;
#[cfg(test)]
use notifications::PlatformEvent;
use file_drop::{DropInstallOutcome, PlatformDropEvent};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tab_add_menu::{
    TabAddMenu, TabAddMenuCommand, TabAddMenuItemId, TabAddMenuRow, compute_popover_origin, menu_rows,
};
use terminal_canvas::{BodyOptions, FontGrid, PaneCache};
use terminal_interaction::{
    InputTarget, MouseTarget, PendingPaste, ScrollAccumulator, TerminalMouseState, TerminalShortcut,
};
use ui_scale::{
    BASE_REM_PX, BASE_TERM_FONT_PX, NotificationPrefs, UiPrefs, UiScale, ZoomAction, font_grid, zoom_action,
};

use update::RemoteMachineUpdateState;
#[cfg(test)]
use update::UpdatePhase;
use settings_modal::{SettingsModal, SettingsTab};
use update::{BlockedCard, UPDATE_BANNER_HEIGHT, UpdateModal};

const TAB_BAR_HEIGHT_REM: f32 = 2.;
const RESET_BANNER_HEIGHT: f32 = 27.;
const SIDEBAR_COMPACT_MAX: f32 = 157.;
const PEEK_BANNER_HEIGHT: f32 = 49.;
const PANE_INSET: f32 = 1.;
static BUILTIN_PROGRAMS: LazyLock<ProgramsConfig> = LazyLock::new(ProgramsConfig::default);
const SPINNER_INTERVAL: Duration = Duration::from_millis(125);
const BRIDGE_BYTE_BUDGET: usize = 64 * 1024;
const BRIDGE_TIME_BUDGET: Duration = Duration::from_millis(2);
const BRIDGE_MESSAGE_BUDGET: usize = 128;
const BRIDGE_IMMEDIATE_MAX_BYTES: usize = 128;
const BRIDGE_IMMEDIATE_INTERVAL: Duration = Duration::from_millis(8);

pub(crate) fn perf_enabled() -> bool {
    static ENABLED: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("DDG_NATIVE_PERF").is_some_and(|v| v == "1"));
    #[cfg(test)]
    if TEST_PERF.get() {
        return true;
    }
    *ENABLED
}

#[cfg(test)]
thread_local! {
    static TEST_PERF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Default, Debug)]
struct PerfSample {
    drains: u64,
    empty_drains: u64,
    messages: u64,
    data_bytes: u64,
    budget_yields: u64,
    queue_depth_max: usize,
    queue_wait_us_sum: u128,
    queue_wait_us_max: u128,
    queued_samples: u64,
    desktop_renders: u64,
    spinner_renders: u64,
    sidebar_rebuilds: u64,
    notifies: BTreeMap<&'static str, u64>,
    panes: BTreeMap<u64, PanePerf>,
}

#[derive(Default, Debug)]
struct PanePerf {
    frames: u64,
    rows: usize,
    cells: usize,
    runs: usize,
    extract_us: u128,
    compose_us: u128,
    builds: u64,
    reshapes: usize,
    paints: u64,
}

thread_local! {
    static PERF: RefCell<PerfSample> = RefCell::default();
}

fn perf(record: impl FnOnce(&mut PerfSample)) {
    if perf_enabled() {
        PERF.with_borrow_mut(record);
    }
}

fn notify<T: 'static>(cx: &mut Context<T>, reason: &'static str) {
    perf(|p| *p.notifies.entry(reason).or_default() += 1);
    cx.notify();
}
const DISPLAY_TEXT_LIMIT: usize = 128;
const REMOTE_INSTALL_ACTION: &str = "Install Remotely and Connect";
const REMOTE_INSTALL_MISSING: &str = "ddg-host is not installed on the remote machine";

#[cfg(test)]
thread_local! {
    static TERMINAL_CHILD_COUNTS: std::cell::RefCell<HashMap<&'static str, usize>> = Default::default();
}

struct TabView {
    id: TabId,
    worktree_scope: Option<WorktreeScope>,
    agent_profile: Option<String>,
    parent: Option<(Option<String>, String)>,
    argv0: Option<String>,
    activity: Option<TabActivity>,
    pending_seen_seq: u64,
    name: Option<String>,
    title: String,
    resume: Option<ddg_agents_proto::host::TabResumeSummary>,
    cwd: Option<String>,
    plugin_owned: bool,
    run_generation: u64,
    runtime: TabRuntimeState,
    channel: Option<u32>,
    attaching: bool,
    attach_request: Option<u64>,
    early_frames: Vec<(u32, TabFrame)>,
    early_bytes: usize,
    mode: ControlMode,
    vt: Option<Vt>,
    surface: TerminalSurface,
    status: String,
    closing: bool,
    size: (u16, u16),
    server_size: (u16, u16),
    requested_size: Option<(u16, u16)>,
    control: TabControl,
}

impl TabView {
    fn record_name(rec: &TabRecord) -> Option<String> {
        rec.name.as_deref().and_then(|raw| short_name(raw, 80))
    }

    fn from_record(rec: &TabRecord, default_size: (u16, u16)) -> Self {
        Self {
            id: rec.id.clone(),
            worktree_scope: rec.worktree_scope.clone(),
            agent_profile: rec.agent_profile.clone(),
            parent: rec
                .parent_session_id
                .clone()
                .map(|id| (rec.parent_host_id.clone(), id)),
            argv0: match &rec.executor {
                ExecutorSpec::Command { argv, .. } => argv.first().cloned(),
                _ => None,
            },
            activity: None,
            pending_seen_seq: 0,
            name: Self::record_name(rec),
            title: rec.title.clone(),
            resume: rec.resume.clone(),
            cwd: rec.last_cwd.clone().or_else(|| rec.space_cwd.clone()),
            plugin_owned: rec.plugin_origin.is_some(),
            run_generation: rec.run_generation,
            runtime: rec.runtime.clone(),
            channel: None,
            attaching: false,
            attach_request: None,
            early_frames: Vec::new(),
            early_bytes: 0,
            mode: ControlMode::Readonly,
            vt: None,
            surface: TerminalSurface::default(),
            status: Self::runtime_status(&rec.runtime),
            closing: false,
            size: default_size,
            server_size: default_size,
            requested_size: None,
            control: TabControl::default(),
        }
    }

    fn display_title(&self, automatic_limit: usize) -> String {
        self.name.clone().unwrap_or_else(|| {
            sanitize_display_text(self.automatic_title().unwrap_or(&self.id), automatic_limit)
        })
    }

    fn automatic_title(&self) -> Option<&str> {
        let title = strip_bare_backup_title(&self.title);
        (!title.is_empty()).then_some(title)
    }

    fn unseen_sequence(&self) -> Option<u64> {
        self.activity
            .as_ref()
            .filter(|activity| {
                self.is_running()
                    && self.pending_seen_seq == 0
                    && activity.activity_seq > activity.seen_seq
            })
            .map(|activity| activity.activity_seq)
    }

    fn metadata_copy(&self) -> Self {
        Self {
            id: self.id.clone(),
            worktree_scope: self.worktree_scope.clone(),
            agent_profile: self.agent_profile.clone(),
            parent: self.parent.clone(),
            argv0: self.argv0.clone(),
            activity: self.activity.clone(),
            pending_seen_seq: 0,
            name: self.name.clone(),
            title: self.title.clone(),
            resume: self.resume.clone(),
            cwd: self.cwd.clone(),
            plugin_owned: self.plugin_owned,
            runtime: self.runtime.clone(),
            run_generation: self.run_generation,
            channel: None,
            attaching: false,
            attach_request: None,
            early_frames: Vec::new(),
            early_bytes: 0,
            mode: ControlMode::Readonly,
            vt: None,
            surface: TerminalSurface::default(),
            status: self.status.clone(),
            closing: false,
            size: self.size,
            server_size: self.server_size,
            requested_size: None,
            control: TabControl::default(),
        }
    }

    fn pty_id(&self) -> Option<u32> {
        match self.runtime {
            TabRuntimeState::Running { pty_id, .. } => Some(pty_id),
            _ => None,
        }
    }

    fn set_control_mode(&mut self, mode: ControlMode) {
        if self.mode != mode {
            self.surface.scroll.reset();
            self.requested_size = None;
            if mode == ControlMode::Control {
                self.surface.local_scroll_from_bottom = 0;
            }
            self.mode = mode;
        }
    }

    fn observe_control(&mut self, conn_id: u64, pty_id: u32, mode: ControlMode, epoch: Option<u64>) -> bool {
        if self.control.conn_id != Some(conn_id) || self.pty_id() != Some(pty_id)
            || epoch.is_some_and(|epoch| epoch < self.control.epoch)
        {
            return false;
        }
        self.control.observed = Some(mode);
        if let Some(epoch) = epoch {
            self.control.record_epoch(epoch);
        } else {
            self.control.unowned_after_epoch = Some(self.control.epoch.max(self.control.unowned_after_epoch.unwrap_or(0)));
        }
        if mode == ControlMode::Readonly || epoch.is_none() {
            self.set_control_mode(ControlMode::Readonly);
            return true;
        }
        false
    }

    fn begin_control_claim(&mut self, request: u64, conn_id: u64) {
        if let (Some(channel), Some(pty_id)) = (self.channel, self.pty_id()) {
            self.control.pending = Some(ScopedClaim {
                request, conn_id, pty_id, run_generation: self.run_generation, channel,
            });
        }
    }

    fn finish_control_claim(&mut self, request: u64, conn_id: u64, result: Result<u64, String>) -> Option<String> {
        let pending = self.control.pending?;
        if pending.request != request || pending.conn_id != conn_id || self.control.conn_id != Some(conn_id)
            || self.channel != Some(pending.channel) || self.pty_id() != Some(pending.pty_id)
            || self.run_generation != pending.run_generation || self.closing
        {
            return None;
        }
        self.control.pending = None;
        match result {
            Ok(epoch) if epoch != 0 && epoch >= self.control.epoch
                && (epoch > self.control.epoch || self.control.observed != Some(ControlMode::Readonly))
                && self.control.unowned_after_epoch.is_none_or(|floor| epoch > floor) => {
                self.control.record_epoch(epoch);
                self.control.observed = Some(ControlMode::Control);
                self.set_control_mode(ControlMode::Control);
                None
            }
            Ok(_) => None,
            Err(error) => Some(error),
        }
    }

    fn reconcile_size(&mut self, size: (u16, u16)) -> bool {
        if self.size != size {
            self.size = size;
            if let Some(vt) = &mut self.vt {
                vt.resize(size.0, size.1);
            }
        }
        if self.requested_size.unwrap_or(self.server_size) == size { return false; }
        self.requested_size = Some(size);
        true
    }

    fn runtime_status(runtime: &TabRuntimeState) -> String {
        match runtime {
            TabRuntimeState::Running { .. } => "Preparing to connect".into(),
            TabRuntimeState::Exited { status } => status.clone(),
            TabRuntimeState::StoppedAfterReboot => {
                "Stopped after reboot (not restarted automatically)".into()
            }
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.runtime, TabRuntimeState::Running { .. })
    }

    fn is_selectable(&self) -> bool {
        !self.closing
    }

    fn begin_attach(&mut self) -> bool {
        if self.is_running() && self.channel.is_none() && !self.attaching && !self.closing {
            self.attaching = true;
            self.mode = ControlMode::Readonly;
            self.control = TabControl::default();
            self.status = "Connecting".into();
            true
        } else {
            false
        }
    }

    fn attach_failed(&mut self, message: &str) {
        self.reset_attach();
        self.status = message.to_owned();
    }

    fn reset_attach(&mut self) {
        self.attaching = false;
        self.attach_request = None;
        self.early_frames.clear();
        self.early_bytes = 0;
    }

    fn buffer_frame(&mut self, channel: u32, frame: TabFrame) {
        // A stream can deliver first paint before its attach reply reaches the UI.
        if self.early_bytes > MAX_PENDING {
            return;
        }
        self.early_bytes += match &frame {
            TabFrame::Data(bytes) => bytes.len(),
            TabFrame::Resize(..) => 0,
            TabFrame::Close(reason) => reason.len(),
        } + std::mem::size_of::<(u32, TabFrame)>();
        if self.early_bytes <= MAX_PENDING {
            self.early_frames.push((channel, frame));
        } else {
            self.early_frames.clear();
        }
    }
}

fn accept_tab_attach(tab: Option<&mut TabView>, handle: &TabStreamHandle) -> Option<u32> {
    let Some(tab) = tab else {
        return Some(handle.channel);
    };
    tab.attaching = false;
    tab.attach_request = None;
    if tab.closing
        || handle.run_generation != tab.run_generation
        || !tab.is_running()
    {
        return Some(handle.channel);
    }

    let stale = tab
        .channel
        .replace(handle.channel)
        .filter(|&ch| ch != handle.channel);
    tab.run_generation = handle.run_generation;
    let superseded = tab.control.epoch > handle.control_epoch
        || tab.control.unowned_after_epoch.is_some_and(|floor| handle.control_epoch <= floor)
        || (tab.control.epoch == handle.control_epoch && tab.control.observed == Some(ControlMode::Readonly));
    tab.mode = if superseded { ControlMode::Readonly } else { handle.mode };
    tab.control.record_epoch(handle.control_epoch);
    tab.size = (handle.cols, handle.rows);
    tab.server_size = tab.size;
    tab.requested_size = None;
    tab.status = "Running".into();
    tab.vt = Vt::new(handle.cols, handle.rows).ok();
    tab.surface = TerminalSurface::default();
    stale
}

struct RoomView {
    id: RoomId,
    standard: bool,
    repo: Option<RoomRepoRecord>,
    active_scope: Option<WorktreeScope>,
    last_focused_tab: Vec<(Option<WorktreeScope>, TabId)>,
    tabs: Vec<TabView>,
    layout: RoomLayout,
    server_layout: RoomLayout,
    selected_group: usize,
    focused_tab_id: Option<TabId>,
    zoomed_tab_id: Option<TabId>,
    name: Option<String>,
    auto_name: String,
    icon: Option<RoomIconMeta>,
    icon_ack_seq: u64,
}

fn first_leaf(node: &PaneNode) -> &str {
    match node {
        PaneNode::Leaf { tab_id } => tab_id,
        PaneNode::Split { first, .. } => first_leaf(first),
    }
}

fn prune_closing_node(node: &PaneNode, tabs: &[TabView]) -> Option<PaneNode> {
    match node {
        PaneNode::Leaf { tab_id } => (!tabs.iter().any(|tab| tab.id == *tab_id && tab.closing))
            .then(|| node.clone()),
        PaneNode::Split { axis, ratio_bp, first, second } => {
            match (prune_closing_node(first, tabs), prune_closing_node(second, tabs)) {
                (Some(first), Some(second)) => Some(PaneNode::Split {
                    axis: *axis,
                    ratio_bp: *ratio_bp,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (survivor, None) | (None, survivor) => survivor,
            }
        }
    }
}

impl RoomView {
    fn from_record(rec: &RoomRecord, tabs: Vec<TabView>) -> Self {
        let mut layout = rec
            .layout
            .clone()
            .unwrap_or_else(|| RoomLayout::default_for_tabs(&rec.tabs));
        layout.reconcile(&tabs.iter().map(|tab| tab.id.clone()).collect::<Vec<_>>());
        Self {
            id: rec.id.clone(),
            tabs,
            standard: rec.kind == RoomKind::Standard && rec.visibility == RoomVisibility::Visible,
            repo: rec.repo.clone(),
            active_scope: None,
            last_focused_tab: Vec::new(),
            server_layout: layout.clone(),
            layout,
            selected_group: 0,
            focused_tab_id: None,
            zoomed_tab_id: None,
            name: rec.name.clone(),
            auto_name: rec.auto_name.clone(),
            icon: rec.icon.as_ref().filter(|meta| room_icon::valid_meta(meta)).cloned(),
            icon_ack_seq: 0,
        }
    }

    fn active_group(&self) -> Option<&PaneNode> {
        self.layout.groups.get(self.selected_group).filter(|group| self.in_active_scope(group))
    }

    fn in_active_scope(&self, group: &PaneNode) -> bool {
        self.tabs.iter().find(|tab| tab.id == first_leaf(group))
            .is_some_and(|tab| tab.worktree_scope == self.active_scope)
    }

    fn remember_focus(&mut self) {
        if let Some(id) = self.focused_tab_id().map(str::to_owned) {
            self.last_focused_tab.retain(|(scope, _)| *scope != self.active_scope);
            self.last_focused_tab.push((self.active_scope.clone(), id));
        }
    }

    fn select_scope(&mut self, scope: Option<WorktreeScope>) {
        if self.active_scope != scope {
            self.remember_focus();
            self.active_scope = scope;
            self.selected_group = 0;
            self.focused_tab_id = None;
            self.zoomed_tab_id = None;
            if let Some(id) = self.last_focused_tab.iter()
                .find(|(scope, _)| *scope == self.active_scope).map(|(_, id)| id.clone())
            {
                self.select_tab_in_scope(&id);
            }
        }
        self.ensure_selectable_focus();
    }

    fn select_tab_in_scope(&mut self, id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == id && tab.worktree_scope == self.active_scope)
            && self.select_tab_by_id(id)
    }

    fn is_tab_closing(&self, tab_id: &str) -> bool {
        self.tabs.iter().any(|tab| tab.id == tab_id && tab.closing)
    }

    fn is_selectable(&self) -> bool {
        // Pending closes still have catalog tabs until the host confirms removal.
        self.tabs.is_empty() || self.tabs.iter().any(TabView::is_selectable)
    }

    fn projected_groups(&self) -> Vec<(usize, PaneNode)> {
        self.layout.groups.iter().enumerate().filter_map(|(index, node)| {
            self.in_active_scope(node).then(|| prune_closing_node(node, &self.tabs))
                .flatten().map(|node| (index, node))
        }).collect()
    }

    fn projected_active_group(&self) -> Option<PaneNode> {
        prune_closing_node(self.active_group()?, &self.tabs)
    }

    fn select_projected_group(&mut self, projected_index: usize) -> bool {
        if let Some((raw_index, _)) = self.projected_groups().get(projected_index) {
            if self.selected_group != *raw_index {
                self.focused_tab_id = None;
                self.select_group(*raw_index);
            }
            true
        } else {
            false
        }
    }

    fn ensure_selectable_focus(&mut self) -> bool {
        if self.focused_tab_id().is_none() {
            let groups = self.projected_groups();
            if let Some((index, _)) = groups.iter().find(|(index, _)| *index > self.selected_group)
                .or_else(|| groups.last())
            {
                self.select_group(*index);
            }
        }
        self.repair_selection();
        self.focused_tab_id.is_some()
    }

    fn visible_tab_ids(&self) -> Vec<TabId> {
        let mut ids = Vec::new();
        if let Some(id) = self
            .zoomed_tab_id
            .as_ref()
            .filter(|id| Some(id.as_str()) == self.focused_tab_id())
        {
            ids.push(id.clone());
        } else if let Some(group) = self.projected_active_group() {
            group.leaf_ids(&mut ids);
        }
        ids
    }

    fn focused_tab_id(&self) -> Option<&str> {
        let group = self.projected_active_group()?;
        let id = self.focused_tab_id.as_deref().filter(|id| group.contains(id))
            .unwrap_or_else(|| first_leaf(&group));
        self.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.id.as_str())
    }

    fn focused_tab(&self) -> Option<&TabView> {
        let id = self.focused_tab_id()?;
        self.tabs.iter().find(|tab| tab.id == id)
    }

    fn focused_tab_mut(&mut self) -> Option<&mut TabView> {
        let id = self.focused_tab_id()?.to_owned();
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    fn select_tab_by_id(&mut self, tab_id: &str) -> bool {
        if self.is_tab_closing(tab_id) {
            return false;
        }
        let Some(index) = self
            .layout
            .groups
            .iter()
            .position(|group| group.contains(tab_id))
        else {
            return false;
        };
        let Some(scope) = self.tabs.iter().find(|tab| tab.id == tab_id).map(|tab| tab.worktree_scope.clone()) else {
            return false;
        };
        if self.active_scope != scope {
            self.remember_focus();
            self.active_scope = scope;
        }
        self.selected_group = index;
        self.focused_tab_id = Some(tab_id.to_owned());
        self.repair_selection();
        true
    }

    fn select_group(&mut self, index: usize) {
        self.selected_group = index.min(self.layout.groups.len().saturating_sub(1));
        self.repair_selection();
    }

    fn repair_selection(&mut self) {
        self.focused_tab_id = self.focused_tab_id().map(str::to_owned);
        if self.zoomed_tab_id != self.focused_tab_id || !self.is_active_group_split() {
            self.zoomed_tab_id = None;
        }
    }

    fn preserve_selection(&mut self, previous: &Self, focus: Option<&str>, siblings: &[TabId]) {
        self.selected_group = previous.selected_group;
        self.last_focused_tab = previous.last_focused_tab.iter().filter(|(scope, id)| {
            self.tabs.iter().any(|tab| tab.id == *id && tab.worktree_scope == *scope)
        }).cloned().collect();
        self.active_scope = previous.active_scope.clone().filter(|scope| {
            self.repo.as_ref().is_some_and(|repo| repo.id == scope.repo_id)
        });
        if previous.active_scope.is_some()
            && focus.is_some_and(|id| self.tabs.iter().any(|tab| tab.id == id && tab.worktree_scope.is_none()))
        {
            self.active_scope = None;
        }
        self.focused_tab_id = None;
        if !focus.is_some_and(|id| self.select_tab_in_scope(id))
            && !siblings.iter().any(|id| self.select_tab_in_scope(id))
        {
            self.ensure_selectable_focus();
        }
        self.zoomed_tab_id.clone_from(&previous.zoomed_tab_id);
        self.repair_selection();
    }

    fn is_active_group_split(&self) -> bool {
        matches!(self.projected_active_group(), Some(PaneNode::Split { .. }))
    }

    fn restore_server_layout(&mut self) {
        let focus = self.focused_tab_id().map(str::to_owned);
        self.layout.clone_from(&self.server_layout);
        if !focus.is_some_and(|id| self.select_tab_in_scope(&id)) {
            self.ensure_selectable_focus();
        }
    }

    fn label(&self) -> String {
        sanitize_display_text(
            self.name.as_deref().unwrap_or(&self.auto_name),
            DISPLAY_TEXT_LIMIT,
        )
    }
}

struct MachineView {
    profile: HostProfile,
    conn_state: ConnectionState,
    installing_progress: Option<InstallProgress>,
    install_req_id: Option<u64>,
    install_refusal: Option<String>,
    remote_update: RemoteMachineUpdateState,
    connected_host_id: Option<String>,
    catalog_seq: Option<u64>,
    cached_host_id: Option<String>,
    cached_rooms: Vec<CachedRoomEntry>,
    rooms: Vec<RoomView>,
    background: Vec<(RoomId, TabView)>,
    update_confirm: bool,
    collapsed: bool,
    reset_notice: Option<ResetNotice>,
    dismissed_notice_ids: HashSet<String>,
}

impl MachineView {
    fn new(profile: HostProfile) -> Self {
        Self {
            profile,
            conn_state: ConnectionState::Connecting,
            installing_progress: None,
            install_req_id: None,
            install_refusal: None,
            remote_update: RemoteMachineUpdateState::default(),
            connected_host_id: None,
            catalog_seq: None,
            cached_host_id: None,
            cached_rooms: Vec::new(),
            rooms: Vec::new(),
            background: Vec::new(),
            update_confirm: false,
            collapsed: false,
            reset_notice: None,
            dismissed_notice_ids: HashSet::new(),
        }
    }

    fn is_connected(&self) -> bool {
        matches!(self.conn_state, ConnectionState::Connected { .. })
    }

    fn notification_tab(&self, id: &str) -> Option<(&str, Option<&str>, &TabView, bool)> {
        self.rooms
            .iter()
            .find_map(|room| {
                let tab = room.tabs.iter().find(|tab| tab.id == id)?;
                Some((room.id.as_str(), room.name.as_deref(), tab, false))
            })
            .or_else(|| {
                let (room, tab) = self
                    .background
                    .iter()
                    .find(|(_, tab)| tab.id == id && tab.is_running())?;
                Some((room.as_str(), None, tab, true))
            })
    }

    fn lacks_activity(&self) -> bool {
        matches!(&self.conn_state, ConnectionState::Connected { features, .. }
            if !features.iter().any(|feature| feature == "agent_activity_v1"))
    }

    fn has_live_catalog(&self) -> bool {
        self.is_connected() && self.catalog_seq.is_some()
    }

    fn accepts_catalog(&self, conn_id: u64, seq: u64, catalog: &Catalog) -> bool {
        matches!(&self.conn_state, ConnectionState::Connected { host_id, conn_id: active, .. }
            if *active == conn_id && *host_id == catalog.host_id)
            && catalog_is_newer(self.catalog_seq, seq)
    }

    fn show_cached_room_list(&self) -> bool {
        !self.has_live_catalog() && matches!(self.conn_state,
            ConnectionState::Connecting | ConnectionState::Reconnecting { .. }
                | ConnectionState::Disconnected(_) | ConnectionState::Connected { .. })
    }

    fn sync_cached_rooms(&mut self, cache: &RoomListCacheStore) {
        let ConnectionState::Connected { host_id, .. } = &self.conn_state else { return };
        if !self.has_live_catalog() { return }
        let rooms: Vec<_> = self.rooms.iter().filter(|room| room.standard).take(room_list_cache::MAX_ROOMS)
            .map(|room| CachedRoomEntry::new(room.id.clone(), room.name.as_deref().unwrap_or(&room.auto_name)))
            .collect();
        if rooms.is_empty() {
            self.cached_rooms.clear();
            self.cached_host_id = None;
            cache.remove(&self.profile.id);
        } else if self.cached_rooms != rooms || self.cached_host_id.as_ref() != Some(host_id) {
            self.cached_rooms = rooms;
            self.cached_host_id = Some(host_id.clone());
            cache.upsert(&self.profile, host_id.clone(), self.cached_rooms.clone());
        }
    }

    fn status_dot_color(&self) -> u32 {
        match &self.conn_state {
            ConnectionState::Connected { .. } => 0x9ece6a,
            ConnectionState::Connecting
            | ConnectionState::Reconnecting { .. }
            | ConnectionState::HostNotInstalled(_)
            | ConnectionState::ProtocolIncompatible { .. } => 0xe5c07b,
            ConnectionState::HostKeyMismatch(_) | ConnectionState::AuthRequired(_) => 0xe06c75,
            ConnectionState::Disconnected(_) => 0x606060,
        }
    }

    fn update_reset_notice(&mut self, notice: Option<ResetNotice>) {
        self.reset_notice =
            notice.filter(|notice| !self.dismissed_notice_ids.contains(&notice.notice_id));
    }

    fn dismiss_reset_notice(&mut self, notice_id: &str) {
        if self
            .reset_notice
            .as_ref()
            .is_some_and(|notice| notice.notice_id == notice_id)
        {
            self.dismissed_notice_ids.insert(notice_id.to_owned());
            self.reset_notice = None;
        }
    }
}

#[derive(Default)]
struct HostsConfigChanges {
    reconnect: Vec<HostProfile>,
    removed: Vec<String>,
    active_host_changed: bool,
}

impl HostsConfigChanges {
    fn discard_stale<T>(&self, target: &mut Option<T>, host: impl FnOnce(&T) -> &str) {
        if let Some(id) = target.as_ref().map(host)
            && (self.removed.iter().any(|removed| removed == id)
                || self.reconnect.iter().any(|profile| profile.id == id))
        {
            *target = None;
        }
    }
}

fn reconcile_hosts_config(
    machines: &mut Vec<MachineView>,
    default_host_id: &mut String,
    active_host_id: &mut String,
    active_room_id: &mut Option<RoomId>,
    cfg: HostsConfig,
) -> Option<HostsConfigChanges> {
    if *default_host_id == cfg.default_host_id && machines.iter().map(|m| &m.profile).eq(&cfg.hosts)
    {
        return None;
    }

    let mut changes = HostsConfigChanges::default();
    let fallback = (!cfg
        .hosts
        .iter()
        .any(|profile| profile.id == *active_host_id))
    .then(|| cfg.default_profile().id);
    let mut previous: HashMap<_, _> = machines
        .drain(..)
        .map(|m| (m.profile.id.clone(), m))
        .collect();
    machines.extend(cfg.hosts.into_iter().map(|profile| {
        let collapsed = match previous.remove(&profile.id) {
            Some(mut machine)
                if machine.profile.transport == profile.transport
                    && machine.profile.expected_host_id == profile.expected_host_id =>
            {
                if machine.profile.label != profile.label {
                    machine.profile.label = profile.label;
                }
                return machine;
            }
            old => old.is_some_and(|machine| machine.collapsed),
        };
        if profile.id == *active_host_id {
            *active_room_id = None;
        }
        changes.reconnect.push(profile.clone());
        let mut machine = MachineView::new(profile);
        machine.collapsed = collapsed;
        machine
    }));
    changes.removed = previous.into_keys().collect();
    *default_host_id = cfg.default_host_id;
    if let Some(id) = fallback {
        *active_room_id = machines
            .iter()
            .find(|m| m.profile.id == id)
            .and_then(|m| m.rooms.first())
            .map(|room| room.id.clone());
        *active_host_id = id;
        changes.active_host_changed = true;
    }
    Some(changes)
}

fn reset_backup_label(notice: &ResetNotice) -> String {
    let basename = notice
        .backup_file
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    sanitize_display_text(basename, 128)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RoomKey {
    host_id: String,
    room_id: RoomId,
}





type TabSelection<'a> = (&'a str, &'a str, u64);

struct ExternalInputIndicator {
    host_id: String,
    tab_id: TabId,
    run_generation: u64,
    label: String,
    expires_at: Instant,
}

impl ExternalInputIndicator {
    const DURATION: Duration = Duration::from_secs(3);

    fn new(
        now: Instant,
        active: Option<TabSelection<'_>>,
        target: TabSelection<'_>,
        from_host_id: &str,
        is_remote: bool,
        machines: &[MachineView],
    ) -> Option<Self> {
        if active != Some(target) {
            return None;
        }
        let (host_id, tab_id, run_generation) = target;
        let label = if is_remote {
            let source = machines
                .iter()
                .find(|m| m.profile.expected_host_id.as_deref() == Some(from_host_id))
                .or_else(|| {
                    machines
                        .iter()
                        .find(|m| m.connected_host_id.as_deref() == Some(from_host_id))
                });
            let label = source
                .map(|m| sanitize_display_text(&m.profile.label, DISPLAY_TEXT_LIMIT))
                .filter(|label| !label.trim().is_empty() && parse_session_id(label).is_err());
            format!("Remote input · {}", label.as_deref().unwrap_or("Remote"))
        } else {
            "External input".into()
        };
        Some(Self {
            host_id: host_id.to_owned(),
            tab_id: tab_id.to_owned(),
            run_generation,
            label,
            expires_at: now + Self::DURATION,
        })
    }

    fn label_at(&self, now: Instant, active: Option<TabSelection<'_>>) -> Option<&str> {
        (now < self.expires_at
            && active == Some((&self.host_id, &self.tab_id, self.run_generation)))
        .then_some(self.label.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabKey {
    host_id: String,
    room_id: RoomId,
    tab_id: TabId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameTarget {
    Room(RoomKey),
    Tab(TabKey),
}

struct RenameModalState {
    target: RenameTarget,
    saving: bool,
    pending_req_id: Option<u64>,
    error: Option<String>,
    room_edit: Option<Box<RoomEdit>>,
}

impl RenameModalState {
    fn new(target: RenameTarget) -> Self {
        Self { target, saving: false, pending_req_id: None, error: None, room_edit: None }
    }
}

#[derive(PartialEq, Eq)]
enum PendingCloseMode {
    Cascade,
    DirectPeek,
}

#[derive(PartialEq, Eq)]
enum PendingClosePhase {
    Requested,
    Refreshing,
    AwaitingCatalog,
}

struct PendingClose {
    mode: PendingCloseMode,
    host: String,
    identity: String,
    conn_id: u64,
    room: RoomId,
    tab_id: TabId,
    run_generation: u64,
    peek: bool,
    phase: PendingClosePhase,
}

impl PendingClose {
    fn refresh_pending(&self) -> bool {
        self.phase == PendingClosePhase::Refreshing
            || (self.phase == PendingClosePhase::Requested && self.mode == PendingCloseMode::DirectPeek)
    }

    fn refresh_failure_notice(&self) -> String {
        format!("Could not refresh the close status for session {}. Waiting for the next host catalog update.", self.tab_id)
    }

    fn matches_peek(&self, peek: &PeekState) -> bool {
        self.host == peek.host && self.room == peek.room && self.tab_id == peek.tab.id
            && self.run_generation == peek.tab.run_generation
    }
}

fn pending_target_running(close: &PendingClose, catalog: &Catalog) -> bool {
    catalog.rooms.iter().find(|room| room.id == close.room).is_some_and(|room| {
        room.tabs.iter().any(|tab| tab.id == close.tab_id && tab.run_generation == close.run_generation
            && matches!(tab.runtime, TabRuntimeState::Running { .. }))
    })
}

enum ActiveOverlay {
    MachineModal(Box<MachineModal>),
    RenameModal(RenameModalState),
    Worktree(Box<WorktreeModal>),
    TabAddMenu(TabAddMenu),
    AgentLauncher(AgentLauncher),
    PluginCommandPalette(PluginPalette<Desktop>),
    SettingsModal(Box<SettingsModal>),
}

struct AgentTooltip(String, f32);
impl Render for AgentTooltip {
    fn render(&mut self, _window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let tooltip = div()
            .px_1()
            .py_0p5()
            .rounded_sm()
            .max_w(px(self.1))
            .debug_selector(|| "agent-tooltip".into());
        #[cfg(test)]
        let tooltip = tooltip.debug_selector(|| format!("agent-tooltip:{}", self.0));
        tooltip
            .bg(rgb(0x313740))
            .text_color(rgb(0xf2f2f2))
            .text_xs()
            .child(self.0.clone())
    }
}

struct PeekState {
    host: String,
    room: RoomId,
    tab: TabView,
    claim: Option<Arc<host_bridge::PeekClaim>>,
}

fn peek_close_key(key: &str, primary: bool, mode: ControlMode) -> bool {
    (primary && key == "w") || (key == "escape" && mode == ControlMode::Readonly)
}

type SpinnerSlots = Rc<RefCell<Vec<(Bounds<Pixels>, ContentMask<Pixels>)>>>;

struct SpinnerClock {
    slots: SpinnerSlots,
    painted: Arc<tokio::sync::Notify>,
    frame: usize,
}

impl Render for SpinnerClock {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        perf(|p| p.spinner_renders += 1);
        let slots = self.slots.clone();
        let painted = self.painted.clone();
        let angle = radians(self.frame as f32 * std::f32::consts::FRAC_PI_4);
        canvas(
            |_, _, _| (),
            move |_, _, window, cx| {
                if !slots.borrow().is_empty() {
                    painted.notify_one();
                }
                for (bounds, mask) in slots.borrow().iter() {
                    let center = bounds.center().scale(window.scale_factor());
                    let matrix = TransformationMatrix::unit()
                        .translate(center)
                        .rotate(angle)
                        .translate(center.negate());
                    window.with_content_mask(Some(mask.clone()), |window| {
                        let _ = window.paint_svg(
                            *bounds,
                            Icon::Spinner.path().into(),
                            matrix,
                            rgb(0x92b6ff).into(),
                            cx,
                        );
                    });
                }
            },
        )
        .absolute()
        .size_full()
    }
}

// GPUI invalidates ancestors of dirty views. Keep the spinner layer a sibling of
// the cached Desktop so a clock tick never enters Desktop::render or terminal layout.
struct DesktopWindow {
    desktop: Entity<Desktop>,
    spinner: Entity<SpinnerClock>,
}

impl DesktopWindow {
    fn new(desktop: Entity<Desktop>, cx: &App) -> Self {
        Self {
            spinner: desktop.read(cx).spinner.clone(),
            desktop,
        }
    }
}

impl Render for DesktopWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                AnyView::from(self.desktop.clone()).cached(StyleRefinement::default().size_full()),
            )
            .child(self.spinner.clone())
    }
}

struct TerminalSurface {
    id: u64,
    cache: PaneCache,
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    ime_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    scroll: ScrollAccumulator,
    local_scroll_from_bottom: u16,
    clear_primary_reference_on_return: bool,
}

impl Default for TerminalSurface {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            cache: PaneCache::default(),
            bounds: Rc::default(),
            ime_bounds: Rc::default(),
            scroll: ScrollAccumulator::default(),
            local_scroll_from_bottom: 0,
            clear_primary_reference_on_return: false,
        }
    }
}

impl TerminalSurface {
    fn viewport(&self, vt: &Vt, cell_h: f32) -> terminal_interaction::Viewport {
        terminal_interaction::Viewport::new(
            vt.size().1,
            vt.scrollbar(),
            self.bounds.get(),
            cell_h,
            self.local_scroll_from_bottom,
        )
    }

    fn update_vt(
        &mut self,
        vt: &mut Vt,
        cell_h: f32,
        writing: bool,
        update: impl FnOnce(&mut Vt),
    ) {
        if self.local_scroll_from_bottom == 0 && !self.clear_primary_reference_on_return {
            update(vt);
            return;
        }

        let alt = vt.alt_screen();
        let before = self.viewport(vt, cell_h);
        let local_only = before.vt_history == 0 && before.effective_from_bottom > 0;
        let pin_history = writing && local_only && !alt && vt.scrollbar().offset > 0;
        if pin_history {
            // Use the newest history row as a reference even when scrollback evicts pages.
            vt.scroll(-1);
        }
        update(vt);
        if alt != vt.alt_screen() {
            self.local_scroll_from_bottom = 0;
            if pin_history {
                // Ghostty keeps the primary viewport while the alternate screen is active.
                self.clear_primary_reference_on_return = true;
            } else if !vt.alt_screen()
                && std::mem::take(&mut self.clear_primary_reference_on_return)
            {
                vt.scroll_to_bottom();
            }
        } else if local_only {
            let reference = pin_history.then(|| {
                let history = terminal_interaction::history_rows(vt.scrollbar());
                vt.scroll_to_bottom();
                history
            });
            self.local_scroll_from_bottom = 0;
            let after = self.viewport(vt, cell_h);
            let delta = if let Some(history) = reference {
                history
                    .saturating_add(u64::from(after.first_visible_row))
                    .saturating_sub(u64::from(before.first_visible_row) + 1)
            } else {
                after.scrollbar.offset.saturating_sub(before.scrollbar.offset)
            };
            after.scroll(
                vt,
                &mut self.local_scroll_from_bottom,
                -(delta.min(isize::MAX as u64) as isize),
            );
        }
    }
}

fn settings_key(key: &str, m: Modifiers, mac: bool) -> bool {
    !m.alt
        && if mac {
            m.platform && !m.control && !m.shift && key == ","
        } else {
            m.control && !m.platform && m.shift && matches!(key, "," | "<")
        }
}

#[derive(Clone)]
struct ResolvedProgramIcon {
    key: String,
    tint: bool,
    tint_color: u32,
}

impl ResolvedProgramIcon {
    fn new(key: &str, program: Option<&ProgramDefinition>) -> Self {
        Self {
            key: key.into(),
            tint: program.is_some_and(|p| p.tint),
            tint_color: program
                .and_then(|p| p.color.as_deref()?.strip_prefix('#'))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .unwrap_or(0xc8ccd0),
        }
    }
}

#[derive(Clone)]
struct TabIdentity {
    name: SharedString,
    icon: ResolvedProgramIcon,
}

type TabLabels = HashMap<String, HashMap<TabId, TabIdentity>>;

fn short_name(raw: &str, limit: usize) -> Option<String> {
    let text = sanitize_display_text(raw, limit);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn process_arg_name(raw: &str, allow_login: bool) -> Option<String> {
    if raw.contains(['=', '@'])
        || raw.contains("://")
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let base = raw.rsplit(['/', '\\']).next()?;
    let name = normalize_process_name(raw)?;
    let login = allow_login
        && raw == base
        && base.starts_with('-')
        && ["zsh", "bash", "fish", "sh", "dash"].contains(&name.as_str());
    if (!login && (raw.starts_with('-') || base.starts_with('-')))
        || name.starts_with('-')
        || matches!(name.as_str(), "." | "..")
    {
        return None;
    }
    Some(name)
}

#[derive(Default)]
struct AgentUiCache {
    tree: OnceCell<Rc<Vec<Row>>>,
    tab_labels: RefCell<TabLabels>,
}

impl AgentUiCache {
    fn invalidate(&mut self) {
        self.tree.take();
        self.tab_labels.get_mut().clear();
    }
}

#[cfg(test)]
type TestInputSink = Box<dyn Fn(&str, u32, &[u8])>;

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum TestTabRequest {
    Close(String, TabId),
    CloseCascade { host: String, identity: String, parent: CloseTargetRef, peek: bool },
    Attach(String, RoomId, TabId),
    Detach(String, u32),
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum TestLaunchRequest {
    ShellTab(String, RoomId, Option<TabId>, (u16, u16)),
    ShellRoom(String, (u16, u16)),
    Agent(String, LaunchTarget, String, ddg_agents_transport::agent::ResolvedAgent),
}

struct FindSession {
    target: FindTarget,
    input: Entity<FindTextInput>,
    focus: FocusHandle,
    highlights: Option<Rc<[SearchHighlight]>>,
    status: String,
    auto_select: bool,
    pending_navigation: Option<bool>,
    scheduled: bool,
}

type FindFrame = Rc<Cell<Option<tokio::sync::oneshot::Sender<()>>>>;



struct Desktop {
    #[cfg(test)]
    test_launch_requests: Vec<TestLaunchRequest>,
    #[cfg(test)]
    test_input_sink: Option<TestInputSink>,
    #[cfg(test)]
    test_paste_reader: Option<fn() -> platform_clipboard::ClipboardRead>,
    #[cfg(test)]
    test_tab_requests: Vec<TestTabRequest>,
    scale: ui_scale::UiScaleState,
    notifications: notifications::NotificationState,
    assets: AppAssets,
    agents: AgentsConfig,
    agent_error: Option<String>,
    programs: ProgramsConfig,
    programs_warned: bool,
    peek: Option<PeekState>,
    plugins: PluginOverlayState,
    focus_ctl: FocusControlState,
    recovery: recovery::RecoveryState,
    terminal_input: Option<Entity<terminal_input::TerminalInput>>,
    find: Option<FindSession>,
    find_frame: Option<FindFrame>,
    rename_input: Option<Entity<ModalTextInput>>,
    worktrees: WorktreeState,
    next_rename_modal_id: u64,
    room_icons: RoomIcons,
    terminal_mouse: Option<TerminalMouseState>,
    terminal_pointer: Point<Pixels>,
    terminal_autoscroll: Option<Task<()>>,
    pending_paste: Option<PendingPaste>,
    pending_attachment: Option<attachment_paste::PendingAttachment>,
    attachment_confirmation_keys: attachment_paste::ConfirmationKeys,
    swallow_paste_enter_repeat: bool,
    hovered_agent: Option<String>,
    collapsed_agent_parents: HashSet<String>,
    agent_age_task: Option<Task<()>>,
    agent_ui: AgentUiCache,
    spinner: Entity<SpinnerClock>,
    spinner_slots: SpinnerSlots,
    spinner_task: Option<Task<()>>,
    _bridge_task: Task<()>,
    _perf_task: Option<Task<()>>,
    external_input_expiry: Option<Task<()>>,
    icon: Arc<Image>,
    default_host_id: String,
    machines: Vec<MachineView>,
    mesh_ui: mesh_ui::MeshUi,
    room_list_cache: RoomListCacheStore,
    hosts_path: Option<PathBuf>,
    active_host_id: String,
    active_room_id: Option<RoomId>,
    pending_select: Option<(RoomKey, TabId)>,
    active_overlay: Option<ActiveOverlay>,
    pending_closes: HashMap<String, PendingClose>,
    tab_add_anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    tab_add_agent_scroll: ScrollHandle,
    tab_add_panel_scroll: ScrollHandle,
    tab_add_scroll_selected: bool,
    input_owner_repeat: HashSet<String>,
    #[cfg(test)]
    test_agents_path: Option<PathBuf>,
    preset_control: Option<PresetControl>,
    preset_connection: Option<PresetConnection>,
    update: update::UpdateState,

    hovered_room: Option<RoomKey>,
    hovered_machine: Option<String>,
    notice: Option<String>,
    external_input_indicator: Option<ExternalInputIndicator>,
    bridge: HostBridge,
    focus: FocusHandle,
    layout: layout::LayoutDragState,
    file_drop: file_drop::FileDropState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresetControl {
    Machine,
    Refresh,
    Add(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyRoute {
    Zoom(ZoomAction),
    UpdateCancel,
    UpdateClose,
    UpdateTrap,
    Machine,
    Settings,
    Rename,
    ResetNotice,
    Terminal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabAction {
    Add,
    NewRoom,
    Close,
    Rename,
    SplitHorizontal,
    SplitVertical,
    FocusDir(NavDir),
    ToggleZoom,
    Unsplit,
    Previous,
    Next,
    Number(usize),
}

impl TabAction {
    fn target(self, selected: usize, count: usize) -> Option<usize> {
        if count == 0 {
            return None;
        }
        match self {
            Self::Previous => Some((selected + count - 1) % count),
            Self::Next => Some((selected + 1) % count),
            Self::Number(n) if (1..=count).contains(&n) => Some(n - 1),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoomNavDir {
    Previous,
    Next,
}

fn nav_modifiers(m: Modifiers, mac: bool) -> bool {
    m.platform == mac && m.control != mac && m.shift && !m.alt && !m.function
}

fn room_nav_action(key: &str, m: Modifiers, mac: bool) -> Option<RoomNavDir> {
    match (key, nav_modifiers(m, mac)) {
        ("left", true) => Some(RoomNavDir::Previous),
        ("right", true) => Some(RoomNavDir::Next),
        _ => None,
    }
}

fn agent_nav_action(key: &str, m: Modifiers, mac: bool) -> Option<RoomNavDir> {
    match (key, nav_modifiers(m, mac)) {
        ("up", true) => Some(RoomNavDir::Previous),
        ("down", true) => Some(RoomNavDir::Next),
        _ => None,
    }
}

fn tab_action(key: &str, m: Modifiers, mac: bool) -> Option<TabAction> {
    use TabAction::*;
    let primary = m.platform == mac && m.control != mac;
    if m.alt || m.function {
        if m.alt && !m.function && !m.shift && primary {
            return Some(FocusDir(match key {
                "left" => NavDir::Left,
                "right" => NavDir::Right,
                "up" => NavDir::Up,
                "down" => NavDir::Down,
                _ => return None,
            }));
        }
        return None;
    }
    if m.control && !m.platform && key == "tab" {
        return Some(if m.shift { Previous } else { Next });
    }
    if !primary {
        return None;
    }
    match (key, m.shift) {
        ("n", false) => Some(NewRoom),
        ("t", false) => Some(Add),
        ("w", false) => Some(Close),
        ("r", true) => Some(Rename),
        ("d", shift) if shift != mac => Some(SplitHorizontal),
        ("d", true) if mac => Some(SplitVertical),
        ("e", true) if !mac => Some(SplitVertical),
        ("enter", true) => Some(ToggleZoom),
        ("u", true) => Some(Unsplit),
        // GPUI folds Shift into the punctuation on macOS.
        ("[" | "{", true) | ("{", false) => Some(Previous),
        ("]" | "}", true) | ("}", false) => Some(Next),
        (_, false) => match key.as_bytes() {
            [digit @ b'1'..=b'9'] => Some(Number(usize::from(*digit - b'0'))),
            _ => None,
        },
        _ => None,
    }
}

fn stable_elem_id(kind: &'static str, parts: &[&str]) -> ElementId {
    let mut hash = 0xcbf29ce484222325u64;
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hash = (hash ^ 0xff).wrapping_mul(0x100000001b3);
        }
        for byte in part.bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    ElementId::NamedInteger(kind.into(), hash)
}

fn running_background_tabs(catalog: &Catalog) -> impl Iterator<Item = (&RoomId, &TabRecord)> {
    catalog
        .rooms
        .iter()
        .filter(|room| room.id.starts_with("rm_bg_") && room.visibility == RoomVisibility::Hidden)
        .flat_map(|room| room.tabs.iter().map(move |tab| (&room.id, tab)))
        .filter(|(_, tab)| matches!(tab.runtime, TabRuntimeState::Running { .. }) && !matches!(
            &tab.plugin_origin, Some(ddg_agents_proto::plugin::PluginTabOrigin::ActionTui {
                mode: ddg_agents_proto::plugin::PluginTuiMode::Overlay, ..
            })
        ))
}

fn sync_machine_rooms(
    machine: &mut MachineView,
    catalog: &Catalog,
    active_host_id: &mut String,
    active_room_id: &mut Option<RoomId>,
    default_size: (u16, u16),
    pane_drag: &mut Option<PaneDrag>,
) -> Vec<u32> {
    let was_empty = machine.rooms.is_empty();
    let mut prev_rooms = HashMap::new();
    let mut prev_tabs = HashMap::new();
    let mut stale = Vec::new();
    for mut room in machine.rooms.drain(..) {
        let focus = room.focused_tab_id().map(str::to_owned);
        let mut siblings = Vec::new();
        if let Some(group) = room.projected_active_group() {
            group.leaf_ids(&mut siblings);
        }
        prev_tabs.extend(room.tabs.drain(..).map(|tab| (tab.id.clone(), tab)));
        prev_rooms.insert(room.id.clone(), (room, focus, siblings));
    }

    let mut has_visible_standard = false;
    machine.rooms = catalog
        .rooms
        .iter()
        .filter(|room| room.visibility != RoomVisibility::Hidden)
        .map(|room| {
            has_visible_standard |= room.kind == RoomKind::Standard;
            let tabs: Vec<_> = room
                .tabs
                .iter()
                .map(|rec| {
                    let Some(mut tab) = prev_tabs.remove(&rec.id) else {
                        return TabView::from_record(rec, default_size);
                    };
                    if rec.run_generation > tab.run_generation {
                        stale.extend(tab.channel.take());
                        let mut fresh = TabView::from_record(rec, default_size);
                        // An in-flight attach may already be for the new run on the server.
                        fresh.attaching = tab.attaching;
                        fresh.attach_request = tab.attach_request;
                        fresh.early_frames = tab.early_frames;
                        fresh.early_bytes = tab.early_bytes;
                        tab = fresh;
                    } else if rec.run_generation == tab.run_generation {
                        tab.name = TabView::record_name(rec);
                        tab.title.clone_from(&rec.title);
                        tab.resume.clone_from(&rec.resume);
                        tab.cwd = rec.last_cwd.clone().or_else(|| rec.space_cwd.clone());
                        tab.plugin_owned = rec.plugin_origin.is_some();
                        tab.runtime.clone_from(&rec.runtime);
                        if !tab.is_running() {
                            stale.extend(tab.channel.take());
                            tab.reset_attach();
                            if !tab.closing {
                                tab.status = TabView::runtime_status(&rec.runtime);
                            }
                        }
                    }
                    tab.worktree_scope.clone_from(&rec.worktree_scope);
                    tab
                })
                .collect();
            let mut current = RoomView::from_record(room, tabs);
            if let Some((previous, focus, siblings)) = prev_rooms.get(&room.id) {
                if pane_drag.as_ref().is_some_and(|drag| {
                    drag.host_id == machine.profile.id
                        && drag.room_id == room.id
                        && !drag.preserve_preview(&previous.layout, &mut current.layout)
                }) {
                    *pane_drag = None;
                }
                current.preserve_selection(previous, focus.as_deref(), siblings);
            } else {
                current.ensure_selectable_focus();
            }
            current
        })
        .collect();
    stale.extend(prev_tabs.into_values().filter_map(|tab| tab.channel));
    if pane_drag.as_ref().is_some_and(|drag| {
        drag.host_id == machine.profile.id
            && !machine.rooms.iter().any(|room| room.id == drag.room_id)
    }) {
        *pane_drag = None;
    }

    if has_visible_standard && let Some(notice) = machine.reset_notice.take() {
        machine.dismissed_notice_ids.insert(notice.notice_id);
    }
    if was_empty && !machine.rooms.is_empty() {
        machine.collapsed = false;
    }
    let host_id = &machine.profile.id;
    let current = active_room_id.as_ref()
        .and_then(|id| machine.rooms.iter().find(|room| room.id == *id));
    let first_selectable = machine.rooms.iter().find(|room| room.is_selectable());
    if active_host_id == host_id {
        if !current.is_some_and(RoomView::is_selectable) {
            *active_room_id = first_selectable.or(current).or_else(|| machine.rooms.first())
                .map(|room| room.id.clone());
        }
    } else if was_empty
        && active_room_id.is_none()
        && let Some(first) = first_selectable
    {
        active_host_id.clone_from(host_id);
        *active_room_id = Some(first.id.clone());
    }
    stale
}

const ICON_HOVER_GROUP: &str = "icon-control";
const MACHINE_HEADER_GROUP: &str = "machine-header";

fn icon_box(size: Pixels) -> Div {
    div()
        .size(size)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
}

fn hover_icon(kind: Icon, size_px: f32, color: u32) -> Svg {
    icon(kind, size_px, rgb(color)).group_hover(ICON_HOVER_GROUP, |s| s.text_color(rgb(0xffffff)))
}

impl Desktop {
    fn new(
        hosts_path: Option<PathBuf>,
        hosts: HostsConfig,
        assets: AppAssets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ui_prefs_path = UiPrefs::default_path();
        let prefs = ui_prefs_path
            .as_deref()
            .map(UiPrefs::load_or_default)
            .unwrap_or_default();
        let namespace = room_list_cache::config_namespace(hosts_path.as_deref());
        let bridge = HostBridge::new(&hosts.hosts);
        bridge.start_config_watcher(
            hosts_path.clone(),
            hosts.clone(),
            ui_prefs_path.clone(),
            prefs.clone(),
        );
        let (agents, agent_error) = match AgentsConfig::default_path()
            .ok()
            .map(|path| config_watch::load_agents_snapshot(&path))
        {
            Some(Ok(cfg)) => (cfg, None),
            Some(Err(err)) => (AgentsConfig::default(), Some(err)),
            None => (AgentsConfig::default(), None),
        };
        let mut desktop = Self::from_state(
            hosts,
            assets,
            (ui_prefs_path, prefs),
            (agents, agent_error),
            bridge,
            window,
            cx,
        );
        desktop.hosts_path = hosts_path;
        desktop.load_room_list_cache(
            ddg_agents_os::paths::state_dir().ok().map(|p| p.join("native/room-list-cache.json")),
            namespace,
        );
        desktop.mesh_refresh(cx);
        desktop.watch_mesh(cx);
        desktop
    }

    fn load_room_list_cache(&mut self, cache_path: Option<PathBuf>, config_namespace: String) {
        let profiles: Vec<_> = self.machines.iter().map(|m| m.profile.clone()).collect();
        let (store, mut cached) = RoomListCacheStore::open(cache_path, config_namespace, &profiles);
        self.room_list_cache = store;
        for machine in &mut self.machines {
            if let Some((host_id, rooms)) = cached.remove(&machine.profile.id) {
                machine.cached_host_id = Some(host_id);
                machine.cached_rooms = rooms;
            }
        }
    }

    fn from_state(
        hosts: HostsConfig,
        assets: AppAssets,
        (ui_prefs_path, prefs): (Option<PathBuf>, UiPrefs),
        (agents, agent_error): (AgentsConfig, Option<String>),
        mut bridge: HostBridge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let inbox = bridge.take_inbox();
        let bridge_task = Self::listen_bridge(inbox, window, cx);
        let perf_task = perf_enabled().then(|| {
            cx.spawn(async |_, cx| {
                let executor = cx.background_executor().clone();
                loop {
                    executor.timer(Duration::from_secs(1)).await;
                    let mut sample = PERF.with_borrow_mut(std::mem::take);
                    let panes = std::mem::take(&mut sample.panes);
                    eprintln!("ddg-native-perf {sample:?}");
                    for (pane, sample) in panes {
                        eprintln!("ddg-native-perf pane={pane} {sample:?}");
                    }
                }
            })
        });
        let spinner_slots = SpinnerSlots::default();
        let spinner = cx.new(|_| SpinnerClock {
            slots: spinner_slots.clone(),
            painted: Default::default(),
            frame: 0,
        });
        let active_host_id = hosts.default_profile().id;
        let ui_scale = UiScale::from_percent(prefs.ui_scale_pct);
        window.set_rem_size(px(ui_scale.rem_px()));
        cx.observe_window_activation(window, |this, window, cx| {
            let was_active = this.focus_ctl.window_active;
            this.focus_ctl.window_active = window.is_window_active();
            if !this.focus_ctl.window_active {
                if this.file_drop.pending_file_drop_delivery.as_ref().is_some_and(|drop| drop.activated) {
                    this.cancel_pending_file_drop(None);
                }
                this.cancel_tab_drag(window, cx);
                this.focus_ctl.focus_control = None;
                this.focus_ctl.startup_focus = false;
                this.pause_recovery();
                this.layout.sidebar_split_drag = None;
                this.cancel_terminal_mouse();
                this.pending_paste = None;
                this.cancel_attachment();
                this.terminal_input = None;
            } else {
                this.refresh_os_permission();
                let seq = this.focus_ctl.focus_seq;
                this.try_deliver_pending_file_drop(window, cx);
                if !was_active && this.focus_ctl.focus_seq == seq {
                    let view = cx.weak_entity();
                    window.on_next_frame(move |window, app| {
                        let _ = view.update(app, |this, cx| {
                            if this.focus_ctl.focus_seq == seq && this.focus.is_focused(window) {
                                this.record_focus_control();
                                this.ensure_selected_attached();
                                this.advance_focus_control();
                                cx.notify();
                            }
                        });
                    });
                }
            }
            this.mark_active_seen();
            notify(cx, "activation");
        })
        .detach();
        cx.observe_window_bounds(window, |this, _, cx| {
            this.cancel_terminal_mouse();
            if this.finish_sidebar_split_drag() {
                cx.notify();
            }
        })
        .detach();
        let this = Self {
            #[cfg(test)]
            test_input_sink: None,
            #[cfg(test)]
            test_paste_reader: None,
            #[cfg(test)]
            test_launch_requests: Vec::new(),
            #[cfg(test)]
            test_tab_requests: Vec::new(),
            assets,
            agents,
            agent_error,
            programs: BUILTIN_PROGRAMS.clone(),
            programs_warned: false,
            peek: None,
            plugins: plugin_overlay::load(),
            focus_ctl: FocusControlState::new(window.is_window_active()),
            recovery: Default::default(),
            terminal_input: None,
            find: None,
            find_frame: None,
            rename_input: None,
            worktrees: WorktreeState::default(),
            next_rename_modal_id: 0,
            room_icons: RoomIcons::default(),
            terminal_mouse: None,
            terminal_pointer: Point::default(),
            terminal_autoscroll: None,
            pending_paste: None,
            pending_attachment: None,
            attachment_confirmation_keys: Default::default(),
            swallow_paste_enter_repeat: false,
            hovered_agent: None,
            collapsed_agent_parents: HashSet::new(),
            agent_age_task: None,
            agent_ui: AgentUiCache::default(),
            spinner,
            spinner_slots,
            spinner_task: None,
            _bridge_task: bridge_task,
            _perf_task: perf_task,
            external_input_expiry: None,
            notifications: notifications::NotificationState::default(),
            scale: ui_scale::UiScaleState::new(ui_scale, prefs, ui_prefs_path, font_grid(window, ui_scale)),
            icon: Arc::new(Image::from_bytes(
                ImageFormat::Png,
                include_bytes!("../../assets/ddg-icon.png").to_vec(),
            )),
            default_host_id: hosts.default_host_id,
            machines: hosts.hosts.into_iter().map(MachineView::new).collect(),
            mesh_ui: mesh_ui::MeshUi::default(),
            room_list_cache: RoomListCacheStore::default(),
            hosts_path: None,
            active_host_id,
            active_room_id: None,
            pending_select: None,
            active_overlay: None,
            pending_closes: HashMap::new(),
            tab_add_anchor: Rc::default(),
            tab_add_agent_scroll: ScrollHandle::new(),
            tab_add_panel_scroll: ScrollHandle::new(),
            tab_add_scroll_selected: false,
            input_owner_repeat: HashSet::new(),
            #[cfg(test)]
            test_agents_path: None,
            preset_control: None,
            preset_connection: None,
            update: update::UpdateState::default(),

            hovered_room: None,
            hovered_machine: None,
            notice: None,
            external_input_indicator: None,
            bridge,
            focus: cx.focus_handle(),
            layout: layout::LayoutDragState::default(),
            file_drop: file_drop::FileDropState::default(),
        };
        this.focus.focus(window);
        cx.on_blur(&this.focus, window, |this, _, cx| {
            if this.pending_attachment.is_some() {
                this.cancel_attachment();
                cx.notify();
            }
        }).detach();
        this
    }

    fn should_drain_bridge_immediately(
        &self,
        message: &BridgeMessage,
        window_active: bool,
        pending: usize,
        since_drain: Option<Duration>,
    ) -> bool {
        if !window_active || pending != 0 || since_drain.is_some_and(|d| d < BRIDGE_IMMEDIATE_INTERVAL) {
            return false;
        }
        let BridgeMessage::Host(host, _, BridgeEvent::TabStream {
            tab_id, channel, frame: TabFrame::Data(bytes),
        }) = message else {
            return false;
        };
        (1..=BRIDGE_IMMEDIATE_MAX_BYTES).contains(&bytes.len())
            && self.bridge.is_current(message)
            && self.active_terminal_target().is_some_and(|(active_host, tab)| {
                active_host == host && &tab.id == tab_id && tab.channel == Some(*channel) && tab.vt.is_some()
            })
    }

    fn listen_bridge(mut inbox: BridgeInbox, window: &Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |desktop, cx| {
            let executor = cx.background_executor().clone();
            let mut next_frame = None;
            let mut last_drain: Option<Instant> = None;
            while let Some(first) = inbox.recv().await {
                // Let isolated terminal echoes reach the upcoming frame instead of waiting a frame to apply them.
                let immediate = (1..=BRIDGE_IMMEDIATE_MAX_BYTES).contains(&first.message.data_bytes())
                    && matches!(cx.update(|window, app| desktop.update(app, |this, _| {
                        this.should_drain_bridge_immediately(
                            &first.message, window.is_window_active(), inbox.len(),
                            last_drain.map(|last| last.elapsed()),
                        )
                    })), Ok(Ok(true)));
                if !immediate {
                    if next_frame.is_none() {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        if cx
                            .update(|window, _| {
                                window.on_next_frame(move |_, _| {
                                    let _ = tx.send(());
                                })
                            })
                            .is_err()
                        {
                            break;
                        }
                        next_frame = Some(rx);
                    }
                    // Occluded/minimized windows can stop producing frames. Keep the host
                    // state current without stacking up callbacks or polling an empty inbox.
                    let frame = next_frame.as_mut().unwrap();
                    tokio::select! {
                        _ = frame => next_frame = None,
                        _ = executor.timer(Duration::from_millis(32)) => {},
                    }
                }
                last_drain = Some(Instant::now());
                if !matches!(cx.update(|window, app| desktop.update(app, |this, cx| {
                    let was_renaming = matches!(this.active_overlay, Some(ActiveOverlay::RenameModal(_)));
                    this.drain(first, &mut inbox, window, cx);
                    if was_renaming && this.active_overlay.is_none() {
                        this.focus.focus(window);
                    }
                })), Ok(Ok(())))
                {
                    break;
                }
            }
        })
    }

    fn settings_modal(&self) -> Option<&SettingsModal> {
        match &self.active_overlay {
            Some(ActiveOverlay::SettingsModal(m)) => Some(m),
            _ => None,
        }
    }

    fn settings_modal_mut(&mut self) -> Option<&mut SettingsModal> {
        match &mut self.active_overlay {
            Some(ActiveOverlay::SettingsModal(m)) => Some(m),
            _ => None,
        }
    }

    fn any_machine_modal(&self) -> Option<&MachineModal> {
        match &self.active_overlay {
            Some(ActiveOverlay::MachineModal(m)) => Some(m),
            Some(ActiveOverlay::SettingsModal(s)) => s.machine_form.as_ref(),
            _ => None,
        }
    }

    fn any_machine_modal_mut(&mut self) -> Option<&mut MachineModal> {
        match &mut self.active_overlay {
            Some(ActiveOverlay::MachineModal(m)) => Some(m),
            Some(ActiveOverlay::SettingsModal(s)) => s.machine_form.as_mut(),
            _ => None,
        }
    }

    fn active_machine_modal(&self) -> Option<&MachineModal> {
        if self.settings_modal().is_some_and(|s| s.tab != SettingsTab::Machines) {
            return None;
        }
        self.any_machine_modal()
    }

    fn active_machine_modal_mut(&mut self) -> Option<&mut MachineModal> {
        if self.settings_modal().is_some_and(|s| s.tab != SettingsTab::Machines) {
            return None;
        }
        self.any_machine_modal_mut()
    }

    fn any_agent_modal(&self) -> Option<&AgentSettingsModal> {
        self.settings_modal()?.agent.as_ref()
    }

    fn any_agent_modal_mut(&mut self) -> Option<&mut AgentSettingsModal> {
        self.settings_modal_mut()?.agent.as_mut()
    }

    fn active_agent_modal(&self) -> Option<&AgentSettingsModal> {
        self.settings_modal().filter(|s| s.tab == SettingsTab::Agents)?.agent.as_ref()
    }

    fn active_agent_modal_mut(&mut self) -> Option<&mut AgentSettingsModal> {
        self.settings_modal_mut().filter(|s| s.tab == SettingsTab::Agents)?.agent.as_mut()
    }

    fn active_update_modal(&self) -> Option<&UpdateModal> {
        self.settings_modal().filter(|s| s.tab == SettingsTab::Version).map(|s| &s.version)
    }

    fn active_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        self.settings_modal_mut().filter(|s| s.tab == SettingsTab::Version).map(|s| &mut s.version)
    }

    fn any_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        self.settings_modal_mut().map(|s| &mut s.version)
    }

    fn open_update_modal(&mut self, guide: bool, window: &mut Window, cx: &mut Context<Self>) -> bool { update::open_update_modal(self, guide, window, cx) }
    fn close_update_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) { update::close_update_modal(self, window, cx); }
    fn check_updates(&mut self, background: bool) { update::check_updates(self, background); }
    fn finish_update(&mut self, req_id: u64, target: Option<String>, result: update::UpdateResult, cx: &mut Context<Self>) { update::finish_update(self, req_id, target, result, cx); }
    fn hold_update_quit(&mut self) -> bool { update::hold_update_quit(self) }
    fn update_badge_status(&self) -> Option<(&'static str, u32)> { update::update_badge_status(self) }
    fn show_update_banner(&self) -> bool { update::show_update_banner(self) }
    fn update_banner_view(&self, cx: &mut Context<Self>) -> Option<Div> { update::update_banner_view(self, cx) }

    fn pause_recovery(&mut self) {
        recovery::pause_recovery(self)
    }

    fn recovery_connection_changed(&mut self, host: &str, state: &ConnectionState) {
        recovery::recovery_connection_changed(self, host, state)
    }

    fn refresh_recovery_snapshot(&mut self, host: &str) {
        recovery::refresh_recovery_snapshot(self, host)
    }

    fn recovery_reply(
        &mut self,
        host: &str,
        conn: host_bridge::RecoveryConnection,
        id: u64,
        reply: Result<host_bridge::RecoveryReply, String>,
    ) {
        recovery::recovery_reply(self, host, conn, id, reply)
    }

    fn hold_recovery_close(&mut self, quit: bool) -> bool {
        recovery::hold_recovery_close(self, quit)
    }

    fn finish_recovery_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        recovery::finish_recovery_close(self, window, cx)
    }

    fn recovery_view(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        recovery::recovery_view(self, window, cx)
    }

    fn recovery_review_has_input(&self) -> bool {
        recovery::recovery_review_has_input(self)
    }

    fn try_lazy_resume(&mut self, id: &str, window: &Window) -> bool {
        recovery::try_lazy_resume(self, id, window)
    }

    fn recovery_presets(
        &mut self,
        host: &str,
        conn: &host_bridge::RecoveryConnection,
        found: Vec<String>,
    ) {
        recovery::recovery_presets(self, host, conn, found)
    }

    fn recovery_link_offer(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        recovery::recovery_link_offer(self, window, cx)
    }

    fn maybe_auto_link(&mut self, window: &Window) {
        recovery::maybe_auto_link(self, window)
    }

    fn tab_recovery_banner(
        &self,
        host: &str,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        recovery::tab_recovery_banner(self, host, id, cx)
    }

    fn recovery_settings_visible(&self) -> bool {
        recovery::recovery_settings_visible(self)
    }

    fn recovery_settings(&self, cx: &mut Context<Self>) -> Div {
        recovery::recovery_settings(self, cx)
    }

    fn apply_zoom_action(&mut self, action: ZoomAction, window: &mut Window, cx: &mut Context<Self>) {
        ui_scale::apply_zoom_action(self, action, window, cx);
    }

    fn apply_ui_scale(&mut self, scale: UiScale, window: &mut Window, cx: &mut Context<Self>) {
        ui_scale::apply_ui_scale(self, scale, window, cx);
    }

    fn apply_ui_prefs(&mut self, prefs: UiPrefs) -> bool {
        ui_scale::apply_ui_prefs(self, prefs)
    }

    fn save_ui_prefs(&mut self) {
        ui_scale::save_ui_prefs(self);
    }

    fn zoom_badge_pct(&self) -> Option<u16> {
        self.scale.zoom_badge_pct()
    }

    fn apply_hosts_config(&mut self, mut cfg: HostsConfig, cx: &mut Context<Self>) -> bool {
        cfg.hosts.extend(self.machines.iter().filter(|m| !mesh_ui::manual(&m.profile)).map(|m| m.profile.clone()));
        let Some(changes) = reconcile_hosts_config(
            &mut self.machines,
            &mut self.default_host_id,
            &mut self.active_host_id,
            &mut self.active_room_id,
            cfg,
        ) else {
            return false;
        };
        self.agent_ui.invalidate();
        changes.discard_stale(&mut self.hovered_machine, String::as_str);
        changes.discard_stale(&mut self.hovered_room, |key| &key.host_id);
        if let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay {
            let host = match &state.target {
                RenameTarget::Room(key) => &key.host_id,
                RenameTarget::Tab(key) => &key.host_id,
            };
            if changes.removed.contains(host) || changes.reconnect.iter().any(|p| &p.id == host) {
                self.dismiss_rename(true, cx);
            }
        }
        self.dismiss_unavailable_tab_rename();
        changes.discard_stale(&mut self.layout.pane_drag, |drag| &drag.host_id);
        changes.discard_stale(&mut self.external_input_indicator, |badge| &badge.host_id);
        if self.external_input_indicator.is_none() {
            self.external_input_expiry = None;
        }
        changes.discard_stale(&mut self.pending_select, |(key, _)| &key.host_id);
        if self.peek.as_ref().is_some_and(|p| {
            changes.removed.contains(&p.host)
                || changes.reconnect.iter().any(|profile| profile.id == p.host)
        }) {
            self.close_peek(false);
        }
        let detect_host = self.any_agent_modal().and_then(|modal| {
            if changes.removed.contains(&modal.detect_host) {
                Some(self.active_host_id.clone())
            } else if changes.reconnect.iter().any(|p| p.id == modal.detect_host) {
                Some(modal.detect_host.clone())
            } else {
                None
            }
        });
        for id in changes.removed {
            self.invalidate_pending_closes(&id);
            self.room_list_cache.remove(&id);
            self.forget_room_icon_connection(&id);
            self.plugins.invalidate_host(&id);
            self.notifications.notification_tracker.forget_host(&id);
            self.bridge.remove_machine(&id);
        }
        for profile in changes.reconnect {
            self.invalidate_pending_closes(&profile.id);
            self.room_list_cache.remove(&profile.id);
            self.forget_room_icon_connection(&profile.id);
            self.plugins.invalidate_host(&profile.id);
            self.notifications.notification_tracker.suspend_host(&profile.id);
            self.bridge.add_or_update_machine(profile);
        }
        self.schedule_room_icons();
        if let Some(host) = detect_host {
            self.request_preset_detection(host);
        }
        if changes.active_host_changed {
            self.ensure_selected_attached();
        }
        true
    }

    fn sync_cached_rooms_for(&mut self, host_id: &str) {
        if let Some(machine) = self.machines.iter_mut().find(|m| m.profile.id == host_id) {
            machine.sync_cached_rooms(&self.room_list_cache);
        }
    }

    fn show_machine_sections(&self) -> bool {
        self.machines.len() >= 2
    }

    fn machine(&self, host_id: &str) -> Option<&MachineView> {
        self.machines.iter().find(|m| m.profile.id == host_id)
    }

    fn machine_mut(&mut self, host_id: &str) -> Option<&mut MachineView> {
        self.machines.iter_mut().find(|m| m.profile.id == host_id)
    }

    fn active_machine(&self) -> Option<&MachineView> {
        self.machine(&self.active_host_id)
            .or_else(|| self.machines.first())
    }

    fn room(&self) -> Option<&RoomView> {
        let rid = self.active_room_id.as_ref()?;
        self.active_machine()?.rooms.iter().find(|r| r.id == *rid)
    }

    fn has_selectable_active_room(&self) -> bool {
        self.room().is_some_and(RoomView::is_selectable)
    }

    fn is_closing_last_room(&self) -> bool {
        self.room().is_some_and(|room| !room.is_selectable())
    }

    fn room_mut(&mut self) -> Option<&mut RoomView> {
        let rid = self.active_room_id.as_ref()?;
        self.machines
            .iter_mut()
            .find(|m| m.profile.id == self.active_host_id)?
            .rooms
            .iter_mut()
            .find(|r| r.id == *rid)
    }

    fn active_tab_key(&self) -> Option<TabSelection<'_>> {
        let tab = self.room()?.focused_tab()?;
        (self.is_active_connected() && tab.is_running()).then_some((
            &self.active_host_id,
            &tab.id,
            tab.run_generation,
        ))
    }

    fn find_tab_mut(&mut self, host_id: &str, tab_id: &str) -> Option<&mut TabView> {
        if let Some(peek) = self
            .peek
            .as_mut()
            .filter(|p| p.host == host_id && p.tab.id == tab_id)
        {
            return Some(&mut peek.tab);
        }
        self.machines
            .iter_mut()
            .find(|m| m.profile.id == host_id)?
            .rooms
            .iter_mut()
            .flat_map(|r| &mut r.tabs)
            .find(|t| t.id == tab_id)
    }

    fn active_terminal_target(&self) -> Option<(&str, &TabView)> {
        if let Some(peek) = &self.peek {
            return Some((&peek.host, &peek.tab));
        }
        if !self.is_active_connected() {
            return None;
        }
        Some((&self.active_host_id, self.room()?.focused_tab()?))
    }

    fn mark_active_seen(&mut self) {
        if !self.focus_ctl.window_active {
            return;
        }
        let mut cards = std::mem::take(&mut self.notifications.in_app_notifications.cards);
        cards.retain(|card| {
            let target = &card.payload.target;
            !self.tab_is_visible(&target.host_id, &target.tab_id)
        });
        self.notifications.in_app_notifications.cards = cards;
        let Some((host, tab)) = self.active_terminal_target() else {
            return;
        };
        let Some(seq) = tab.unseen_sequence() else {
            return;
        };
        if !self.machine(host).is_some_and(MachineView::has_live_catalog) {
            return;
        }
        let (host, id, run) = (host.to_owned(), tab.id.clone(), tab.run_generation);
        if let Some(tab) = self.find_tab_mut(&host, &id) {
            tab.pending_seen_seq = seq;
        }
        self.bridge.mark_seen(&host, id, run, seq);
    }

    fn apply_activity(&mut self, host: &str, activity: TabActivity) {
        if let Some(tab) = self
            .find_tab_mut(host, &activity.tab_id)
            .filter(|tab| tab.run_generation == activity.run_generation)
        {
            tab.activity = Some(activity.clone());
        }
        if let Some(tab) = self
            .machine_mut(host)
            .and_then(|machine| {
                machine
                    .background
                    .iter_mut()
                    .map(|(_, tab)| tab)
                    .find(|tab| tab.id == activity.tab_id)
            })
            .filter(|tab| tab.run_generation == activity.run_generation)
        {
            tab.activity = Some(activity);
        }
        self.agent_ui.invalidate();
        self.mark_active_seen();
    }

    fn start_platform_notifications(&mut self, window: &Window, cx: &mut Context<Self>) {
        notifications::start_platform_notifications(self, window, cx)
    }

    fn refresh_os_permission(&mut self) {
        notifications::refresh_os_permission(self)
    }


    #[cfg(test)]
    pub(crate) fn on_platform_notification(
        &mut self,
        event: PlatformEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        notifications::on_platform_notification(self, event, window, cx)
    }

    fn deliver_live_notification(
        &mut self,
        host: &str,
        activity: &TabActivity,
        cx: &mut Context<Self>,
    ) {
        notifications::deliver_live_notification(self, host, activity, cx)
    }



    fn notification_toasts(&self, cx: &mut Context<Self>) -> Option<Div> {
        notifications::notification_toasts(self, cx)
    }

    fn notification_identity<'a>(&self, machine: &'a MachineView) -> Option<&'a str> {
        let ConnectionState::Connected { host_id, .. } = &machine.conn_state else {
            return None;
        };
        (machine.catalog_seq.is_some()
            && self
                .notifications.notification_tracker
                .is_subscribed(&machine.profile.id, host_id))
        .then_some(host_id)
    }

    fn peek_end_available(&self, peek: &PeekState) -> bool {
        self.plugins.overlay.is_none() && peek.tab.is_running()
            && self.machine(&peek.host).is_some_and(|machine| {
                machine.has_live_catalog() && machine.background.iter().any(|(room, tab)| {
                    *room == peek.room && tab.id == peek.tab.id
                        && tab.run_generation == peek.tab.run_generation && tab.is_running() && !tab.closing
                })
            })
    }

    fn has_pending_close(&self, host: &str, tab_id: &str, run_generation: u64) -> bool {
        self.pending_closes.values().any(|close| {
            close.host == host && close.tab_id == tab_id && close.run_generation == run_generation
        })
    }

    fn end_peek_session(&mut self, _: &mut Window, _: &mut Context<Self>) {
        let Some(peek) = self.peek.as_ref().filter(|peek| self.peek_end_available(peek)) else { return; };
        let host = peek.host.clone();
        let room = peek.room.clone();
        let target = CloseTargetRef { tab_id: peek.tab.id.clone(), run_generation: peek.tab.run_generation };
        self.request_session_close(host, room, target, !peek.tab.plugin_owned, true);
    }

    fn request_session_close(
        &mut self, host: String, room: RoomId, parent: CloseTargetRef, ordinary_running: bool, peek: bool,
    ) -> bool {
        if self.has_pending_close(&host, &parent.tab_id, parent.run_generation) {
            return false;
        }
        let Some(machine) = self.machine(&host).filter(|machine| machine.has_live_catalog()) else { return false; };
        let ConnectionState::Connected { host_id: identity, conn_id, .. } = &machine.conn_state else { return false; };
        let cascade = ordinary_running;
        let (identity, conn_id) = (identity.clone(), *conn_id);
        let request = if cascade {
            self.bridge.close_tab_cascade(&host, &identity, conn_id, parent.clone(), peek)
        } else {
            self.bridge.close_tab(&host, &identity, conn_id, parent.tab_id.clone(), peek)
        };
        let Some(request) = request else {
            self.notice = Some("Could not queue the close request. No close was sent.".into());
            return false;
        };
        #[cfg(test)]
        self.test_tab_requests.push(if cascade {
            TestTabRequest::CloseCascade { host: host.clone(), identity: identity.clone(), parent: parent.clone(), peek }
        } else {
            TestTabRequest::Close(host.clone(), parent.tab_id.clone())
        });
        if cascade || peek {
            self.pending_closes.insert(request, PendingClose {
                mode: if cascade { PendingCloseMode::Cascade } else { PendingCloseMode::DirectPeek },
                host, identity, conn_id, room, tab_id: parent.tab_id, run_generation: parent.run_generation,
                peek, phase: PendingClosePhase::Requested,
            });
        }
        true
    }

    fn select_agent(&mut self, entry: &AgentEntry, window: &mut Window) {
        self.focus.focus(window);
        if self
            .peek
            .as_ref()
            .is_some_and(|peek| peek.host == entry.host && peek.tab.id == entry.tab)
        {
            return;
        }
        self.close_peek(false);
        if entry.background {
            if !self.open_background_peek(&entry.host, &entry.room, &entry.tab, window) {
                return;
            }
        } else {
            self.select_room_and_tab(
                &RoomKey {
                    host_id: entry.host.clone(),
                    room_id: entry.room.clone(),
                },
                &entry.tab,
            );
            self.record_focus_control();
            self.ensure_selected_attached();
            self.advance_focus_control();
        }
        self.mark_active_seen();
    }

    fn is_active_connected(&self) -> bool {
        self.active_machine().is_some_and(MachineView::has_live_catalog)
    }

    fn new_room_on(&mut self, host_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(m) = self.machine_mut(host_id) else {
            return;
        };
        if !m.has_live_catalog() {
            return;
        }
        m.collapsed = false;
        let (cols, rows) = self.layout.viewport_grid;
        self.close_peek(false);
        self.dismiss_rename(false, cx);
        self.active_overlay = None;
        self.schedule_room_icons();
        #[cfg(test)]
        self.test_launch_requests.push(TestLaunchRequest::ShellRoom(host_id.into(), (cols, rows)));
        self.bridge.create_room(host_id, cols, rows);
        self.focus.focus(window);
    }

    fn new_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hid = self.active_host_id.clone();
        self.new_room_on(&hid, window, cx);
    }

    fn add_tab(&mut self) {
        if !self.is_active_connected() {
            return;
        }
        let hid = self.active_host_id.clone();
        let (cols, rows) = self.layout.viewport_grid;
        if let Some(room) = self.room().filter(|room| room.is_selectable()) {
            if room.tabs.len() >= MAX_TABS_PER_ROOM {
                return;
            }
            let room_id = room.id.clone();
            let source_tab_id = room.focused_tab_id().map(str::to_owned);
            let scoped = room.repo.is_some();
            let scope = room.active_scope.clone();
            #[cfg(test)]
            self.test_launch_requests.push(TestLaunchRequest::ShellTab(
                hid.clone(),
                room_id.clone(),
                source_tab_id.clone(),
                (cols, rows),
            ));
            if scoped {
                self.start_scoped_tab(WorktreeCommand::Tab(TabCreateParams {
                    space_cwd: scope.as_ref().map(|scope| scope.worktree_path.clone()),
                    source_tab_id: source_tab_id.filter(|_| scope.is_none()),
                    default_home_cwd: scope.is_none(),
                    default_size: false,
                    name: None,
                    worktree_scope: scope,
                    agent_profile: None,
                    request_id: None,
                    room_id: Some(room_id),
                    background: false,
                    title: None,
                    executor: ExecutorSpec::DefaultShell,
                    cols,
                    rows,
                }));
            } else {
                self.bridge.create_tab(&hid, room_id, source_tab_id, cols, rows);
            }
        } else {
            #[cfg(test)]
            self.test_launch_requests.push(TestLaunchRequest::ShellRoom(hid.clone(), (cols, rows)));
            self.bridge.create_room(&hid, cols, rows);
        }
    }

    const CLOSE_CONNECTION_CHANGED: &str = "Connection changed before the close could be confirmed. Check current sessions after reconnecting.";

    fn invalidate_pending_closes(&mut self, host: &str) {
        let count = self.pending_closes.len();
        self.pending_closes.retain(|_, close| close.host != host);
        if count != self.pending_closes.len() {
            self.notice = Some(Self::CLOSE_CONNECTION_CHANGED.into());
        }
    }

    fn close_target_present(&self, close: &PendingClose) -> bool {
        self.machine(&close.host).is_some_and(|machine| {
            if close.peek {
                machine.background.iter().any(|(room, tab)| *room == close.room
                    && tab.id == close.tab_id && tab.run_generation == close.run_generation)
            } else {
                machine.rooms.iter().find(|room| room.id == close.room).is_some_and(|room| {
                    room.tabs.iter().any(|tab| tab.id == close.tab_id && tab.run_generation == close.run_generation && tab.closing)
                })
            }
        })
    }

    fn restore_close_projection(&mut self, close: &PendingClose) {
        let restore_focus = self.active_host_id == close.host && !self.has_selectable_active_room();
        let Some(tab) = self.machine_mut(&close.host)
            .and_then(|machine| machine.rooms.iter_mut().find(|room| room.id == close.room))
            .and_then(|room| room.tabs.iter_mut().find(|tab| tab.id == close.tab_id && tab.run_generation == close.run_generation && tab.closing))
        else { return; };
        tab.closing = false;
        tab.status = TabView::runtime_status(&tab.runtime);
        self.agent_ui.invalidate();
        if restore_focus {
            let key = RoomKey { host_id: close.host.clone(), room_id: close.room.clone() };
            self.select_room_and_tab(&key, &close.tab_id);
        }
        self.ensure_selected_attached();
    }

    fn close_focused_tab(&mut self, window: &mut Window, cx: &App) {
        let Some(room) = self.room() else { return; };
        let Some(tab) = room.focused_tab().filter(|tab| !tab.closing) else { return; };
        let target = CloseTargetRef { tab_id: tab.id.clone(), run_generation: tab.run_generation };
        if self.request_session_close(self.active_host_id.clone(), room.id.clone(), target,
            tab.is_running() && !tab.plugin_owned, false)
        {
            self.project_focused_close();
            self.sync_terminal_interaction(Some(window), cx);
            self.dismiss_unavailable_tab_rename();
        }
    }

    fn project_focused_close(&mut self) -> Option<TabId> {
        let hid = self.active_host_id.clone();
        let room = self.room_mut()?;
        let tab = room.focused_tab_mut()?;
        tab.closing = true;
        tab.status = "Closing".into();
        // Any late attach response must be detached rather than installed.
        tab.reset_attach();
        let tab_id = tab.id.clone();
        let mut leaves = Vec::new();
        if let Some(group) = room.active_group() {
            group.leaf_ids(&mut leaves);
        }
        if let Some(index) = leaves.iter().position(|id| *id == tab_id) {
            leaves[index + 1..].iter().chain(leaves[..index].iter().rev())
                .any(|id| room.select_tab_by_id(id));
        }
        room.ensure_selectable_focus();
        if !room.is_selectable() {
            let next = self.active_machine().and_then(|machine| {
                machine.rooms.iter().find(|room| room.is_selectable())
            });
            if let Some(next) = next {
                self.active_room_id = Some(next.id.clone());
                if let Some(room) = self.room_mut() {
                    room.ensure_selectable_focus();
                }
            }
        }
        if self.pending_select.as_ref().is_some_and(|(key, id)| key.host_id == hid && *id == tab_id) {
            self.pending_select = None;
        }
        self.agent_ui.invalidate();
        self.observe_plugin_view();
        Some(tab_id)
    }

    #[cfg(test)]
    fn canvas_bounds(&self) -> PaneRect {
        layout::canvas_bounds(self)
    }

    fn pane_geometry(&self) -> (Vec<(TabId, PaneRect)>, Vec<DividerHit>) {
        layout::pane_geometry(self)
    }

    fn can_split(&self) -> bool {
        layout::can_split(self)
    }

    fn split_focused(&mut self, axis: SplitAxis) {
        layout::split_focused(self, axis)
    }

    fn unsplit_focused(&mut self) {
        layout::unsplit_focused(self)
    }

    fn toggle_zoom(&mut self) {
        layout::toggle_zoom(self)
    }

    fn focus_direction(&mut self, dir: NavDir) {
        layout::focus_direction(self, dir)
    }

    fn begin_pane_drag(&mut self, hit: &DividerHit, position: Point<Pixels>) {
        layout::begin_pane_drag(self, hit, position)
    }

    fn move_pane_divider(&mut self, position: Point<Pixels>) -> bool {
        layout::move_pane_divider(self, position)
    }

    fn finish_pane_drag(&mut self) -> bool {
        layout::finish_pane_drag(self)
    }

    fn begin_sidebar_split_drag(&mut self, position: Point<Pixels>) {
        layout::begin_sidebar_split_drag(self, position)
    }

    fn move_sidebar_split_divider(&mut self, position: Point<Pixels>) -> bool {
        layout::move_sidebar_split_divider(self, position)
    }

    fn finish_sidebar_split_drag(&mut self) -> bool {
        layout::finish_sidebar_split_drag(self)
    }

    fn end_resize_drag(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        layout::end_resize_drag(self, event, window, cx)
    }

    fn sidebar_layout(&self, viewport_width: f32) -> (f32, f32) {
        layout::sidebar_layout(self, viewport_width)
    }

    pub(crate) fn tab_drag_allowed(&self) -> bool {
        layout::tab_drag_allowed(self)
    }

    pub(crate) fn tab_drag_source(
        &self,
        drag: &TabDrag,
    ) -> Option<(Vec<(usize, PaneNode)>, usize)> {
        layout::tab_drag_source(self, drag)
    }

    pub(crate) fn start_tab_drag(
        &mut self,
        drag: &TabDrag,
        painted_ids: Rc<Vec<String>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        layout::start_tab_drag(self, drag, painted_ids, window, cx)
    }

    pub(crate) fn move_tab_drag(
        &mut self,
        event: &DragMoveEvent<TabDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        layout::move_tab_drag(self, event, window, cx)
    }

    pub(crate) fn drop_tab_drag(
        &mut self,
        drag: &TabDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        layout::drop_tab_drag(self, drag, window, cx)
    }

    pub(crate) fn cancel_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        layout::cancel_tab_drag(self, window, cx)
    }

    pub(crate) fn tab_drag_is_current(&self, state: &TabDragState) -> bool {
        layout::tab_drag_is_current(self, state)
    }

    pub(crate) fn invalidate_tab_drag(&mut self) {
        layout::invalidate_tab_drag(self)
    }

    #[cfg(test)]
    fn worktree_room(&self, key: &RoomKey) -> Option<&RoomView> {
        worktrees::worktree_room(self, key)
    }

    #[cfg(test)]
    fn worktree_status(&self, host: &str) -> Option<&'static str> {
        worktrees::worktree_status(self, host)
    }

    fn active_scope_available(&self) -> bool {
        worktrees::active_scope_available(self)
    }

    fn sync_worktree_context(&mut self) {
        worktrees::sync_worktree_context(self)
    }

    fn sync_worktree_inventory(&mut self) {
        worktrees::sync_worktree_inventory(self)
    }

    fn start_scoped_tab(&mut self, command: WorktreeCommand) {
        worktrees::start_scoped_tab(self, command)
    }

    fn finish_scoped_tab_selection(&mut self) {
        worktrees::finish_scoped_tab_selection(self)
    }

    fn apply_worktree_reply(
        &mut self,
        ticket: WorktreeTicket,
        result: Result<WorktreeReply, RpcError>,
        _cx: &mut Context<Self>,
    ) -> bool {
        worktrees::apply_worktree_reply(self, ticket, result, _cx)
    }

    fn select_sidebar_scope(
        &mut self,
        key: &RoomKey,
        scope: Option<WorktreeScope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        worktrees::select_sidebar_scope(self, key, scope, window, cx)
    }

    fn leave_worktree_keyboard(&mut self) {
        worktrees::leave_worktree_keyboard(self)
    }

    #[cfg(test)]
    fn room_worktree_control(&self, key: &RoomKey, room: &RoomView) -> worktrees::RoomWorktreeControl {
        worktrees::room_worktree_control(self, key, room)
    }

    fn room_worktree_action(
        &self,
        key: &RoomKey,
        room: &RoomView,
        is_hovered: bool,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        worktrees::room_worktree_action(self, key, room, is_hovered, cx)
    }

    #[cfg(test)]
    fn worktree_inventory(
        &self,
        key: &RoomKey,
    ) -> Option<&Result<Option<RepoWorktreesResult>, String>> {
        worktrees::worktree_inventory(self, key)
    }

    fn render_room_tree(
        &self,
        machine: &MachineView,
        room: &RoomView,
        indented: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        worktrees::render_room_tree(self, machine, room, indented, compact, cx)
    }

    #[cfg(test)]
    fn repo_worktree_summary(
        inventory: Option<&Result<Option<RepoWorktreesResult>, String>>,
        online: bool,
    ) -> Option<String> {
        worktrees::repo_worktree_summary(inventory, online)
    }

    fn insert_tab_group(&mut self, drag: &TabDrag, insert_before_vis: usize) -> bool {
        worktrees::insert_tab_group(self, drag, insert_before_vis)
    }

    fn empty_scope_view(&self, cx: &mut Context<Self>) -> Div {
        worktrees::empty_scope_view(self, cx)
    }



    fn worktree_input_is_current(&self, input: EntityId) -> bool {
        worktrees::worktree_input_is_current(self, input)
    }

    fn worktree_modal_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        worktrees::worktree_modal_view(self, cx)
    }

    fn worktree_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        worktrees::worktree_key(self, event, window, cx)
    }

    fn observe_plugin_view(&mut self) {
        plugin_overlay::observe_plugin_view(self)
    }

    fn open_plugin_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        plugin_overlay::open_plugin_palette(self, window, cx)
    }

    fn close_plugin_palette(&mut self, window: &mut Window) -> Option<FocusHandle> {
        plugin_overlay::close_plugin_palette(self, window)
    }

    fn plugin_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        plugin_overlay::plugin_palette_key(self, event, window, cx)
    }

    fn plugin_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        plugin_overlay::plugin_shortcut(self, event, window, cx)
    }

    fn plugin_palette_view(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        plugin_overlay::plugin_palette_view(self, cx)
    }

    fn plugin_event(
        &mut self,
        host: &str,
        connection: PluginConnection,
        req_id: u64,
        reply: Result<PluginReply, String>,
        bridge_generation: Option<u64>,
        inbox: &mut BridgeInbox,
    ) {
        plugin_overlay::plugin_event(self, host, connection, req_id, reply, bridge_generation, inbox)
    }

    fn hold_empty_view_for_plugin(&self, host: &str, catalog: &Catalog) -> bool {
        plugin_overlay::hold_empty_view_for_plugin(self, host, catalog)
    }

    fn resolve_plugin_tab(&mut self) {
        plugin_overlay::resolve_plugin_tab(self)
    }

    fn detach_plugin_peek(&mut self, peek: PeekState) -> Option<u64> {
        plugin_overlay::detach_plugin_peek(self, peek)
    }

    fn restore_pending_plugin_focus(&mut self, window: &mut Window) {
        plugin_overlay::restore_pending_plugin_focus(self, window)
    }

    fn claim_plugin_focus(&mut self, host: &str, id: &str) -> Option<u64> {
        plugin_overlay::claim_plugin_focus(self, host, id)
    }

    fn plugin_terminal_input_allowed(&self) -> bool {
        plugin_overlay::plugin_terminal_input_allowed(self)
    }

    fn plugin_overlay_connection(
        &self,
        host: &str,
        channel: u32,
    ) -> Option<PluginConnection> {
        plugin_overlay::plugin_overlay_connection(self, host, channel)
    }

    fn plugin_overlay_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        plugin_overlay::plugin_overlay_key(self, event, window, cx)
    }

    fn plugin_overlay_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        plugin_overlay::plugin_overlay_banner(self, cx)
    }

    fn reset_plugin_settings(&mut self) {
        plugin_overlay::reset_plugin_settings(self)
    }

    fn plugin_settings_view(&self, cx: &mut Context<Self>) -> Div {
        plugin_overlay::plugin_settings_view(self, cx)
    }

    fn plugin_badge_slot(&self, host: &str, room: &str, tab: &str) -> Option<Div> {
        plugin_overlay::plugin_badge_slot(self, host, room, tab)
    }

    #[cfg(test)]
    fn plugin_actions(&self, filter: &str) -> Vec<ActionRow> {
        plugin_overlay::plugin_actions(self, filter)
    }

    #[cfg(test)]
    fn dispatch_plugin_action(
        &mut self,
        target: ActionTarget,
        return_focus_zone: Option<FocusHandle>,
    ) {
        plugin_overlay::dispatch_plugin_action(self, target, return_focus_zone)
    }

    #[cfg(test)]
    fn plugin_context(&self) -> ViewTarget {
        plugin_overlay::plugin_context(self)
    }



    #[cfg(test)]
    fn promote_plugin_overlay(&mut self, room: &RoomId) {
        plugin_overlay::promote_plugin_overlay(self, room)
    }

    fn connection_id(&self, host: &str) -> Option<u64> {
        match &self.machine(host)?.conn_state {
            ConnectionState::Connected { conn_id, .. } => Some(*conn_id),
            _ => None,
        }
    }

    fn record_focus_control(&mut self) {
        focus::record_focus_control(self)
    }

    fn is_releasing(&self, host: &str, tab: &str) -> bool {
        focus::is_releasing(self, host, tab)
    }

    fn advance_focus_control(&mut self) {
        focus::advance_focus_control(self)
    }

    fn terminal_channel_allowed(&self, host: &str, tab: &TabView) -> bool {
        focus::terminal_channel_allowed(self, host, tab)
    }

    fn ensure_selected_attached(&mut self) {
        focus::ensure_selected_attached(self)
    }

    fn focus_pane(&mut self, tab_id: &str, window: &mut Window) -> bool {
        focus::focus_pane(self, tab_id, window)
    }

    fn open_background_peek(
        &mut self,
        host: &str,
        room: &str,
        tab_id: &str,
        window: &Window,
    ) -> bool {
        focus::open_background_peek(self, host, room, tab_id, window)
    }

    fn close_peek(&mut self, promoted: bool) {
        focus::close_peek(self, promoted)
    }

    fn dismiss_background_peek(&mut self, window: &mut Window) {
        focus::dismiss_background_peek(self, window)
    }

    fn tab_is_visible(&self, host_id: &str, tab_id: &str) -> bool {
        if let Some(peek) = &self.peek {
            return peek.host == host_id && peek.tab.id == tab_id;
        }
        host_id == self.active_host_id
            && self
                .room()
                .is_some_and(|room| room.visible_tab_ids().iter().any(|id| id == tab_id))
    }

    #[cfg(test)]
    fn pane_at_window_point(&self, x: f32, y: f32) -> Option<TabId> {
        file_drop::FileDropHost::pane_target_at_point(self, x, y)
    }

    fn start_platform_file_drops(
        &mut self,
        events: tokio::sync::mpsc::UnboundedReceiver<PlatformDropEvent>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        file_drop::start_platform_file_drops(self, events, window, cx)
    }

    #[cfg(test)]
    fn on_platform_file_drop(
        &mut self,
        event: PlatformDropEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        file_drop::on_platform_file_drop(self, event, window, cx)
    }

    fn handle_file_drop(
        &mut self,
        tab_id: &str,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        file_drop::handle_file_drop(self, tab_id, paths, window, cx)
    }

    fn supersede_file_drops(&mut self) {
        file_drop::supersede_file_drops(self)
    }

    fn cancel_pending_file_drop(&mut self, notice: Option<&str>) {
        file_drop::cancel_pending_file_drop(self, notice)
    }

    fn pending_file_drop_matches(&self, host: &str, tab: &str, run_generation: u64) -> bool {
        file_drop::pending_file_drop_matches(self, host, tab, run_generation)
    }

    fn cancel_stale_file_drop(&mut self) {
        file_drop::cancel_stale_file_drop(self)
    }

    fn try_deliver_pending_file_drop(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        file_drop::try_deliver_pending_file_drop(self, window, cx)
    }

    fn navigable_rooms(&self) -> Vec<RoomKey> {
        self.machines
            .iter()
            .filter(|machine| machine.is_connected() && machine.catalog_seq.is_some())
            .flat_map(|machine| {
                machine.rooms.iter().filter(|room| room.is_selectable()).map(|room| RoomKey {
                    host_id: machine.profile.id.clone(),
                    room_id: room.id.clone(),
                })
            })
            .collect()
    }

    fn next_room_target(&self, dir: RoomNavDir) -> Option<RoomKey> {
        let rooms = self.navigable_rooms();
        let len = rooms.len();
        if len == 0 {
            return None;
        }
        if let Some(index) = rooms.iter().position(|room| {
            room.host_id == self.active_host_id && Some(&room.room_id) == self.active_room_id.as_ref()
        }) {
            if len == 1 {
                return None;
            }
            let next = match dir {
                RoomNavDir::Previous => (index + len - 1) % len,
                RoomNavDir::Next => (index + 1) % len,
            };
            return Some(rooms[next].clone());
        }
        let machine_index = self
            .machines
            .iter()
            .position(|machine| machine.profile.id == self.active_host_id);
        let adjacent = machine_index.and_then(|index| match dir {
            RoomNavDir::Previous => self.machines[..index].iter().rev().find_map(|machine| {
                rooms.iter().rfind(|room| room.host_id == machine.profile.id)
            }),
            RoomNavDir::Next => self.machines[index + 1..].iter().find_map(|machine| {
                rooms.iter().find(|room| room.host_id == machine.profile.id)
            }),
        });
        let wrap = match dir {
            RoomNavDir::Previous => &rooms[len - 1],
            RoomNavDir::Next => &rooms[0],
        };
        Some(adjacent.unwrap_or(wrap).clone())
    }

    fn switch_room(
        &mut self,
        dir: RoomNavDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.next_room_target(dir) else {
            return false;
        };
        self.supersede_file_drops();
        self.active_host_id.clone_from(&target.host_id);
        self.active_room_id = Some(target.room_id);
        if let Some(room) = self.room_mut() {
            room.select_scope(None);
        }
        self.leave_worktree_keyboard();
        self.sync_worktree_context();
        self.dismiss_unavailable_tab_rename();
        self.sync_terminal_interaction(Some(window), cx);
        if let Some(machine) = self.machine_mut(&target.host_id) {
            machine.collapsed = false;
        }
        self.schedule_room_icons();
        self.focus.focus(window);
        self.record_focus_control();
        self.ensure_selected_attached();
        self.advance_focus_control();
        true
    }

    fn target_is_closing(&self, host_id: &str, tab_id: &str) -> bool {
        self.machine(host_id)
            .is_some_and(|machine| machine.rooms.iter().any(|room| room.is_tab_closing(tab_id)))
    }

    fn select_room_and_tab(&mut self, key: &RoomKey, tab_id: &str) -> bool {
        let Some(machine) = self.machine_mut(&key.host_id).filter(|m| m.has_live_catalog()) else {
            return false;
        };
        let Some(room) = machine.rooms.iter_mut().find(|r| r.id == key.room_id) else {
            return false;
        };
        if !room.select_tab_by_id(tab_id) {
            return false;
        }
        machine.collapsed = false;
        self.cancel_attachment();
        self.active_host_id.clone_from(&key.host_id);
        self.active_room_id = Some(key.room_id.clone());
        self.cancel_stale_file_drop();
        self.sync_worktree_context();
        self.observe_plugin_view();
        self.dismiss_unavailable_tab_rename();
        self.schedule_room_icons();
        true
    }

    fn select_requested_tab(&mut self, key: &RoomKey, tab_id: &str) -> bool {
        if !self.select_room_and_tab(key, tab_id) {
            return false;
        }
        self.record_focus_control();
        true
    }

    fn apply_catalog(&mut self, host_id: &str, conn_id: u64, seq: u64, mut catalog: Catalog, cx: &mut Context<Self>) {
        if !self.machine(host_id).is_some_and(|m| m.accepts_catalog(conn_id, seq, &catalog)) {
            return;
        }
        // A move or exit can preserve the TabView across snapshots. Its old close
        // projection must not follow it into a different room or a stopped state.
        for pending in self.pending_closes.values().filter(|close| close.host == host_id && !close.peek) {
            if !pending_target_running(pending, &catalog)
                && let Some(machine) = self.machines.iter_mut().find(|m| m.profile.id == host_id)
                && let Some(tab) = machine.rooms.iter_mut().find(|room| room.id == pending.room)
                    .and_then(|room| room.tabs.iter_mut().find(|tab| tab.id == pending.tab_id && tab.run_generation == pending.run_generation))
            {
                tab.closing = false;
                tab.status = TabView::runtime_status(&tab.runtime);
            }
        }
        let hold_empty_view = self.hold_empty_view_for_plugin(host_id, &catalog);
        let machine = self.machines.iter_mut().find(|m| m.profile.id == host_id).unwrap();
        let first_catalog = machine.catalog_seq.is_none();
        self.notifications.notification_tracker.reconcile_catalog(host_id, &catalog.host_id, &catalog);
        machine.catalog_seq = Some(seq);
        let newer_acks: HashMap<_, _> = machine.rooms.iter().filter(|room| room.icon_ack_seq > seq)
            .map(|room| (room.id.clone(), (room.name.clone(), room.auto_name.clone(), room.icon.clone(), room.icon_ack_seq)))
            .collect();
        for record in &mut catalog.rooms {
            if let Some((name, auto_name, icon, _)) = newer_acks.get(&record.id) {
                record.name.clone_from(name);
                record.auto_name.clone_from(auto_name);
                record.icon.clone_from(icon);
            }
        }
        self.agent_ui.invalidate();
        let mut prev: HashMap<_, _> = std::mem::take(&mut machine.background)
            .into_iter()
            .map(|(_, tab)| (tab.id.clone(), tab))
            .collect();
        machine.background = running_background_tabs(&catalog)
            .map(|(room, rec)| {
                let mut tab = TabView::from_record(rec, self.layout.viewport_grid);
                if let Some(old) = prev
                    .remove(&rec.id)
                    .filter(|old| old.run_generation == rec.run_generation)
                {
                    tab.activity = old.activity;
                }
                (room.clone(), tab)
            })
            .collect();
        let promoted = self
            .peek
            .as_ref()
            .filter(|peek| peek.host == host_id)
            .is_some_and(|peek| {
                catalog
                    .rooms
                    .iter()
                    .filter(|room| room.visibility != RoomVisibility::Hidden)
                    .any(|room| room.tabs.iter().any(|tab| tab.id == peek.tab.id))
            });
        if !promoted && let Some(peek) = self.peek.as_mut().filter(|peek| peek.host == host_id) {
            let background = machine.background.iter().find(|(_, tab)| tab.id == peek.tab.id);
            if let Some((_, tab)) = background {
                peek.tab.name.clone_from(&tab.name);
                peek.tab.title.clone_from(&tab.title);
            } else if let Some(rec) = catalog.rooms.iter().flat_map(|room| &room.tabs)
                .find(|rec| rec.id == peek.tab.id)
            {
                peek.tab.name = TabView::record_name(rec);
                peek.tab.title.clone_from(&rec.title);
            }
            let running = if self.plugins.overlay.is_some() {
                catalog.rooms.iter().flat_map(|room| &room.tabs).any(|rec| rec.id == peek.tab.id
                    && rec.run_generation == peek.tab.run_generation
                    && matches!(rec.runtime, TabRuntimeState::Running { .. }))
            } else {
                background.is_some_and(|(_, tab)| tab.run_generation == peek.tab.run_generation)
            };
            if peek.tab.is_running() && !running {
                peek.tab.runtime = TabRuntimeState::Exited {
                    status: "Exited".into(),
                };
                peek.tab.status = "Background session exited".into();
                peek.tab.mode = ControlMode::Readonly;
            }
        }
        for ch in sync_machine_rooms(
            machine,
            &catalog,
            &mut self.active_host_id,
            &mut self.active_room_id,
            self.layout.viewport_grid,
            &mut self.layout.pane_drag,
        ) {
            #[cfg(test)]
            self.test_tab_requests.push(TestTabRequest::Detach(host_id.to_owned(), ch));
            self.bridge.detach_channel(host_id, ch);
        }
        for room in &mut machine.rooms {
            if let Some((_, _, _, ack_seq)) = newer_acks.get(&room.id) {
                room.icon_ack_seq = *ack_seq;
            }
        }
        machine.sync_cached_rooms(&self.room_list_cache);
        if hold_empty_view {
            self.active_room_id = None;
        }
        for tab in machine.rooms.iter_mut().flat_map(|room| &mut room.tabs) {
            if let Some(old) = prev
                .remove(&tab.id)
                .filter(|old| old.run_generation == tab.run_generation)
            {
                tab.activity = old.activity;
            }
        }
        let removed = |key: &RoomKey| {
            key.host_id == host_id && !machine.rooms.iter().any(|r| r.id == key.room_id)
        };
        if self.hovered_room.as_ref().is_some_and(removed) {
            self.hovered_room = None;
        }
        self.dismiss_unavailable_room_rename(cx);
        let mut ended = false;
        self.pending_closes.retain(|_, close| {
            if close.host != host_id || close.identity != catalog.host_id || close.conn_id != conn_id
                || (close.phase != PendingClosePhase::AwaitingCatalog
                    && (close.mode != PendingCloseMode::DirectPeek || pending_target_running(close, &catalog)))
            {
                return true;
            }
            if close.phase == PendingClosePhase::AwaitingCatalog
                && self.notice.as_deref() == Some(close.refresh_failure_notice().as_str())
            {
                self.notice = None;
            }
            ended |= self.peek.as_ref().is_some_and(|peek| close.matches_peek(peek))
                && !catalog.rooms.iter().flat_map(|room| &room.tabs).any(|tab| tab.id == close.tab_id);
            false
        });
        if ended {
            self.close_peek(false);
        } else if promoted && self.plugins.overlay.as_ref().is_none_or(|state| state.pending.is_none()) {
            self.close_peek(true);
        }
        if let Some((key, tab_id)) = self.pending_select.take()
            && !self.target_is_closing(&key.host_id, &tab_id)
            && (key.host_id != host_id || !self.select_requested_tab(&key, &tab_id))
        {
            self.pending_select = Some((key, tab_id));
        }
        self.sync_worktree_context();
        self.finish_scoped_tab_selection();
        self.dismiss_unavailable_tab_rename();
        self.schedule_room_icons();
        self.resolve_plugin_tab();
        if first_catalog {
            let state = self.machine(host_id).unwrap().conn_state.clone();
            self.recovery_connection_changed(host_id, &state);
        } else {
            self.refresh_recovery_snapshot(host_id);
        }
        self.ensure_selected_attached();
    }

    fn handle_host_event(
        &mut self,
        host_id: &str,
        generation: Option<u64>,
        event: BridgeEvent,
        inbox: &mut BridgeInbox,
        cx: &mut Context<Self>,
    ) {
        match event {
            BridgeEvent::AgentPresetsDetected {
                request_id,
                connection,
                result,
            } => {
                if self.bridge.preset_connection(host_id) == connection
                    && self.any_agent_modal_mut().is_some_and(|modal| {
                        modal.apply_preset_detection(host_id, request_id, result)
                    })
                {
                    self.preset_connection = connection;
                }
            }
            BridgeEvent::Recovery(connection, request, reply) => {
                self.recovery_reply(host_id, connection, request, reply);
            }
            BridgeEvent::RecoveryPresets(connection, found) => {
                self.recovery_presets(host_id, &connection, found);
            }
            BridgeEvent::VersionInfo(version) => {
                if let Some(machine) = self.machine_mut(host_id) {
                    machine.remote_update.version = version;
                }
            }
            BridgeEvent::PluginAdminResult(_, result) => self.plugins.admin_result(host_id, result),
            BridgeEvent::PluginSnapshot(connection, queue) => {
                if let Some(snapshot) = queue.take() {
                    self.plugins.snapshot(host_id, connection, snapshot);
                }
            }
            BridgeEvent::PluginStreamFailed(connection, message) => self.plugins.unavailable(host_id, connection, message),
            BridgeEvent::PluginReply(connection, req_id, reply) => {
                self.plugin_event(host_id, connection, req_id, reply, generation, inbox);
            }
            BridgeEvent::StateChanged(state) => {
                if !matches!(state, ConnectionState::Connected { .. }) {
                    self.recovery_connection_changed(host_id, &state);
                }
                self.plugins.invalidate_host(host_id);
                self.agent_ui.invalidate();
                let lost_conn = !matches!(state, ConnectionState::Connected { .. });
                let new_connection = self.machine(host_id).is_some_and(|machine| {
                    match (&machine.conn_state, &state) {
                        (
                            ConnectionState::Connected {
                                host_id: old_id,
                                conn_id: old_conn,
                                ..
                            },
                            ConnectionState::Connected {
                                host_id: new_id,
                                conn_id: new_conn,
                                ..
                            },
                        ) => old_id != new_id || old_conn != new_conn,
                        (_, ConnectionState::Connected { .. }) => true,
                        _ => false,
                    }
                });
                if lost_conn || new_connection {
                    self.file_drop.pending_platform_drops.retain(|_, target| target.host_id != host_id);
                    if self.file_drop.pending_file_drop_delivery.as_ref().is_some_and(|drop| drop.target.host_id == host_id) {
                        self.cancel_pending_file_drop(None);
                    }
                }
                if let ConnectionState::Connected {
                    host_id: identity, ..
                } = &state
                    && self
                        .machine(host_id)
                        .and_then(|m| m.connected_host_id.as_deref())
                        .is_some_and(|old| old != identity)
                {
                    self.notifications.notification_tracker.forget_host(host_id);
                } else if lost_conn || new_connection {
                    self.notifications.notification_tracker.suspend_host(host_id);
                }
                let evict = matches!(state, ConnectionState::HostKeyMismatch(_))
                    || matches!(&state, ConnectionState::Connected { host_id: identity, .. }
                        if self.machine(host_id).is_some_and(|m|
                            m.cached_host_id.as_ref().is_some_and(|old| old != identity)
                            || m.connected_host_id.as_ref().is_some_and(|old| old != identity)));
                if evict {
                    self.room_list_cache.remove(host_id);
                    if self.active_host_id == host_id { self.active_room_id = None; }
                }
                if let Some(machine) = self.machine_mut(host_id) {
                    if evict {
                        machine.cached_rooms.clear();
                        machine.cached_host_id = None;
                        machine.rooms.clear();
                        machine.background.clear();
                        machine.reset_notice = None;
                    }
                    if let ConnectionState::Connected { host_id, .. } = &state {
                        if new_connection {
                            machine.catalog_seq = None;
                            machine.background.clear();
                            for room in &mut machine.rooms {
                                room.icon_ack_seq = 0;
                                for tab in &mut room.tabs {
                                    if tab.closing {
                                        tab.closing = false;
                                        tab.status = TabView::runtime_status(&tab.runtime);
                                    }
                                    tab.channel = None;
                                    tab.activity = None;
                                    tab.pending_seen_seq = 0;
                                    tab.control = TabControl::default();
                                    tab.set_control_mode(ControlMode::Readonly);
                                    tab.reset_attach();
                                }
                                room.ensure_selectable_focus();
                            }
                        }
                        machine.connected_host_id = Some(host_id.clone());
                    } else {
                        machine.remote_update.version = update::VersionInfo::default();
                        if let ConnectionState::ProtocolIncompatible { remote_version, .. } = &state
                        {
                            machine
                                .remote_update
                                .version
                                .app_version
                                .clone_from(remote_version);
                        }
                        machine.catalog_seq = None;
                        machine.background.clear();
                        for room in &mut machine.rooms {
                            room.icon_ack_seq = 0;
                            for tab in &mut room.tabs {
                                if tab.closing {
                                    tab.closing = false;
                                    tab.status = TabView::runtime_status(&tab.runtime);
                                }
                                tab.channel = None;
                                tab.activity = None;
                                tab.pending_seen_seq = 0;
                                tab.reset_attach();
                            }
                            room.ensure_selectable_focus();
                        }
                    }
                    machine.conn_state = state;
                }
                self.dismiss_unavailable_room_rename(cx);
                if lost_conn || new_connection {
                    self.invalidate_pending_closes(host_id);
                }
                if lost_conn || new_connection {
                    self.focus_ctl.peek_releasing.retain(|(host, _), _| host != host_id);
                    if self.focus_ctl.focus_control.as_ref().is_some_and(|i| i.host_id == host_id && i.conn_id.is_some()) {
                        self.focus_ctl.focus_control = None;
                    }
                }
                if lost_conn || new_connection {
                    if let Some(peek) = self.peek.as_mut().filter(|peek| peek.host == host_id) {
                        peek.tab.channel = None;
                        peek.tab.mode = ControlMode::Readonly;
                        peek.tab.activity = None;
                        peek.tab.pending_seen_seq = 0;
                        peek.tab.reset_attach();
                        peek.tab.control = TabControl::default();
                        peek.claim = None;
                    }
                }
                if lost_conn || new_connection {
                    if self.layout.tab_drag.as_ref().is_some_and(|drag| drag.source.host_id == host_id) {
                        self.invalidate_tab_drag();
                    }
                    self.forget_room_icon_connection(host_id);
                    self.dismiss_unavailable_tab_rename();
                    if self
                        .layout.pane_drag
                        .as_ref()
                        .is_some_and(|drag| drag.host_id == host_id)
                        && let Some(drag) = self.layout.pane_drag.take()
                        && let Some(room) = self.machine_mut(host_id).and_then(|machine| {
                            machine
                                .rooms
                                .iter_mut()
                                .find(|room| room.id == drag.room_id)
                        })
                    {
                        room.restore_server_layout();
                    }
                    if self
                        .external_input_indicator
                        .as_ref()
                        .is_some_and(|b| b.host_id == host_id)
                    {
                        self.external_input_indicator = None;
                        self.external_input_expiry = None;
                    }
                }
                if !lost_conn {
                    if host_id == self.active_host_id && self.notice.as_deref() != Some(Self::CLOSE_CONNECTION_CHANGED) {
                        self.notice = None;
                    }
                    if let Some(ui_path) = &self.scale.ui_prefs_path
                        && let Ok(agents_path) = AgentsConfig::default_path()
                    {
                        self.bridge.start_preset_seed(host_id, ui_path.clone(), agents_path);
                    }
                }
                if self.any_agent_modal().is_some_and(|modal| modal.detect_host == host_id) {
                    self.request_preset_detection(host_id.to_owned());
                }
            }
            BridgeEvent::CatalogSubscribed { conn_id, seq, catalog, reset_notice, activities } => {
                let Some(machine) = self.machine_mut(host_id).filter(|m| m.accepts_catalog(conn_id, seq, &catalog)) else {
                    return;
                };
                machine.update_reset_notice(reset_notice);
                self.notifications.notification_tracker.seed_subscription(host_id, &catalog.host_id, &catalog, &activities);
                self.apply_catalog(host_id, conn_id, seq, catalog, cx);
                for activity in activities {
                    self.apply_activity(host_id, activity);
                }
            }
            BridgeEvent::TabActivityChanged(activity) => {
                self.deliver_live_notification(host_id, &activity, cx);
                self.apply_activity(host_id, activity);
            }
            BridgeEvent::TabSeenChanged {
                tab_id,
                run_generation,
                seen_seq,
                completed,
            } => {
                if self
                    .machine(host_id)
                    .is_some_and(|m| self.notification_identity(m).is_some())
                {
                    self.notifications.notification_tracker.on_seen_changed(
                        host_id,
                        &tab_id,
                        run_generation,
                        seen_seq,
                    );
                }
                if let Some(tab) = self
                    .find_tab_mut(host_id, &tab_id)
                    .filter(|t| t.run_generation == run_generation)
                {
                    if completed {
                        tab.pending_seen_seq = 0;
                    }
                    if let Some(activity) = &mut tab.activity {
                        activity.seen_seq = activity.seen_seq.max(seen_seq);
                    }
                }
                if let Some(tab) = self.machine_mut(host_id).and_then(|m| {
                    m.background
                        .iter_mut()
                        .map(|(_, t)| t)
                        .find(|t| t.id == tab_id && t.run_generation == run_generation)
                }) && let Some(activity) = &mut tab.activity
                {
                    activity.seen_seq = activity.seen_seq.max(seen_seq);
                }
                if seen_seq != 0 {
                    self.agent_ui.invalidate();
                    self.mark_active_seen();
                }
            }
            BridgeEvent::CatalogUpdated { conn_id, seq, catalog } => {
                self.apply_catalog(host_id, conn_id, seq, catalog, cx)
            }
            BridgeEvent::SelectRoomAndTab { room_id, tab_id } => {
                let key = RoomKey {
                    host_id: host_id.to_owned(),
                    room_id,
                };
                if self.target_is_closing(host_id, &tab_id) {
                    return;
                }
                let promoted = self.peek.as_ref().is_some_and(|p| {
                    p.host == host_id && p.tab.id == tab_id && p.room != key.room_id
                });
                self.close_peek(promoted);
                if !self.select_requested_tab(&key, &tab_id) {
                    self.pending_select = Some((key, tab_id));
                }
                self.ensure_selected_attached();
            }
            BridgeEvent::TabAttached { handle, request } => {
                let tab = self
                    .find_tab_mut(host_id, &handle.tab_id)
                    .filter(|tab| tab.attach_request == Some(request));
                let retry = tab.as_ref().is_some_and(|tab| handle.run_generation != tab.run_generation);
                let mut early = Vec::new();
                if let Some(tab) = tab {
                    if !retry && tab.early_bytes > MAX_PENDING {
                        let message = "Failed to attach tab: Initial terminal output is too large. Select the tab again.";
                        tab.attach_failed(message);
                        if self.pending_file_drop_matches(host_id, &handle.tab_id, handle.run_generation) {
                            self.cancel_pending_file_drop(None);
                        }
                        self.notice = Some(message.into());
                        self.bridge.detach_channel(host_id, handle.channel);
                        return;
                    }
                    let stale = accept_tab_attach(Some(tab), &handle);
                    if stale != Some(handle.channel)
                        && tab.channel == Some(handle.channel)
                        && tab.vt.is_some()
                    {
                        early = std::mem::take(&mut tab.early_frames);
                    }
                    tab.reset_attach();
                    let failed = if tab.channel == Some(handle.channel) && tab.vt.is_none() {
                        tab.channel = None;
                        tab.mode = ControlMode::Readonly;
                        tab.status = "Could not create the terminal screen.".into();
                        Some(handle.channel)
                    } else {
                        None
                    };
                    for ch in stale.into_iter().chain(failed) {
                        self.bridge.detach_channel(host_id, ch);
                    }
                } else {
                    self.bridge.detach_channel(host_id, handle.channel);
                }
                if retry {
                    if self.terminal_tab(host_id, &handle.tab_id).is_some_and(|tab| tab.run_generation > handle.run_generation)
                        && self.tab_is_visible(host_id, &handle.tab_id) {
                        self.ensure_selected_attached();
                    }
                } else {
                    // Only the accepted channel's early frames belong to this VT.
                    early.retain(|(channel, _)| *channel == handle.channel);
                    inbox.replay(host_id, generation, &handle.tab_id, early);
                }
            }
            BridgeEvent::TabAttachFailed {
                request,
                tab_id,
                run_generation,
                message,
                ..
            } => {
                if let Some(tab) = self
                    .find_tab_mut(host_id, &tab_id)
                    .filter(|tab| tab.attach_request == Some(request))
                {
                    tab.attach_failed(&message);
                    if run_generation == tab.run_generation {
                        if self.pending_file_drop_matches(host_id, &tab_id, run_generation) {
                            self.cancel_pending_file_drop(Some("Dropped file was not inserted because the terminal could not attach."));
                        } else {
                            self.notice = Some(message);
                        }
                    } else if self.tab_is_visible(host_id, &tab_id) {
                        self.ensure_selected_attached();
                    }
                }
            }
            BridgeEvent::ExternalInput {
                session_id,
                run_generation,
                from_host_id,
                is_remote,
                ..
            } => {
                if let Some(badge) = ExternalInputIndicator::new(
                    Instant::now(),
                    self.active_tab_key(),
                    (host_id, &session_id, run_generation),
                    &from_host_id,
                    is_remote,
                    &self.machines,
                ) {
                    let remaining = badge.expires_at.saturating_duration_since(Instant::now());
                    self.external_input_indicator = Some(badge);
                    self.external_input_expiry = Some(cx.spawn(async move |desktop, cx| {
                        cx.background_executor().timer(remaining).await;
                        let _ = desktop.update(cx, |this, cx| {
                            if this.external_input_indicator.take().is_some() {
                                notify(cx, "external_input_expiry");
                            }
                        });
                    }));
                }
            }
            BridgeEvent::SessionExited {
                session_id,
                room_id,
                run_generation,
                exit_code,
            } => {
                if self.pending_file_drop_matches(host_id, &session_id, run_generation) {
                    self.cancel_pending_file_drop(None);
                }
                self.agent_ui.invalidate();
                if room_id.starts_with("rm_bg_")
                    && let Some(machine) = self.machine_mut(host_id)
                {
                    machine
                        .background
                        .retain(|(_, t)| t.id != session_id || t.run_generation != run_generation);
                }
                if let Some(tab) = self.find_tab_mut(host_id, &session_id)
                    && tab.run_generation == run_generation
                    && tab.is_running()
                {
                    let status = match exit_code {
                        Some(0) => "Exited cleanly".into(),
                        Some(code) => format!("Exit code {code}"),
                        None => "Exited".into(),
                    };
                    tab.status.clone_from(&status);
                    tab.runtime = TabRuntimeState::Exited { status };
                    tab.reset_attach();
                    tab.mode = ControlMode::Readonly;
                }
            }
            BridgeEvent::TabControlChanged { tab_id, mode, pty_id, conn_id, control_epoch } => {
                if self.connection_id(host_id) != Some(conn_id) { return; }
                if self.find_tab_mut(host_id, &tab_id)
                    .is_some_and(|tab| tab.observe_control(conn_id, pty_id, mode, control_epoch))
                {
                    if let Some(peek) = &self.peek && peek.host == host_id && peek.tab.id == tab_id
                        && let Some(claim) = &peek.claim { claim.relinquished(control_epoch.unwrap_or(peek.tab.control.epoch)); }
                    self.cancel_terminal_mouse();
                    self.pending_paste = None;
                    self.terminal_input = None;
                }
            }
            BridgeEvent::TabClaimFinished { request, tab_id, conn_id, control_epoch } => {
                if self.connection_id(host_id) == Some(conn_id) {
                    let failure = self.find_tab_mut(host_id, &tab_id).and_then(|tab| {
                        tab.finish_control_claim(request, conn_id, control_epoch)
                            .map(|message| (tab.run_generation, message))
                    });
                    if let Some((run_generation, message)) = failure {
                        if self.pending_file_drop_matches(host_id, &tab_id, run_generation) {
                            self.cancel_pending_file_drop(Some("Dropped file was not inserted because the terminal did not gain control."));
                        } else {
                            self.notice = Some(message);
                        }
                    }
                }
            }
            BridgeEvent::PeekReleased { request, tab_id, conn_id } => {
                let key = (host_id.to_owned(), tab_id);
                if self.connection_id(host_id) == Some(conn_id) && self.focus_ctl.peek_releasing.get(&key) == Some(&request) {
                    self.focus_ctl.peek_releasing.remove(&key);
                }
            }
            BridgeEvent::TabStream { .. } => unreachable!("stream frames are dispatched by drain"),
            BridgeEvent::LayoutSaveFailed { room_id, attempted, message, .. } => {
                let dragging = self
                    .layout.pane_drag
                    .as_ref()
                    .is_some_and(|drag| drag.host_id == host_id && drag.room_id == room_id);
                if !dragging
                    && let Some(room) = self.machine_mut(host_id).and_then(|machine| {
                        machine.rooms.iter_mut().find(|room| room.id == room_id)
                    })
                    && attempted == room.layout
                    && attempted != room.server_layout
                {
                    room.restore_server_layout();
                    if self.active_host_id == host_id && self.active_room_id.as_ref() == Some(&room_id) {
                        self.notice = Some(format!("Failed to save layout: {message}"));
                        self.ensure_selected_attached();
                    }
                }
            }
            BridgeEvent::TabCloseCascadeFinished { request_id, parent_tab_id, peek, outcome } => {
                if !self.pending_closes.get(&request_id).is_some_and(|close| {
                    close.mode == PendingCloseMode::Cascade && close.host == host_id
                        && close.tab_id == parent_tab_id && close.peek == peek && close.phase == PendingClosePhase::Requested
                }) { return; }
                let mut close = self.pending_closes.remove(&request_id).unwrap();
                match outcome {
                    TabCloseCascadeOutcome::Completed(result) => {
                        if peek && self.peek.as_ref().is_some_and(|peek| close.matches_peek(peek)) {
                            self.close_peek(false);
                        }
                        let count_status = |status| result.descendants.iter().filter(|child| child.status == status).count();
                        let count_skip = |reason| result.descendants.iter().filter(|child| child.skip_reason == Some(reason)).count();
                        let ended = count_status(ChildCloseStatus::Ended);
                        let failed = count_status(ChildCloseStatus::Failed);
                        let busy = count_skip(CascadeSkipReason::Busy);
                        let ancestor = count_skip(CascadeSkipReason::AncestorFailed);
                        if failed + busy + ancestor > 0 {
                            let already_ended = count_skip(CascadeSkipReason::AlreadyEnded);
                            self.notice = Some(format!("Session ended. Background sessions: {ended} ended, {already_ended} already ended, {failed} failed, {busy} busy, {ancestor} skipped after an ancestor failed. Inspect remaining sessions in Peek."));
                        }
                    }
                    TabCloseCascadeOutcome::Unsupported => {
                        if !peek { self.restore_close_projection(&close); }
                        self.notice = Some("Host does not support cascade close (older Host build). Session was not closed; update the Host to the matching build.".into());
                        return;
                    }
                    TabCloseCascadeOutcome::Failed(error) => {
                        self.notice = Some(sanitize_display_text(&error.message, 240));
                        if !error.uncertain {
                            if !peek { self.restore_close_projection(&close); }
                            return;
                        }
                    }
                }
                // The catalog stream can arrive before or after the reply. If it
                // still shows the optimistic target (or the reply is uncertain),
                // ask only for a snapshot; never reissue the destructive call.
                if self.close_target_present(&close) {
                    close.phase = PendingClosePhase::Refreshing;
                    self.bridge.refresh_close_catalog(&close.host, &close.identity, close.conn_id, request_id.clone());
                    self.pending_closes.insert(request_id, close);
                }
            }
            BridgeEvent::CloseCatalogRefreshed { request_id, conn_id, seq, catalog } => {
                if !self.pending_closes.get(&request_id).is_some_and(|close| {
                    close.host == host_id && close.identity == catalog.host_id && close.conn_id == conn_id && close.refresh_pending()
                }) { return; }
                self.apply_catalog(host_id, conn_id, seq, catalog, cx);
                if let Some(close) = self.pending_closes.remove(&request_id) && !close.peek {
                    self.restore_close_projection(&close);
                }
            }
            BridgeEvent::CloseCatalogRefreshFailed { request_id, conn_id } => {
                if !self.pending_closes.get(&request_id).is_some_and(|close| {
                    close.host == host_id && close.conn_id == conn_id && close.refresh_pending()
                }) { return; }
                let mut close = self.pending_closes.remove(&request_id).unwrap();
                close.phase = PendingClosePhase::AwaitingCatalog;
                // Keep the exact run guarded, but do not hide its tab while waiting
                // for a snapshot that may never arrive on an idle connection.
                if !close.peek {
                    self.restore_close_projection(&close);
                }
                self.notice = Some(close.refresh_failure_notice());
                self.pending_closes.insert(request_id, close);
            }
            BridgeEvent::TabCloseFailed { tab_id, peek_request, message } => {
                if let Some(request) = peek_request {
                    if self.pending_closes.get(&request).is_some_and(|close| {
                        close.mode == PendingCloseMode::DirectPeek && close.host == host_id && close.tab_id == tab_id
                    }) {
                        self.pending_closes.remove(&request);
                        self.notice = Some(sanitize_display_text(&message, 240));
                    }
                    return;
                }
                self.notice = Some(message.clone());
                let restore_focus = self.active_host_id == host_id && !self.has_selectable_active_room();
                let restored = self.machine_mut(host_id).and_then(|machine| {
                    machine.rooms.iter_mut().find_map(|room| {
                        let tab = room.tabs.iter_mut().find(|tab| tab.id == tab_id)?;
                        tab.closing = false;
                        tab.status.clone_from(&message);
                        Some(room.id.clone())
                    })
                });
                if let Some(room_id) = restored {
                    self.agent_ui.invalidate();
                    if restore_focus {
                        let key = RoomKey { host_id: host_id.to_owned(), room_id };
                        self.select_room_and_tab(&key, &tab_id);
                    }
                    if self.tab_is_visible(host_id, &tab_id) {
                        self.ensure_selected_attached();
                    }
                }
            }
        }
    }

    fn handle_tab_frame(
        &mut self,
        host_id: &str,
        tab_id: &str,
        channel: u32,
        frame: TabFrame,
    ) -> bool {
        let peeking = self
            .peek
            .as_ref()
            .is_some_and(|p| p.host == host_id && p.tab.id == tab_id);
        let cell_h = self.scale.font_grid.2;
        let Some(tab) = self.find_tab_mut(host_id, tab_id) else {
            return false;
        };
        if tab.channel != Some(channel) {
            if tab.attaching {
                tab.buffer_frame(channel, frame);
            }
            return false;
        }
        match frame {
            TabFrame::Data(bytes) => {
                let Some(vt) = tab.vt.as_mut().filter(|_| !bytes.is_empty()) else {
                    return false;
                };
                tab.surface.update_vt(vt, cell_h, true, |vt| vt.write(&bytes));
                drop(bytes); // Return stream credit only after applying the payload.
                let replies = vt.replies();
                if !replies.is_empty() && tab.mode == ControlMode::Control && !tab.closing {
                    self.send_terminal_bytes(host_id, channel, &replies);
                }
            }
            TabFrame::Resize(cols, rows) => {
                tab.server_size = (cols, rows);
                if tab.requested_size == Some((cols, rows)) { tab.requested_size = None; }
                if tab.size == (cols, rows) {
                    return false;
                }
                tab.size = (cols, rows);
                if let Some(vt) = &mut tab.vt {
                    tab.surface.update_vt(vt, cell_h, false, |vt| vt.resize(cols, rows));
                }
            }
            TabFrame::Close(reason) => {
                tab.channel = None;
                tab.reset_attach();
                tab.surface.scroll.reset();
                tab.mode = ControlMode::Readonly;
                let exited = peeking
                    && match gpui::private::serde_json::from_str::<CloseReason>(&reason) {
                        Ok(CloseReason::Exited { exit_code, .. }) => {
                            tab.status = exit_code.map_or_else(
                                || "Background session exited".into(),
                                |code| format!("Background session exited · Exit code {code}"),
                            );
                            true
                        }
                        Ok(CloseReason::Killed { .. }) => {
                            tab.status = "Background session exited".into();
                            true
                        }
                        _ => false,
                    };
                if exited {
                    let generation = tab.run_generation;
                    tab.runtime = TabRuntimeState::Exited {
                        status: tab.status.clone(),
                    };
                    self.agent_ui.invalidate();
                    if let Some(machine) = self.machine_mut(host_id) {
                        machine
                            .background
                            .retain(|(_, t)| t.id != tab_id || t.run_generation != generation);
                    }
                } else if !reason.is_empty() {
                    tab.status = sanitize_display_text(&reason, 240);
                }
            }
        }
        true
    }

    fn drain(
        &mut self,
        first: QueuedMessage,
        inbox: &mut BridgeInbox,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = Instant::now();
        let mut bytes = 0;
        let mut messages = 0;
        let mut depth = 0;
        let mut stream_changed = false;
        let mut metadata_changed = false;
        let mut first = Some(first);
        loop {
            if perf_enabled() {
                depth = depth.max(inbox.len() + usize::from(first.is_some()));
            }
            let Some(QueuedMessage { message, queued_at }) =
                first.take().or_else(|| inbox.try_recv())
            else {
                break;
            };
            messages += 1;
            bytes += message.data_bytes();
            if let Some(queued_at) = queued_at {
                let wait = queued_at.elapsed().as_micros();
                perf(|p| {
                    p.queued_samples += 1;
                    p.queue_wait_us_sum += wait;
                    p.queue_wait_us_max = p.queue_wait_us_max.max(wait);
                });
            }
            if self.bridge.is_current(&message) {
                match message {
                    BridgeMessage::Host(
                        host,
                        _,
                        BridgeEvent::TabStream {
                            tab_id,
                            channel,
                            frame,
                        },
                    ) => {
                        stream_changed |= self.handle_tab_frame(&host, &tab_id, channel, frame)
                            && self.tab_is_visible(&host, &tab_id);
                    }
                    event => {
                        self.sync_worktree_context();
                        metadata_changed |= self.apply_bridge_message(event, inbox, cx);
                        self.sync_worktree_context();
                    }
                }
                self.observe_plugin_view();
                self.restore_pending_plugin_focus(window);
                metadata_changed |= self.sync_terminal_interaction(Some(window), cx);
            }
            if bytes > BRIDGE_BYTE_BUDGET - ddg_agents_proto::frame::DATA_CHUNK
                || messages >= BRIDGE_MESSAGE_BUDGET
                || started.elapsed() >= BRIDGE_TIME_BUDGET
            {
                perf(|p| p.budget_yields += u64::from(inbox.len() != 0));
                break;
            }
        }
        if self.focus_ctl.startup_focus && self.active_terminal_target().is_some_and(|(host, _)| self.connection_id(host).is_some()) && self.focus.is_focused(window) {
            self.record_focus_control();
        }
        if self.focus.is_focused(window) { self.advance_focus_control(); }
        self.try_deliver_pending_file_drop(window, cx);
        self.finish_recovery_close(window, cx);
        perf(|p| {
            p.drains += 1;
            p.empty_drains += u64::from(messages == 0);
            p.messages += messages as u64;
            p.data_bytes += bytes as u64;
            p.queue_depth_max = p.queue_depth_max.max(depth);
        });

        if stream_changed || metadata_changed {
            notify(
                cx,
                match (stream_changed, metadata_changed) {
                    (true, true) => "bridge_mixed",
                    (true, false) => "bridge_stream",
                    _ => "bridge_metadata",
                },
            );
        }
    }

    fn apply_bridge_message(
        &mut self,
        event: BridgeMessage,
        inbox: &mut BridgeInbox,
        cx: &mut Context<Self>,
    ) -> bool {
        match event {
            BridgeMessage::Worktree(ticket, result) => return self.apply_worktree_reply(ticket, result, cx),
            BridgeMessage::UpdateResult {
                req_id,
                machine_id,
                result,
            } => self.finish_update(req_id, machine_id, result, cx),
            BridgeMessage::HostsConfigReloaded(cfg) => return self.apply_hosts_config(cfg, cx),
            BridgeMessage::UiPrefsReloaded(prefs) => return self.apply_ui_prefs(prefs),
            BridgeMessage::AgentsReloaded(Ok(cfg)) => {
                if self.agents != cfg
                    && let Some(modal) = self.any_agent_modal_mut().filter(|m| !m.blocked)
                {
                    modal.conflict = true;
                    modal.saved_hint = false;
                }
                self.agent_ui.invalidate();
                self.agents = cfg;
                self.agent_error = None;
            }
            BridgeMessage::AgentsReloaded(Err(err)) => {
                self.agent_error = Some(err);
                if let Some(modal) = self.any_agent_modal_mut().filter(|m| !m.blocked) {
                    modal.conflict = true;
                    modal.saved_hint = false;
                }
            }
            BridgeMessage::ProgramsReloaded(Ok(cfg)) => {
                self.agent_ui.invalidate();
                self.programs = cfg;
            }
            BridgeMessage::ProgramsReloaded(Err(err)) => {
                if !self.programs_warned {
                    self.programs_warned = true;
                    self.notice = Some(err);
                }
            }
            BridgeMessage::RoomIcon(target, reply) => self.apply_room_rpc(target, reply, cx),
            BridgeMessage::TabRenamed { host_id, req_id, tab, .. } => {
                if !self.rename_request_matches(&host_id, req_id) {
                    return false;
                }
                let name = TabView::record_name(&tab);
                if let Some(machine) = self.machine_mut(&host_id) {
                    for current in machine.rooms.iter_mut().flat_map(|room| &mut room.tabs)
                        .chain(machine.background.iter_mut().map(|(_, tab)| tab))
                        .filter(|current| current.id == tab.id)
                    {
                        current.name.clone_from(&name);
                    }
                }
                if let Some(peek) = self.peek.as_mut().filter(|p| p.host == host_id && p.tab.id == tab.id) {
                    peek.tab.name = name;
                }
                self.agent_ui.invalidate();
                self.dismiss_rename(false, cx);
            }
            BridgeMessage::TabRenameFailed { host_id, req_id, message, .. } => {
                if !self.rename_request_matches(&host_id, req_id) {
                    return false;
                }
                if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay {
                    state.saving = false;
                    state.pending_req_id = None;
                    state.error = Some(message);
                }
            }
            BridgeMessage::Host(host_id, generation, event) => {
                self.handle_host_event(&host_id, generation, event, inbox, cx)
            }
            BridgeMessage::DiscoveredCandidates {
                ssh_hosts,
                docker_containers,
            } => {
                if let Some(modal) = self.any_machine_modal_mut() {
                    modal.ssh_candidates = ssh_hosts;
                    modal.docker_candidates = docker_containers;
                }
            }
            BridgeMessage::InstallProgress {
                req_id,
                machine_id,
                progress,
            } => {
                if let Some(mid) = machine_id {
                    if let Some(machine) = self.machine_mut(&mid)
                        && machine.install_req_id == Some(req_id)
                    {
                        machine.installing_progress = Some(progress);
                    }
                } else if let Some(modal) = self.any_machine_modal_mut()
                    && matches!(modal.test_state, TestState::Installing { req_id: r, .. } if r == req_id)
                {
                    modal.test_state = TestState::Installing { req_id, progress };
                }
            }
            BridgeMessage::InstallResult {
                req_id,
                machine_id: Some(mid),
                result,
            } => {
                self.finish_machine_install(&mid, req_id, result);
            }
            BridgeMessage::TestConnectionResult { req_id, result }
            | BridgeMessage::InstallResult {
                req_id,
                machine_id: None,
                result,
            } => {
                if let Some(modal) = self.any_machine_modal_mut()
                    && matches!(modal.test_state, TestState::Running { req_id: r } | TestState::Installing { req_id: r, .. } if r == req_id)
                {
                    modal.test_state = match result {
                        Ok(host_id) => TestState::Success { host_id },
                        Err((kind, message)) => {
                            let copy_hint = modal.build_copy_hint(kind);
                            TestState::Failed {
                                kind,
                                message: sanitize_display_text(&message, 1024),
                                copy_hint,
                            }
                        }
                    };
                }
            }
            BridgeMessage::Error(message) => {
                self.notice = Some(message);
            }
        }
        true
    }

    #[cfg(test)]
    fn section_collapsed(&self, key: &str) -> bool {
        self.scale.ui_prefs.collapsed_sections.contains(key)
    }

    fn toggle_section(&mut self, key: &str) {
        if !self.scale.ui_prefs.collapsed_sections.remove(key) {
            self.scale.ui_prefs.collapsed_sections.insert(key.to_owned());
        }
        self.save_ui_prefs();
    }

    fn programs_for(&self, machine: Option<&MachineView>) -> &ProgramsConfig {
        if machine.is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. })) {
            &self.programs
        } else {
            &BUILTIN_PROGRAMS
        }
    }

    fn named_program_icon(programs: &ProgramsConfig, key: &str) -> ResolvedProgramIcon {
        let program = programs
            .programs
            .iter()
            .chain(&BUILTIN_PROGRAMS.programs)
            .find(|p| p.icon == key);
        ResolvedProgramIcon::new(key, program)
    }

    fn resolve_tab_identity(&self, machine: &MachineView, tab: &TabView) -> TabIdentity {
        let mut identity = self.automatic_tab_identity(machine, tab);
        if let Some(alias) = &tab.name {
            identity.name = alias.clone().into();
        }
        identity
    }

    fn automatic_tab_identity(&self, machine: &MachineView, tab: &TabView) -> TabIdentity {
        let local = matches!(machine.profile.transport, HostTransport::Local { .. });
        let programs = self.programs_for(Some(machine));
        let by_comm = |name: &str| programs.find_by_token(name, |m| &m.comms);
        let profile = tab
            .agent_profile
            .as_deref()
            .and_then(|id| self.agents.find(id));
        let explicit_icon = profile
            .and_then(|p| p.icon.as_deref())
            .filter(|key| local || (!key.ends_with(".svg") && !key.ends_with(".png")));
        let profile_argv = profile.map(|p| {
            p.host_overrides
                .get(&machine.profile.id)
                .and_then(|o| o.argv.as_ref())
                .unwrap_or(&p.argv)
        });
        let profile_launcher = || {
            profile_argv
                .and_then(|argv| argv.first())
                .and_then(|raw| process_arg_name(raw, true))
        };
        let app = tab
            .activity
            .as_ref()
            .filter(|_| tab.is_running())
            .and_then(|a| a.agent_status.as_ref())
            .and_then(|status| status.app.as_deref())
            .and_then(|raw| {
                let raw = strip_bare_backup_title(raw);
                let name = short_name(raw, 64)?;
                let program = programs.find_by_token(raw, |m| &m.osc_apps);
                Some((name, program))
            });
        let command_name = |name: String, program: Option<&ProgramDefinition>| {
            program
                .and_then(|p| p.command.as_deref())
                .and_then(|command| short_name(command, 64))
                .unwrap_or(name)
        };
        let from_program = |name: String, program: Option<&ProgramDefinition>| TabIdentity {
            name: name.into(),
            icon: ResolvedProgramIcon::new(program.map_or("", |p| p.icon.as_str()), program),
        };
        let from_app = |(name, program)| from_program(command_name(name, program), program);

        let foreground = tab.activity.as_ref().and_then(|a| a.foreground.as_ref());
        if let Some(fg) = foreground {
            let comm = normalize_process_name(&fg.comm);
            let script = fg
                .script_hint
                .as_deref()
                .and_then(|raw| process_arg_name(raw, false));
            let evidence = if fg.script_hint.is_some() {
                script.as_deref()
            } else {
                comm.as_deref()
            };
            let mut identity = if let Some(script) = script.as_ref() {
                let program = programs
                    .find_by_token(script, |m| &m.script_hints)
                    .or_else(|| {
                        programs.find_by_token(strip_script_extension(script), |m| &m.script_hints)
                    })
                    .or_else(|| {
                        programs.find_by_token(fg.script_hint.as_deref()?, |m| &m.script_hints)
                    });
                let mut identity = from_program(command_name(script.clone(), program), program);
                if program.is_none() {
                    identity.icon = Self::named_program_icon(programs, "program");
                }
                identity
            } else if let Some(comm) = comm.as_ref() {
                let program = by_comm(comm).or_else(|| by_comm(&fg.comm));
                if fg.script_hint.is_none()
                    && !program.is_some_and(|p| p.shell)
                    && is_interpreter_name(comm)
                {
                    app.map_or_else(|| from_program(comm.clone(), program), from_app)
                } else {
                    from_program(comm.clone(), program)
                }
            } else {
                from_program("Terminal".into(), None)
            };
            if let Some(key) = explicit_icon
                && let Some(launcher) = profile_launcher()
            {
                let matches_launcher =
                    evidence.is_some_and(|name| name.eq_ignore_ascii_case(&launcher));
                let matches_wrapped_script = comm
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&launcher))
                    && script.as_deref().is_some_and(|script| {
                        profile_argv
                            .and_then(|argv| argv.get(1))
                            .and_then(|raw| process_arg_name(raw, false))
                            .is_some_and(|configured| configured.eq_ignore_ascii_case(script))
                    });
                if matches_launcher || matches_wrapped_script {
                    identity.icon = Self::named_program_icon(programs, key);
                }
            }
            return identity;
        }

        let mut identity = app
            .map(from_app)
            .or_else(|| {
                let argv0 = process_arg_name(tab.argv0.as_deref()?, true)?;
                let program = by_comm(&argv0);
                Some(from_program(argv0, program))
            })
            .or_else(|| {
                let id = tab.agent_profile.as_deref()?;
                let program = programs
                    .find_by_token(id, |m| &m.agent_profiles)
                    .or_else(|| profile_launcher().as_deref().and_then(by_comm));
                let command = program
                    .and_then(|p| p.command.as_deref())
                    .and_then(|command| short_name(command, 64));
                let label = profile.and_then(|p| short_name(&p.label, DISPLAY_TEXT_LIMIT));
                let preset_label = profile
                    .zip(find_agent_preset(id))
                    .is_some_and(|(p, preset)| p.label == preset.label);
                let name = if preset_label {
                    command.or(label)
                } else {
                    label.or(command)
                }
                .or_else(|| program.and_then(|p| short_name(&p.id, 64)))?;
                Some(from_program(name, program))
            })
            .or_else(|| {
                tab.title
                    .starts_with("π - ")
                    .then(|| from_program("pi".into(), by_comm("pi")))
            })
            .unwrap_or_else(|| from_program("Terminal".into(), None));
        if let Some(key) = explicit_icon {
            identity.icon = Self::named_program_icon(programs, key);
        }
        identity
    }

    fn top_tab_label(&self, machine: &MachineView, tab: &TabView) -> TabIdentity {
        self.agent_ui
            .tab_labels
            .borrow_mut()
            .entry(machine.profile.id.clone())
            .or_default()
            .entry(tab.id.clone())
            .or_insert_with(|| self.resolve_tab_identity(machine, tab))
            .clone()
    }

    fn display_agent_icon(
        &self,
        host: &str,
        icon_style: &ResolvedProgramIcon,
        size: f32,
    ) -> AnyElement {
        let remote = self
            .machine(host)
            .is_none_or(|m| !matches!(m.profile.transport, HostTransport::Local { .. }));
        let dir = self
            .scale.ui_prefs_path
            .as_ref()
            .map(|path| path.with_file_name("icons"));
        let path = self
            .assets
            .resolve_icon_key(dir.as_deref(), &icon_style.key, remote);
        if path == Icon::Terminal.path() {
            icon(Icon::Terminal, size, rgb(0xababab)).into_any_element()
        } else if icon_style.tint && !path.starts_with("custom/") {
            svg()
                .path(path)
                .size(px(size))
                .flex_none()
                .text_color(rgb(icon_style.tint_color))
                .into_any_element()
        } else {
            img(ImageSource::Resource(Resource::Embedded(path)))
                .size(px(size))
                .flex_none()
                .into_any_element()
        }
    }

    fn tab_status_badge(&self, state: AgentState, unread: bool) -> AnyElement {
        let size = self.scale.current.px(11.);
        match state {
            AgentState::Working if self.spinner_task.is_some() => {
                let slots = self.spinner_slots.clone();
                canvas(
                    move |bounds, window, _| {
                        let mask = window.content_mask();
                        if mask.bounds.intersects(&bounds) {
                            slots.borrow_mut().push((bounds, mask));
                        }
                    },
                    |_, _, _, _| (),
                )
                .size(px(size))
                .flex_none()
                .into_any_element()
            }
            AgentState::Working => icon(Icon::Spinner, size, rgb(0x92b6ff)).into_any_element(),
            AgentState::Blocked => div()
                .text_color(rgb(0xf2ca80))
                .child("!")
                .into_any_element(),
            AgentState::Error => div()
                .text_color(rgb(0xff9292))
                .child("Error")
                .into_any_element(),
            AgentState::Done if unread => div()
                .size(px(self.scale.current.px(5.)))
                .rounded_full()
                .bg(rgb(0x8ad3a6))
                .into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn agent_rows(&self) -> Rc<Vec<Row>> {
        self.agent_ui
            .tree
            .get_or_init(|| {
                perf(|p| p.sidebar_rebuilds += 1);
                Rc::new(self.build_agent_rows())
            })
            .clone()
    }

    fn build_agent_rows(&self) -> Vec<Row> {
        let parent_key = |host: &str, tab: &TabView| {
            let (parent_host, parent) = tab.parent.as_ref()?;
            let profile = match parent_host {
                None => host,
                Some(id) => self
                    .machines
                    .iter()
                    .find(|m| m.has_live_catalog() && m.connected_host_id.as_ref() == Some(id))?
                    .profile
                    .id
                    .as_str(),
            };
            Some(format!("{profile}:{parent}"))
        };
        let mut catalog = HashMap::new();
        let mut entries = Vec::new();
        for machine in self.machines.iter().filter(|m| m.has_live_catalog()) {
            let host = &machine.profile.id;
            let rows = machine
                .rooms
                .iter()
                .flat_map(|room| {
                    let label = room.label();
                    room.tabs
                        .iter()
                        .map(move |tab| (&room.id, label.clone(), tab, false))
                })
                .chain(
                    machine
                        .background
                        .iter()
                        .map(|(room, tab)| (room, "Background".into(), tab, true)),
                );
            for (room, label, tab, background) in rows {
                let key = format!("{host}:{}", tab.id);
                let parent = parent_key(host, tab);
                let visible_label = (!background).then(|| {
                    if label.is_empty() { "Terminal".into() } else { label.clone() }
                });
                catalog.insert(key.clone(), (visible_label.clone(), parent.clone()));

                let activity = tab.activity.as_ref();
                let status = activity.and_then(|a| a.agent_status.as_ref());
                if background && !tab.is_running()
                    || !background
                        && (!tab.is_selectable() || status.is_none() && tab.agent_profile.is_none())
                {
                    continue;
                }
                let title = tab.name.clone().unwrap_or_else(|| {
                    let title = status
                        .and_then(|s| s.title.as_deref())
                        .filter(|s| !s.is_empty())
                        .or_else(|| tab.automatic_title())
                        .or(tab.agent_profile.as_deref())
                        .unwrap_or(&tab.id);
                    sanitize_display_text(title, DISPLAY_TEXT_LIMIT)
                });
                entries.push(AgentEntry {
                    key,
                    host: host.clone(),
                    room: room.clone(),
                    tab: tab.id.clone(),
                    parent,
                    name: tab.name.clone(),
                    title,
                    location: format!("{label} · {}", machine.profile.label),
                    room_label: visible_label.unwrap_or(label),
                    message: status
                        .and_then(|s| s.msg.as_ref())
                        .map(|s| sanitize_display_text(s, 240)),
                    background,
                    state: match status.map(|s| s.state) {
                        Some(state)
                            if tab.is_running()
                                || matches!(state, AgentState::Done | AgentState::Error) =>
                        {
                            state
                        }
                        _ => AgentState::Idle,
                    },
                    status_ms: status.map(|s| s.status_ms),
                    unread: activity.is_some_and(|a| a.activity_seq > a.seen_seq),
                    icon_key: self.top_tab_label(machine, tab).icon.key,
                });
            }
        }
        for entry in entries.iter_mut().filter(|entry| entry.background) {
            let mut seen = HashSet::from([entry.key.as_str()]);
            let mut parent = entry.parent.as_deref();
            while let Some(key) = parent.filter(|key| seen.insert(*key)) {
                let Some((label, next)) = catalog.get(key) else {
                    break;
                };
                if let Some(label) = label {
                    entry.room_label.clone_from(label);
                    break;
                }
                parent = next.as_deref();
            }
        }
        build_agent_tree(entries, &self.scale.ui_prefs)
    }

    fn visible_agent_items<'a>(&self, rows: &'a [Row]) -> Vec<VisibleAgentItem<'a>> {
        visible_agent_items(
            rows,
            &self.scale.ui_prefs.collapsed_sections,
            &self.collapsed_agent_parents,
        )
    }

    fn visible_agent_rows<'a>(&self, rows: &'a [Row]) -> impl Iterator<Item = &'a Row> + use<'a> {
        self.visible_agent_items(rows)
            .into_iter()
            .filter_map(|item| match item {
                VisibleAgentItem::Agent(row) => Some(row),
                VisibleAgentItem::GroupHeader { .. } => None,
            })
    }

    fn agent_now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
    }

    fn sync_agent_age(&mut self, cx: &mut Context<Self>) {
        let has_time = self
            .visible_agent_rows(&self.agent_rows())
            .any(|row| row.entry.status_ms.is_some_and(|ms| ms > 0));
        if !has_time {
            self.agent_age_task = None;
        } else if self.agent_age_task.is_none() {
            self.agent_age_task = Some(cx.spawn(async |desktop, cx| {
                let executor = cx.background_executor().clone();
                loop {
                    executor.timer(Duration::from_secs(60)).await;
                    if desktop.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn has_visible_working_spinner(&self) -> bool {
        // An opaque Desktop overlay must cover the original static icon, not a
        // sibling-layer icon. A visible window does not need keyboard focus.
        if self.active_overlay.is_some() {
            return false;
        }
        let working = |tab: &TabView| {
            tab.is_running()
                && tab
                    .activity
                    .as_ref()
                    .and_then(|a| a.agent_status.as_ref())
                    .is_some_and(|s| s.state == AgentState::Working)
        };
        self.visible_agent_rows(&self.agent_rows())
            .any(|row| row.entry.state == AgentState::Working)
            || if let Some(peek) = &self.peek {
                self.machine(&peek.host)
                    .is_some_and(MachineView::is_connected)
                    && working(&peek.tab)
            } else {
                self.is_active_connected()
                    && self
                        .room()
                        .is_some_and(|room| room.tabs.iter().any(working))
            }
    }

    fn sync_spinner(&mut self, cx: &mut Context<Self>) {
        if !self.has_visible_working_spinner() {
            self.spinner_task = None;
        } else if self.spinner_task.is_none() {
            self.spinner_task = Some(self.spinner.update(cx, |clock, cx| {
                let painted = clock.painted.clone();
                cx.spawn(async move |clock, cx| {
                    let executor = cx.background_executor().clone();
                    loop {
                        // No paints in an occluded window: park until a badge is drawn again.
                        painted.notified().await;
                        executor.timer(SPINNER_INTERVAL).await;
                        if clock
                            .update(cx, |clock, cx| {
                                if !clock.slots.borrow().is_empty() {
                                    clock.frame = (clock.frame + 1) % 8;
                                    notify(cx, "spinner");
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            }));
        }
    }

    fn primary_action(button: Stateful<Div>, enabled: bool) -> Stateful<Div> {
        crate::widgets::primary_action(button, enabled)
    }

    fn action_button(cx: &mut Context<Self>, id: impl Into<ElementId>, label: impl IntoElement, action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> Stateful<Div> {
        crate::widgets::action_button(cx, id, label, action)
    }

    fn action_button_with_style(cx: &mut Context<Self>, id: impl Into<ElementId>, label: impl IntoElement, enabled: bool, style: impl FnOnce(Stateful<Div>) -> Stateful<Div>, action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> Stateful<Div> {
        crate::widgets::action_button_with_style(cx, id, label, enabled, style, action)
    }

    // GPUI accepts only one hover refinement per element.
    fn segmented_choice(
        button: Stateful<Div>,
        selected: bool,
        enabled: bool,
        hover_bg: u32,
    ) -> Stateful<Div> {
        crate::widgets::segmented_choice(button, selected, enabled, hover_bg)
    }

    fn warning_action(button: Stateful<Div>) -> Stateful<Div> {
        button.text_color(rgb(0xe5c07b))
            .font_weight(FontWeight::SEMIBOLD)
            .hover(|s| s.bg(rgb(0x4a3b20)).text_color(rgb(0xf6dfaa)))
    }

    fn agent_sidebar_status_icon(&self, state: AgentState, unread: bool) -> Div {
        let ring = |color| {
            div()
                .size(px(self.scale.current.px(8.)))
                .rounded_full()
                .border_1()
                .border_color(rgb(color))
        };
        div()
            .flex()
            .flex_none()
            .w(px(self.scale.current.px(13.)))
            .items_center()
            .justify_center()
            .child(match state {
                AgentState::Working => self.tab_status_badge(state, unread),
                AgentState::Blocked => div()
                    .text_color(rgb(0xf2ca80))
                    .child("!")
                    .into_any_element(),
                AgentState::Error => ring(0xff9292)
                    .size(px(self.scale.current.px(12.)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(rgb(0xff9292))
                    .child("!")
                    .into_any_element(),
                AgentState::Done if unread => self.tab_status_badge(state, true),
                AgentState::Done => ring(0x5d8f73).into_any_element(),
                AgentState::Idle => ring(0x6e737c).into_any_element(),
            })
    }

    fn toggle_agent_parent(&mut self, key: &str) {
        if !self.collapsed_agent_parents.remove(key) {
            self.collapsed_agent_parents.insert(key.to_owned());
        }
    }

    fn sidebar_pane(id: &'static str, grow: f32) -> Div {
        let mut pane = div()
            .debug_selector(move || id.into())
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap_1();
        let style = pane.style();
        style.flex_grow = Some(grow);
        style.flex_shrink = Some(1.);
        style.flex_basis = Some(px(0.).into());
        pane
    }

    fn sidebar_heading(&self) -> Div {
        div()
            .flex()
            .flex_none()
            .min_h(px(self.scale.current.px(17.)))
            .items_center()
            .justify_center()
    }

    fn sidebar_label(&self, id: &'static str, label: &'static str) -> Div {
        div()
            .debug_selector(move || id.into())
            .min_w_0()
            .text_size(px(self.scale.current.px(10.)))
            .font_weight(FontWeight::NORMAL)
            .text_color(rgb(0x7c828b))
            .whitespace_nowrap()
            .truncate()
            .child(label)
    }

    fn agent_sidebar(&self, sidebar: f32, grow: f32, cx: &mut Context<Self>) -> Div {
        let tooltip_width = self.scale.current.px(306.);
        let compact = sidebar <= self.scale.current.px(SIDEBAR_COMPACT_MAX);
        let rows = self.agent_rows();
        let heading = self
            .sidebar_heading()
            .child(self.sidebar_label("agents-section", "Agents"));
        let mut list = div()
            .id("agents-scroll")
            .debug_selector(|| "agents-scroll".into())
            .min_h_0()
            .overflow_y_scroll()
            .flex_1();
        let target = self.active_terminal_target();
        let now = Self::agent_now_ms();
        let items = self.visible_agent_items(&rows);
        for item in items {
            let row = match item {
                VisibleAgentItem::Agent(row) => row,
                VisibleAgentItem::GroupHeader { section, collapsed } => {
                    let key = section.section_key();
                    list = list.child(
                        crate::widgets::action_button(
                            cx,
                            key,
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(icon(
                                    if collapsed {
                                        Icon::ChevronRight
                                    } else {
                                        Icon::ChevronDown
                                    },
                                    self.scale.current.px(10.),
                                    rgb(0xa0a5af),
                                ))
                                .child(section.label()),
                            move |this, _, _| this.toggle_section(key),
                        )
                        .mt_1()
                        .text_color(rgb(0xb6bbc1))
                        .debug_selector(|| key.into()),
                    );
                    continue;
                }
            };
            let entry = row.entry.clone();
            let active =
                target.is_some_and(|(host, tab)| host == entry.host && tab.id == entry.tab);
            let icon_style = self
                .agent_ui
                .tab_labels
                .borrow()
                .get(&entry.host)
                .and_then(|tabs| tabs.get(&entry.tab))
                .map(|identity| identity.icon.clone())
                .unwrap_or_else(|| {
                    Self::named_program_icon(
                        self.programs_for(self.machine(&entry.host)),
                        &entry.icon_key,
                    )
                });
            let depth = row.depth.min(4);
            let step = self.scale.current.px(if compact { 10. } else { 14. });
            let guide = |i: usize| step * i as f32 + self.scale.current.px(6.5);
            let stroke = rgb(0x3a3f47);
            let branch = div()
                .relative()
                .w(px(step * depth as f32))
                .h_full()
                .flex_none()
                .children(
                    (0..depth.saturating_sub(1))
                        .filter(|&i| row.ancestor_has_next[i + 1])
                        .map(|i| {
                            let selector = format!("agent-guide:{}:{i}", entry.key);
                            div()
                                .absolute()
                                .left(px(guide(i)))
                                .top_0()
                                .bottom_0()
                                .w(px(1.))
                                .bg(stroke)
                                .debug_selector(move || selector.clone())
                        }),
                )
                .when(depth > 0, |d| {
                    let offset = px(guide(depth - 1));
                    d.child(
                        div()
                            .absolute()
                            .left(offset)
                            .top_0()
                            .w(px(step - self.scale.current.px(6.5)))
                            .h_1_2()
                            .border_l_1()
                            .border_b_1()
                            .border_color(stroke)
                            .rounded_bl(px(self.scale.current.px(4.))),
                    )
                    .when(!row.is_last_sibling, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left(offset)
                                .top_1_2()
                                .bottom_0()
                                .w(px(1.))
                                .bg(stroke),
                        )
                    })
                });
            let can_pin = entry.parent.is_none();
            let label = entry.sidebar_label();
            let text = div()
                .min_w_0()
                .flex_1()
                .truncate()
                .text_color(rgb(if active { 0xffffff } else { 0xd4d7dd }));
            #[cfg(test)]
            let text = text.debug_selector(|| format!("agent-row-text:{}:{label}", entry.key));
            let mut title = div()
                .flex()
                .h_full()
                .min_w_0()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .h_full()
                        .items_center()
                        .when(depth > 0, |d| d.child(branch))
                        .child(self.display_agent_icon(&entry.host, &icon_style, self.scale.current.px(13.))),
                )
                .when(row.pinned && can_pin, |d| {
                    d.child(icon(Icon::Pin, self.scale.current.px(10.), rgb(0xe5c07b)))
                })
                .child(text.child(label));
            if !compact && can_pin && self.hovered_agent.as_deref() == Some(&entry.key) {
                let pin = entry.key.clone();
                let pin_sel = pin.clone();
                let pinned = row.pinned;
                title = title.child(
                    crate::widgets::action_button(
                        cx,
                        stable_elem_id("agent-pin", &[&pin]),
                        icon(
                            Icon::Pin,
                            self.scale.current.px(9.),
                            rgb(if pinned { 0xe5c07b } else { 0xb6bbc1 }),
                        ),
                        move |this, _, _| this.toggle_agent_pin(&pin),
                    )
                    .px_0p5()
                    .debug_selector(move || format!("agent-pin:{pin_sel}"))
                    .tooltip(move |_, cx| {
                        cx.new(|_| {
                            AgentTooltip(if pinned { "Unpin" } else { "Pin" }.into(), tooltip_width)
                        })
                        .into()
                    }),
                );
            }
            if row.has_children {
                let collapsed = self.collapsed_agent_parents.contains(&entry.key);
                let urgent = collapsed
                    && row
                        .descendant_urgent
                        .is_some_and(|g| g <= StatusGroup::Working);
                let toggle = entry.key.clone();
                let selector = format!("agent-tree-toggle:{toggle}");
                title = title.child(
                    crate::widgets::action_button(
                        cx,
                        SharedString::from(selector.clone()),
                        div()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .child(icon(
                                if collapsed {
                                    Icon::ChevronRight
                                } else {
                                    Icon::ChevronDown
                                },
                                self.scale.current.px(10.),
                                rgb(0xb6bbc1),
                            ))
                            .when(urgent, |d| {
                                d.child(
                                    div()
                                        .size(px(self.scale.current.px(4.)))
                                        .rounded_full()
                                        .bg(rgb(0xf2ca80)),
                                )
                            }),
                        move |this, _, _| this.toggle_agent_parent(&toggle),
                    )
                    .flex_none()
                    .debug_selector(move || selector.clone())
                    .tooltip(move |_, cx| {
                        let label = if collapsed {
                            "Expand descendants"
                        } else {
                            "Collapse descendants"
                        };
                        cx.new(|_| AgentTooltip(label.into(), tooltip_width)).into()
                    }),
                );
            }
            let age = entry.status_ms.and_then(|ms| format_relative_age(ms, now));
            if !compact && let Some(age) = &age {
                title = title.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(rgb(0x7c828d))
                        .child(age.clone()),
                );
            }
            title = title.child(self.agent_sidebar_status_icon(entry.state, entry.unread))
                .children(self.plugin_badge_slot(&entry.host, &entry.room, &entry.tab));
            let key: SharedString = entry.key.clone().into();
            let hover_key = entry.key.clone();
            let selector = format!("agent-row:{}", entry.key);
            list = list.child(
                div()
                    .id(key)
                    .debug_selector(move || selector.clone())
                    .cursor_pointer()
                    .relative()
                    .px_1()
                    .h(px(self.scale.current.px(24.)))
                    .flex_none()
                    .on_hover(cx.listener(move |this, hovered, _, cx| {
                        if *hovered {
                            this.hovered_agent = Some(hover_key.clone());
                        } else if this.hovered_agent.as_ref() == Some(&hover_key) {
                            this.hovered_agent = None;
                        }
                        cx.notify();
                    }))
                    .min_w_0()
                    .rounded_md()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .overflow_hidden()
                    .when(active, |s| s.bg(rgb(0x2a2d33)))
                    .when(!active, |s| s.hover(|s| s.bg(rgb(0x24272c))))
                    .child(title)
                    .tooltip({
                        let state = match entry.state {
                            AgentState::Blocked => "Blocked",
                            AgentState::Error => "Error",
                            AgentState::Working => "Working",
                            AgentState::Done if entry.unread => "Done (unread)",
                            AgentState::Done => "Done",
                            AgentState::Idle => "Idle",
                        };
                        let label = format!(
                            "{} · {} · {state}{}{}",
                            entry.title,
                            entry.location,
                            age.map_or_else(String::new, |age| format!(" · {age}")),
                            entry
                                .message
                                .as_ref()
                                .map(|msg| format!(" · Session report: {msg}"))
                                .unwrap_or_default()
                        );
                        move |_, cx| {
                            cx.new(|_| AgentTooltip(label.clone(), tooltip_width))
                                .into()
                        }
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_agent(&entry, window);
                        cx.notify();
                    })),
            );
        }
        Self::sidebar_pane("agents-pane", grow).child(heading).child(list)
    }

    fn toggle_agent_pin(&mut self, key: &str) {
        if !self
            .agent_rows()
            .iter()
            .any(|row| row.entry.key == key && row.entry.parent.is_none())
        {
            return;
        }
        let pins = &mut self.scale.ui_prefs.pinned_agents;
        if let Some(i) = pins.iter().position(|id| id == key) {
            pins.remove(i);
        } else if pins.len() < 256 {
            pins.push(key.to_owned());
        } else {
            return;
        }
        self.agent_ui.invalidate();
        let rows = self.agent_rows();
        if let Some(row_index) = rows.iter().position(|r| r.entry.key == key) {
            self.reveal_agent_row(&rows, row_index);
        }
        self.save_ui_prefs();
    }

    fn reveal_agent_row(&mut self, rows: &[Row], row_index: usize) -> bool {
        let row = &rows[row_index];
        let changed = self.scale.ui_prefs.collapsed_sections.remove(row.section.section_key());
        let mut depth = row.depth;
        for ancestor in rows[..row_index].iter().rev() {
            if depth == 0 {
                break;
            }
            if ancestor.depth < depth {
                self.collapsed_agent_parents.remove(&ancestor.entry.key);
                depth = ancestor.depth;
            }
        }
        changed
    }

    fn aggregate_badge_entries<'a>(tabs: impl Iterator<Item = &'a TabView>) -> Vec<(u32, String)> {
        const COLORS: [u32; 4] = [0xf2ca80, 0xff9292, 0x92b6ff, 0x8ad3a6];
        let mut summary = [0u32; 4];
        for activity in tabs
            .filter(|t| t.is_running())
            .filter_map(|tab| tab.activity.as_ref())
        {
            let Some(status) = &activity.agent_status else {
                continue;
            };
            let index = match status.state {
                AgentState::Blocked => 0,
                AgentState::Error => 1,
                AgentState::Working => 2,
                AgentState::Done if activity.activity_seq > activity.seen_seq => 3,
                _ => continue,
            };
            summary[index] += 1;
        }
        summary
            .into_iter()
            .enumerate()
            .filter(|&(_, n)| n > 0)
            .map(|(i, n)| (COLORS[i], n.to_string()))
            .collect()
    }

    fn aggregate_badge<'a>(
        &self,
        tabs: impl Iterator<Item = &'a TabView>,
        compact: bool,
    ) -> Option<AnyElement> {
        let entries = Self::aggregate_badge_entries(tabs);
        let first_color = entries.first()?.0;
        Some(if compact {
            div()
                .size(px(self.scale.current.px(5.)))
                .flex_none()
                .rounded_full()
                .bg(rgb(first_color))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_none()
                .gap_1()
                .children(entries.into_iter().map(|(color, count)| {
                    div().text_xs().text_color(rgb(color)).child(count)
                }))
                .into_any_element()
        })
    }

    fn render_room_row(
        &self,
        host_id: &str,
        room: &RoomView,
        indented: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let scale = self.scale.current;
        let key = RoomKey {
            host_id: host_id.to_owned(),
            room_id: room.id.clone(),
        };
        let is_active = self.active_host_id == host_id
            && self.active_room_id.as_ref() == Some(&room.id)
            && room.active_scope.is_none();
        let is_hovered = self.hovered_room.as_ref() == Some(&key);
        let parts = [host_id, room.id.as_str()];
        let key_hover = key.clone();
        let key_edit = key.clone();
        let key_click = key.clone();

        div()
            .id(stable_elem_id("room", &parts))
            .debug_selector(move || format!("room-row:{host_id}:{}", room.id))
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_room = Some(key_hover.clone());
                } else if this.hovered_room.as_ref() == Some(&key_hover) {
                    this.hovered_room = None;
                }
                cx.notify();
            }))
            .pl(px(scale.px(if indented { 7. } else { 3.5 })))
            .pr_1()
            .py_0p5()
            .rounded_sm()
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_pointer()
            .when(is_active, |row| row.bg(rgb(0x373737)))
            .hover(|s| s.bg(rgb(if is_active { 0x373737 } else { 0x262626 })))
            .child(room_badge(scale, room.id.as_str(), &room.label(), self.room_badge_image(host_id, room), false)
                .debug_selector(|| format!("room-icon:{}:{}", parts[0], parts[1])))
            .child(div().flex_1().min_w_0().truncate().child(room.label()))
            .children(self.aggregate_badge(room.tabs.iter().filter(|tab| tab.is_selectable()), compact))
            .child(
                icon_box(px(scale.px(17.)))
                    .id(stable_elem_id("edit-room", &parts))
                    .debug_selector(|| format!("room-edit:{}:{}", parts[0], parts[1]))
                    .when(is_hovered, |slot| {
                        slot.group(ICON_HOVER_GROUP)
                            .rounded_sm()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x505050)))
                            .child(hover_icon(Icon::Pencil, scale.px(10.), 0x9a9a9a))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                let Some(room) = this.machine(&key_edit.host_id).and_then(|m| {
                                    m.rooms.iter().find(|r| r.id == key_edit.room_id)
                                }) else {
                                    return;
                                };
                                this.open_rename(
                                    RenameTarget::Room(key_edit.clone()),
                                    room.name.clone().unwrap_or_default(),
                                    window,
                                    cx,
                                );
                            }))
                    }),
            )
            .children(self.room_worktree_action(&key, room, is_hovered, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.leave_worktree_keyboard();
                this.select_sidebar_scope(&key_click, None, window, cx);
                if this.focus.is_focused(window) {
                    this.record_focus_control();
                    this.advance_focus_control();
                }
                cx.notify();
            }))
    }

    fn sidebar_rooms(&self, m: &MachineView, indented: bool, compact: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if m.has_live_catalog() {
            return m.rooms.iter().filter(|room| room.is_selectable())
                .map(|room| self.render_room_tree(m, room, indented, compact, cx)).collect();
        }
        if !m.show_cached_room_list() { return Vec::new(); }
        let hid = &m.profile.id;
        let status = match m.conn_state {
            ConnectionState::Connected { .. } => "Syncing rooms…",
            ConnectionState::Connecting => "Connecting…",
            ConnectionState::Reconnecting { .. } => "Reconnecting…",
            _ => "Offline",
        };
        let inset = px(self.scale.current.px(if indented { 17. } else { 5. }));
        let mut items = vec![div().debug_selector(|| format!("cached-rooms-status:{hid}"))
            .pl(inset).pr_1().py_0p5().text_xs().truncate().flex_none().text_color(rgb(0x8a8a8a))
            .child(if m.cached_rooms.is_empty() { status.to_owned() } else { format!("{status} · Cached") })
            .into_any_element()];
        items.extend(m.cached_rooms.iter().map(|entry| {
            div().debug_selector(|| format!("cached-room-row:{hid}:{}", entry.room_id))
                .pl(inset).pr_1().py_0p5().flex_none().flex().items_center().gap_2()
                .text_color(rgb(0x8a8a8a))
                .child(room_badge(self.scale.current, &entry.room_id, &entry.display_label, None, false))
                .child(div().flex_1().min_w_0().truncate().child(entry.display_label.clone()))
                .into_any_element()
        }));
        items
    }

    fn room_sidebar(&self, sidebar: f32, grow: f32, cx: &mut Context<Self>) -> Div {
        let scale = self.scale.current;
        let compact = sidebar <= scale.px(SIDEBAR_COMPACT_MAX);
        let grouped = self.show_machine_sections();
        let control_size = px(scale.px(17.));
        let label = self.sidebar_label("rooms-section", "Rooms");
        let header = if grouped {
            self.sidebar_heading().child(label)
        } else {
            self.sidebar_heading()
                .child(div().w(control_size).flex_none())
                .child(div().flex_1().min_w_0().flex().justify_center().child(label))
                .child(
                    icon_box(control_size)
                        .id("add-room")
                        .debug_selector(|| "add-room".into())
                        .group(ICON_HOVER_GROUP)
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x262626)))
                        .child(hover_icon(Icon::Plus, scale.px(12.), 0x9a9a9a))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.new_room(window, cx);
                            cx.notify();
                        })),
                )
        };

        let items = if !grouped {
            self.machines.first().map(|m| self.sidebar_rooms(m, false, compact, cx)).unwrap_or_default()
        } else {
            let mut sections = Vec::new();
            for m in &self.machines {
                let hid = m.profile.id.clone();
                let hid_hover = hid.clone();
                let hid_edit = hid.clone();
                let hid_toggle = hid.clone();
                let hid_add = hid.clone();
                let dot_color = m.status_dot_color();
                let chevron = if m.collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                };
                let label = sanitize_display_text(&m.profile.label, DISPLAY_TEXT_LIMIT);
                let is_active_empty = (!m.has_live_catalog() || m.rooms.is_empty()) && self.active_host_id == hid;
                let is_remote = !matches!(m.profile.transport, HostTransport::Local { .. });
                let is_hovered = self.hovered_machine.as_deref() == Some(hid.as_str());
                let edit = is_remote.then(|| {
                    icon_box(control_size)
                        .id(stable_elem_id("machine-edit", &[&hid]))
                        .when(is_hovered, |button| {
                            button
                                .group(ICON_HOVER_GROUP)
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x373737)))
                                .child(hover_icon(Icon::Pencil, scale.px(10.), 0x888888))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_edit_machine(&hid_edit, window);
                                    cx.notify();
                                }))
                        })
                });

                let section_header =
                    div()
                        .id(stable_elem_id("machine-hdr", &[&hid]))
                        .flex_none()
                        .group(MACHINE_HEADER_GROUP)
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_1()
                        .py_0p5()
                        .mt_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(is_active_empty, |el| el.bg(rgb(0x373737)))
                        .hover(|s| s.bg(rgb(0x242424)))
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.hovered_machine = Some(hid_hover.clone());
                            } else if this.hovered_machine.as_deref() == Some(hid_hover.as_str()) {
                                this.hovered_machine = None;
                            }
                            cx.notify();
                        }))
                        .child(icon(Icon::Server, scale.px(12.), rgb(0x888888)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(rgb(0x9a9a9a))
                                .child(label),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .flex_none()
                                .children(edit)
                                .when(m.has_live_catalog(), |el| el.children(self.aggregate_badge(
                                    m.rooms.iter().flat_map(|room| &room.tabs).filter(|tab| tab.is_selectable()),
                                    true,
                                )))
                                .child(
                                    icon_box(control_size)
                                        .id(stable_elem_id("machine-add", &[&hid]))
                                        .debug_selector(|| format!("machine-add:{hid}"))
                                        .group(ICON_HOVER_GROUP)
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x373737)))
                                        .child(hover_icon(Icon::Plus, scale.px(12.), 0x888888))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.new_room_on(&hid_add, window, cx);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .h(control_size)
                                        .px(px(scale.px(1.)))
                                        .child(
                                            div()
                                                .size(px(scale.px(6.)))
                                                .rounded_full()
                                                .bg(rgb(dot_color)),
                                        ),
                                )
                                .child(
                                    icon_box(control_size).w(px(scale.px(14.))).child(
                                        icon(chevron, scale.px(10.), rgb(0x888888))
                                            .group_hover(MACHINE_HEADER_GROUP, |s| {
                                                s.text_color(rgb(0xffffff))
                                            }),
                                    ),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(machine) = this.machine_mut(&hid_toggle) {
                                machine.collapsed = !machine.collapsed;
                                if !machine.has_live_catalog() || machine.rooms.is_empty() {
                                    this.active_host_id.clone_from(&hid_toggle);
                                    this.active_room_id = None;
                                    this.observe_plugin_view();
                                    this.dismiss_rename(true, cx);
                                    this.active_overlay = None;
                                }
                            }
                            this.schedule_room_icons();
                            cx.notify();
                        }));

                sections.push(section_header.into_any_element());
                if !m.collapsed {
                    sections.extend(self.sidebar_rooms(m, true, compact, cx));
                }
            }
            sections
        };

        Self::sidebar_pane("rooms-pane", grow).child(header).child(self.mesh_discovery(cx)).child(
            div()
                .id("rooms")
                .debug_selector(|| "rooms-scroll".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                // Keep the rows' natural height inside the scroll viewport.
                .child(div().flex().flex_col().gap(px(scale.px(2.))).children(items)),
        )
    }

    fn save_hosts_config(&mut self) -> bool {
        let cfg = HostsConfig {
            schema_version: ddg_agents_transport::profile::HOSTS_SCHEMA_VERSION,
            default_host_id: self.default_host_id.clone(),
            hosts: self.machines.iter().filter(|m| mesh_ui::manual(&m.profile)).map(|m| m.profile.clone()).collect(),
        };
        let Some(path) = &self.hosts_path else {
            #[cfg(not(test))]
            { self.notice = Some("Failed to locate hosts.json.".into()); }
            return false;
        };
        match cfg.save(path) {
            Ok(()) => true,
            Err(e) => {
                self.notice = Some(format!("Failed to save hosts.json: {e}"));
                false
            }
        }
    }

    fn open_add_machine(&mut self, window: &mut Window) {
        self.open_machine_form(MachineModal::new_add(), false, window);
    }

    fn open_edit_machine(&mut self, host_id: &str, window: &mut Window) {
        self.open_machine_editor(host_id, false, window);
    }

    fn open_machine_editor(&mut self, host_id: &str, inline: bool, window: &mut Window) {
        let Some(machine) = self.machine(host_id).filter(|m| {
            mesh_ui::manual(&m.profile) && !matches!(m.profile.transport, HostTransport::Local { .. })
                && m.install_req_id.is_none()
                && m.remote_update.req_id.is_none()
        }) else {
            return;
        };
        self.open_machine_form(MachineModal::from_profile(&machine.profile), inline, window);
    }

    fn open_machine_form(&mut self, modal: MachineModal, inline: bool, window: &mut Window) {
        if inline {
            let Some(settings) = self.settings_modal_mut().filter(|s| {
                s.tab == SettingsTab::Machines && s.machine_form.is_none()
            }) else {
                return;
            };
            settings.cloud.cancel();
            settings.machine_form = Some(modal);
        } else if self.active_overlay.is_none() {
            self.active_overlay = Some(ActiveOverlay::MachineModal(Box::new(modal)));
        } else {
            return;
        }
        if cfg!(not(test)) {
            self.bridge.discover_candidates();
        }
        self.focus.focus(window);
    }

    fn run_remote_install(&mut self, cx: &mut Context<Self>) {
        self.run_machine_check(true, cx);
    }

    fn run_machine_check(&mut self, install: bool, cx: &mut Context<Self>) {
        let existing_ids: Vec<String> =
            self.machines.iter().map(|m| m.profile.id.clone()).collect();
        let Some(modal) = self.active_machine_modal_mut() else {
            return;
        };
        if modal.is_busy()
            || (install
                && !(modal.supports_remote_install()
                    && matches!(
                        modal.test_state,
                        TestState::Failed {
                            kind: DialErrorKind::HostNotInstalled,
                            ..
                        }
                    )))
        {
            return;
        }
        modal.error = None;
        modal.copied_hint = false;
        let profile = match modal.build_profile(&existing_ids) {
            Ok(profile) => profile,
            Err(e) => {
                modal.error = Some(e);
                cx.notify();
                return;
            }
        };
        let state = if install {
            TestState::Installing {
                req_id: self.bridge.install_remote_host(profile, None),
                progress: InstallProgress::preparing(),
            }
        } else {
            TestState::Running { req_id: self.bridge.test_connection(profile) }
        };
        self.active_machine_modal_mut().unwrap().test_state = state;
        cx.notify();
    }

    fn start_machine_install(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let Some(machine) = self.machine(host_id).filter(|m| {
            m.install_refusal.is_none()
                && m.install_req_id.is_none()
                && m.remote_update.req_id.is_none()
                && (matches!(m.conn_state, ConnectionState::HostNotInstalled(_))
                    || m.lacks_activity())
                && matches!(
                    m.profile.transport,
                    HostTransport::Ssh { .. } | HostTransport::ContainerSsh { .. }
                )
        }) else {
            return;
        };
        if !machine.update_confirm {
            if let Some(machine) = self.machine_mut(host_id) {
                machine.update_confirm = true;
            }
            cx.notify();
            return;
        }
        let req_id = self
            .bridge
            .install_remote_host(machine.profile.clone(), Some(host_id.to_owned()));
        if let Some(machine) = self.machine_mut(host_id) {
            machine.update_confirm = false;
            machine.install_req_id = Some(req_id);
            machine.installing_progress = Some(InstallProgress::preparing());
        }
        cx.notify();
    }

    fn finish_machine_install(
        &mut self,
        host_id: &str,
        req_id: u64,
        result: Result<String, (DialErrorKind, String)>,
    ) {
        let Some(machine) = self
            .machine_mut(host_id)
            .filter(|m| m.install_req_id == Some(req_id))
        else {
            return;
        };
        machine.install_req_id = None;
        machine.installing_progress = None;
        match result {
            Ok(remote_host_id) => {
                let added_pin = machine.profile.expected_host_id.is_none();
                machine.profile.expected_host_id.get_or_insert(remote_host_id);
                if added_pin {
                    machine.cached_rooms.clear();
                    machine.cached_host_id = None;
                    machine.rooms.clear();
                    machine.background.clear();
                    self.room_list_cache.remove(host_id);
                }
                if self.save_hosts_config() {
                    let machine = self.machine_mut(host_id).unwrap();
                    machine.conn_state = ConnectionState::Connecting;
                    machine.catalog_seq = None;
                    let profile = machine.profile.clone();
                    self.agent_ui.invalidate();
                    self.bridge.add_or_update_machine(profile);
                }
            }
            Err((kind, message)) => {
                let message = sanitize_display_text(&message, 1024);
                if kind == DialErrorKind::SecurityBlocked {
                    machine.install_refusal = Some(format!("Automatic remote installation refused. Manual action required.\n{message}"));
                    return;
                }
                if kind == DialErrorKind::HostIdMismatch {
                    machine.install_refusal = Some(format!("Remote Host ID does not match the configured pin. Verify the host identity before proceeding.\n{message}"));
                    machine.conn_state = ConnectionState::Disconnected(message);
                    return;
                }
                machine.conn_state = match kind {
                    DialErrorKind::HostKeyMismatch => ConnectionState::HostKeyMismatch(message),
                    DialErrorKind::AuthRequired => ConnectionState::AuthRequired(message),
                    DialErrorKind::ProtocolIncompatible => ConnectionState::ProtocolIncompatible {
                        local_protocol: ddg_agents_proto::terminal::PROTOCOL_VERSION,
                        remote_protocol: 0,
                        remote_version: None,
                        message,
                    },
                    _ => {
                        ConnectionState::HostNotInstalled(format!("Remote auto-install failed: {message}"))
                    }
                };
            }
        }
    }

    fn dismiss_machine_modal(&mut self, cx: &mut Context<Self>) {
        if self.active_machine_modal().is_some_and(|modal| !modal.is_installing()) {
            if let Some(settings) = self.settings_modal_mut() {
                settings.machine_form = None;
            } else {
                self.active_overlay = None;
            }
            cx.notify();
        }
    }

    fn save_machine_modal(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.active_machine_modal().filter(|m| !m.is_busy()) else {
            return;
        };
        let stale = modal.editing_id.as_deref().is_some_and(|id| {
            self.machine(id).is_none_or(|m| matches!(m.profile.transport, HostTransport::Local { .. }))
        });
        let result = if stale {
            Err("This machine was removed or is now read-only. Reopen Machine Settings to refresh.".into())
        } else {
            let existing_ids: Vec<String> =
                self.machines.iter().map(|m| m.profile.id.clone()).collect();
            modal.build_profile(&existing_ids)
        };
        let profile = match result {
            Ok(profile) => profile,
            Err(error) => {
                self.active_machine_modal_mut().unwrap().error = Some(error);
                cx.notify();
                return;
            }
        };
        let mut config = HostsConfig {
            schema_version: ddg_agents_transport::profile::HOSTS_SCHEMA_VERSION,
            default_host_id: self.default_host_id.clone(),
            hosts: self.machines.iter().map(|m| m.profile.clone()).collect(),
        };
        if let Some(existing) = config.hosts.iter_mut().find(|m| m.id == profile.id) {
            *existing = profile;
        } else {
            config.hosts.push(profile);
        }
        self.dismiss_machine_modal(cx);
        self.apply_hosts_config(config, cx);
        self.save_hosts_config();
        cx.stop_propagation();
    }

    fn remove_editing_machine(&mut self, cx: &mut Context<Self>) {
        let Some(host_id) = self
            .active_machine_modal()
            .filter(|m| !m.is_busy())
            .and_then(|m| m.editing_id.clone())
        else {
            return;
        };
        if self
            .machine(&host_id)
            .is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. }))
        {
            return;
        }
        self.agent_ui.invalidate();
        self.room_list_cache.remove(&host_id);
        self.machines.retain(|m| m.profile.id != host_id);
        self.bridge.remove_machine(&host_id);
        self.dismiss_machine_modal(cx);
        if self.hovered_machine.as_deref() == Some(host_id.as_str()) {
            self.hovered_machine = None;
        }
        if self.active_host_id == host_id {
            if let Some(first) = self.machines.first() {
                self.active_host_id = first.profile.id.clone();
                self.active_room_id = first.rooms.first().map(|r| r.id.clone());
            } else {
                self.active_room_id = None;
            }
            self.ensure_selected_attached();
        }
        self.save_hosts_config();
        cx.stop_propagation();
    }

    fn modal_text_input(
        id: &'static str,
        label: &'static str,
        value: &str,
        placeholder: &'static str,
        field: ModalField,
        active_field: ModalField,
        cx: &mut Context<Self>,
    ) -> Div {
        let focused = field == active_field;
        let label_value;
        let value = if field == ModalField::Label {
            label_value = sanitize_display_text(value, DISPLAY_TEXT_LIMIT);
            label_value.as_str()
        } else {
            value
        };
        let display = if value.is_empty() && !focused {
            placeholder.to_owned()
        } else if focused {
            format!("{value}▏")
        } else {
            value.to_owned()
        };
        let text_color = if value.is_empty() && !focused {
            0x6e6e6e
        } else {
            0xf2f2f2
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(rgb(0xbcbcbc)).child(label))
            .child(
                div()
                    .id(id)
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(if focused { 0x80a8ff } else { 0x454545 }))
                    .bg(rgb(0x191919))
                    .text_color(rgb(text_color))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .cursor_text()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(modal) = this.active_machine_modal_mut() {
                            modal.active_field = field;
                        }
                        this.focus.focus(window);
                        cx.notify();
                    }))
                    .child(display),
            )
    }

    fn machine_modal_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(ActiveOverlay::MachineModal(modal)) = &self.active_overlay else {
            return None;
        };
        let scale = self.scale.current;

        Some(deferred(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x000000aa))
                .occlude()
                .p_2()
                .child(
                    div()
                        .id("machine-modal-panel")
                        .debug_selector(|| "machine-modal-panel".into())
                        .w(px(scale.px(391.)))
                        .max_w_full()
                        .max_h_full()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x252525))
                        .border_1()
                        .border_color(rgb(0x505050))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(self.machine_form_body(modal, false, cx)),
                ),
        ))
    }

    fn render_determinate_progress_bar(pct: u8, width_px: Option<f32>, scale: UiScale) -> Div {
        let track = div()
            .h(px(scale.px(4.0)))
            .rounded_full()
            .bg(rgb(0x4a3d28))
            .overflow_hidden();
        match width_px {
            Some(width) => track.w(px(scale.px(width))).flex_shrink_0(),
            None => track.w_full(),
        }
        .child(
            div()
                .h_full()
                .bg(rgb(0xe5c07b))
                .w(relative(pct as f32 / 100.0)),
        )
    }

    pub(crate) fn machine_form_body(&self, modal: &MachineModal, inline: bool, cx: &mut Context<Self>) -> Div {
        let scale = self.scale.current;
        let is_edit = modal.editing_id.is_some();
        let busy = modal.is_busy();
        let installing = matches!(modal.test_state, TestState::Installing { .. });
        let active_field = modal.active_field;
        let preview = modal.ssh_command_preview();

        let tabs = div().flex().gap_1().children(
            [
                (MachineTab::Ssh, "SSH"),
                (MachineTab::Docker, "Docker"),
                (MachineTab::ContainerSsh, "Container SSH"),
            ]
            .into_iter()
            .enumerate()
            .map(|(idx, (tab, title))| {
                let selected = modal.tab == tab;
                Self::segmented_choice(
                    div().id(("m-tab", idx)).px_1p5().py_0p5().rounded_sm(),
                    selected,
                    !busy,
                    0x303030,
                )
                .when(!busy, |button| {
                    button.cursor_pointer().on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(m) = this.active_machine_modal_mut() {
                            m.switch_tab(tab);
                        }
                        this.focus.focus(window);
                        cx.notify();
                    }))
                })
                .child(title)
            }),
        );

        let ssh_chips =
            (!modal.ssh_candidates.is_empty() && modal.tab == MachineTab::Ssh).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x888888))
                            .child("Quick Select (~/.ssh/config)"),
                    )
                    .child(
                        div().flex().flex_wrap().gap_1().children(
                            modal
                                .ssh_candidates
                                .iter()
                                .take(8)
                                .enumerate()
                                .map(|(i, h)| {
                                    let host = h.clone();
                                    div()
                                        .id(("ssh-cand", i))
                                        .px_1()
                                        .py(px(scale.px(1.)))
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(rgb(if busy { 0x858a92 } else { 0xd0d0d0 }))
                                        .child(h.clone())
                                        .when(!busy, |button| {
                                            button.cursor_pointer()
                                                .hover(|s| s.bg(rgb(0x303030)).text_color(rgb(0xffffff)))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if let Some(m) =
                                                        this.active_machine_modal_mut().filter(|m| !m.is_busy())
                                                    {
                                                        m.select_ssh_candidate(&host);
                                                    }
                                                    this.focus.focus(window);
                                                    cx.notify();
                                                }))
                                        })
                                }),
                        ),
                    )
            });

        let docker_chips = (!modal.docker_candidates.is_empty() && modal.tab == MachineTab::Docker)
            .then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x888888))
                            .child("Running Local Containers"),
                    )
                    .child(
                        div().flex().flex_wrap().gap_1().children(
                            modal
                                .docker_candidates
                                .iter()
                                .take(8)
                                .enumerate()
                                .map(|(i, c)| {
                                    let ctr = c.clone();
                                    div()
                                        .id(("docker-cand", i))
                                        .px_1()
                                        .py(px(scale.px(1.)))
                                        .rounded_sm()
                                        .text_xs()
                                        .text_color(rgb(if busy { 0x858a92 } else { 0xd0d0d0 }))
                                        .child(c.clone())
                                        .when(!busy, |button| {
                                            button.cursor_pointer()
                                                .hover(|s| s.bg(rgb(0x303030)).text_color(rgb(0xffffff)))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if let Some(m) =
                                                        this.active_machine_modal_mut().filter(|m| !m.is_busy())
                                                    {
                                                        m.select_docker_candidate(&ctr);
                                                    }
                                                    this.focus.focus(window);
                                                    cx.notify();
                                                }))
                                        })
                                }),
                        ),
                    )
            });

        let fields_body = match modal.tab {
            MachineTab::Ssh => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(ssh_chips)
                .child(Self::modal_text_input(
                    "m-ssh-input",
                    "Paste an SSH target or connection command",
                    &modal.ssh_input,
                    "Example: dev@gpu-box or ssh -i ~/.ssh/key.pem -p 2222 ubuntu@1.2.3.4",
                    ModalField::SshInput,
                    active_field,
                    cx,
                ))
                .when_some(preview, |el, res| match res {
                    Ok(summary) => el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9ece6a))
                            .truncate()
                            .child(summary),
                    ),
                    Err(err) => el.child(div().text_xs().text_color(rgb(0xe06c75)).child(err)),
                })
                .child(Self::modal_text_input(
                    "m-label",
                    "Display name (defaults to target name)",
                    &modal.label,
                    "Example: gpu-box",
                    ModalField::Label,
                    active_field,
                    cx,
                )),
            MachineTab::Docker => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(docker_chips)
                .child(Self::modal_text_input(
                    "m-docker-ctr",
                    "Container name (or docker exec command)",
                    &modal.docker_container,
                    "Example: ddg-dev or docker exec -it ddg-dev bash",
                    ModalField::DockerContainer,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-docker-ssh",
                    "Remote SSH host (leave blank for local Docker)",
                    &modal.docker_ssh_host,
                    "Example: dev@server",
                    ModalField::DockerSshHost,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-label",
                    "Display name (defaults to container name)",
                    &modal.label,
                    "Example: ddg-dev",
                    ModalField::Label,
                    active_field,
                    cx,
                )),
            MachineTab::ContainerSsh => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(Self::modal_text_input(
                    "m-ctr-host",
                    "Host",
                    &modal.container_host,
                    "127.0.0.1",
                    ModalField::ContainerHost,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-ctr-port",
                    "Port",
                    &modal.port,
                    "2222",
                    ModalField::Port,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-ctr-user",
                    "User",
                    &modal.container_user,
                    "ddg",
                    ModalField::ContainerUser,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-label",
                    "Display name (optional)",
                    &modal.label,
                    "Example: dev-container",
                    ModalField::Label,
                    active_field,
                    cx,
                )),
        };

        let advanced_toggle = div()
            .id("m-adv-toggle")
            .px_1()
            .py_0p5()
            .rounded_sm()
            .group(ICON_HOVER_GROUP)
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .text_color(rgb(0x9a9a9a))
            .hover(|s| s.bg(rgb(0x303030)).text_color(rgb(0xffffff)))
            .cursor_pointer()
            .child(hover_icon(
                if modal.show_advanced {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                scale.px(10.),
                0x9a9a9a,
            ))
            .child("Advanced options (port, key, known_hosts)")
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(m) = this.active_machine_modal_mut() {
                    m.show_advanced = !m.show_advanced;
                }
                cx.notify();
            }));

        let advanced_fields = modal.show_advanced.then(|| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pl_1()
                .border_l_1()
                .border_color(rgb(0x3a3a3a))
                .when(modal.tab == MachineTab::Ssh, |el| {
                    el.child(Self::modal_text_input(
                        "m-adv-port",
                        "SSH port (optional)",
                        &modal.port,
                        "22",
                        ModalField::Port,
                        active_field,
                        cx,
                    ))
                })
                .child(Self::modal_text_input(
                    "m-adv-id",
                    "IdentityFile (optional)",
                    &modal.identity_file,
                    "~/.ssh/id_ed25519",
                    ModalField::IdentityFile,
                    active_field,
                    cx,
                ))
                .child(Self::modal_text_input(
                    "m-adv-kh",
                    "UserKnownHostsFile (optional)",
                    &modal.known_hosts_file,
                    "~/.ssh/known_hosts",
                    ModalField::KnownHostsFile,
                    active_field,
                    cx,
                ))
        });

        let test_banner = match &modal.test_state {
            TestState::Idle => None,
            TestState::Running { .. } => Some(
                div()
                    .text_xs()
                    .text_color(rgb(0xe5c07b))
                    .child("Checking connection...")
                    .into_any_element(),
            ),
            TestState::Installing { progress, .. } => Some(
                div()
                    .debug_selector(move || if inline { "inline-install-progress".into() } else { "overlay-install-progress".into() })
                    .p_1()
                    .rounded_sm()
                    .bg(rgb(0x2d2415))
                    .border_1()
                    .border_color(rgb(0x6b5225))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .text_color(rgb(0xe5c07b))
                    .child("Installing on the remote host...")
                    .child(div().text_color(rgb(0xe1d4b8)).child(progress.format_full()))
                    .when_some(progress.percent(), |card, pct| {
                        card.child(Self::render_determinate_progress_bar(pct, None, self.scale.current)
                            .debug_selector(move || if inline { "inline-install-bar".into() } else { "overlay-install-bar".into() }))
                    })
                    .into_any_element(),
            ),
            TestState::Success { host_id } => {
                let short: String = host_id.chars().take(12).collect();
                Some(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9ece6a))
                        .child(format!("Connection verified (Host ID: {short})"))
                        .into_any_element(),
                )
            }
            TestState::Failed {
                kind,
                message,
                copy_hint,
            } => {
                let headline = match kind {
                    DialErrorKind::HostKeyMismatch => {
                        "Host key is unknown or does not match (StrictHostKeyChecking=yes)"
                    }
                    DialErrorKind::AuthRequired => {
                        "SSH authentication failed — check ssh-agent or IdentityFile"
                    }
                    DialErrorKind::HostIdMismatch => "The connected Host ID does not match the saved value",
                    DialErrorKind::SecurityBlocked => "Pin the Host ID to connect",
                    DialErrorKind::InvalidProfile => "Invalid input format",
                    DialErrorKind::HostNotInstalled => REMOTE_INSTALL_MISSING,
                    DialErrorKind::ProtocolIncompatible => "Incompatible protocol version",
                    DialErrorKind::Unavailable => {
                        "Connection failed (check that ddg-host is installed on the remote machine)"
                    }
                };
                let hint_opt = copy_hint.clone();
                let copied = modal.copied_hint;
                Some(
                    div()
                        .p_1()
                        .rounded_sm()
                        .bg(rgb(0x2a1b1d))
                        .border_1()
                        .border_color(rgb(0x6b3238))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_xs()
                        .child(div().text_color(rgb(0xf5c2c7)).child(headline))
                        .when(message.trim() != "DDG_HOST_NOT_INSTALLED", |el| {
                            el.child(div().text_color(rgb(0xc8a0a5)).child(message.clone()))
                        })
                        .when(
                            *kind == DialErrorKind::HostNotInstalled
                                && modal.supports_remote_install()
                                && !busy,
                            |el| {
                                el.child(
                                    div().flex().mt_0p5().child(
                                        Self::warning_action(
                                            div().id("m-install-btn").px_1p5().py_0p5().rounded_sm(),
                                        )
                                            .cursor_pointer()
                                            .child(REMOTE_INSTALL_ACTION)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.run_remote_install(cx)
                                            })),
                                    ),
                                )
                            },
                        )
                        .when_some(hint_opt, |el, cmd| {
                            let cmd_copy = cmd.clone();
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .mt_0p5()
                                    .px_1()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x181818))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(rgb(0xd0d0d0))
                                            .child(cmd),
                                    )
                                    .child(
                                        div()
                                            .id("copy-hint")
                                            .px_1()
                                            .py(px(scale.px(1.)))
                                            .rounded_sm()
                                            .hover(|s| s.bg(rgb(0x505050)))
                                            .cursor_pointer()
                                            .child(if copied {
                                                "Copied"
                                            } else {
                                                "Copy Command"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    cmd_copy.clone(),
                                                ));
                                                if let Some(m) = this.active_machine_modal_mut() {
                                                    m.copied_hint = true;
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                        .into_any_element(),
                )
            }
        };

        let error_banner = modal
            .error
            .clone()
            .map(|e| div().text_xs().text_color(rgb(0xe06c75)).child(e));

        div()
            .flex()
            .flex_col()
            .gap_3()
            .when(!inline, |body| body.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_base().child(if is_edit {
                        "Machine Settings"
                    } else {
                        "Add Machine"
                    }))
                    .when(!installing, |el| {
                        el.child(
                            icon_box(px(scale.px(17.)))
                                .id("m-close-x")
                                .group(ICON_HOVER_GROUP)
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x373737)))
                                .child(hover_icon(Icon::X, scale.px(12.), 0x9a9a9a))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dismiss_machine_modal(cx)
                                })),
                        )
                    }),
            ))
            .child(tabs)
            .child(fields_body)
            .child(advanced_toggle)
            .children(advanced_fields)
            .children(test_banner)
            .children(error_banner)
            .when(is_edit, |el| {
                el.child(div().text_xs().text_color(rgb(0x888888)).child(
                    "Removing this machine does not stop sessions running on the remote machine.",
                ))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("m-test-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .text_color(rgb(if busy {
                                        0x9a9a9a
                                    } else {
                                        0xf2f2f2
                                    }))
                                    .child("Test Connection")
                                    .when(!busy, |el| {
                                        el.cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x454545)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.run_machine_check(false, cx);
                                            }))
                                    }),
                            )
                            .when(is_edit && !busy, |el| {
                                el.child(
                                    div()
                                        .id("m-remove-btn")
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x4a2226)).text_color(rgb(0xffffff)))
                                        .text_color(rgb(0xf5c2c7))
                                        .child("Remove")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.remove_editing_machine(cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(!installing, |el| {
                                el.child(
                                    div()
                                        .id("m-cancel")
                                    .debug_selector(|| "m-cancel".into())
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x373737)))
                                        .child("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dismiss_machine_modal(cx)
                                        })),
                                )
                            })
                            .child(
                                Self::primary_action(
                                    div().id("m-save").px_1p5().py_0p5().rounded_sm(),
                                    !busy,
                                )
                                .child(if is_edit { "Save" } else { "Add" })
                                    .when(!busy, |el| {
                                        el.cursor_pointer().on_click(cx.listener(
                                            |this, _, _, cx| {
                                                this.save_machine_modal(cx);
                                            },
                                        ))
                                    }),
                            ),
                    ),
            )
    }

    fn open_launcher(&mut self) {
        self.cancel_attachment();
        self.active_overlay =
            if matches!(self.active_overlay, Some(ActiveOverlay::AgentLauncher(_))) {
                None
            } else {
                let host = self.active_host_id.clone();
                Some(ActiveOverlay::AgentLauncher(AgentLauncher::new(
                    host.clone(),
                    self.launch_target(&host, 0).is_some(),
                )))
            };
    }

    fn launch_target(&self, host: &str, location: usize) -> Option<LaunchTarget> {
        match location {
            0 | 1 if host == self.active_host_id => {
                let room = self.room().filter(|r| {
                    r.is_selectable() && r.tabs.len() < MAX_TABS_PER_ROOM && self.active_scope_available()
                })?;
                if location == 0 {
                    Some(LaunchTarget::Tab(room.id.clone()))
                } else if self.peek.is_none() && self.can_split() {
                    Some(LaunchTarget::Split(room.focused_tab_id()?.into()))
                } else {
                    None
                }
            }
            2 => Some(LaunchTarget::Room),
            3 => Some(LaunchTarget::Background),
            _ => None,
        }
    }

    fn launch_profile(&mut self, host: &str, location: usize, id: &str) {
        if self.agent_error.is_some() {
            return;
        }
        let Some(machine) = self.machine(host).filter(|m| m.has_live_catalog()) else {
            self.notice = Some("Select a connected target machine".into());
            return;
        };
        let Some(target) = self.launch_target(host, location) else {
            return;
        };
        let Some(profile) = self.agents.find(id) else {
            return;
        };
        let remote = !matches!(machine.profile.transport, HostTransport::Local { .. });
        let scoped_room = self.room().filter(|room| host == self.active_host_id && room.repo.is_some());
        let scope = scoped_room.and_then(|room| room.active_scope.clone());
        let scoped = scoped_room.is_some();
        let cwd = scope.as_ref().filter(|_| matches!(target, LaunchTarget::Tab(_) | LaunchTarget::Split(_)))
            .map(|scope| scope.worktree_path.as_str());
        let resolved = profile.resolve_executor(Some(host), &[], cwd, remote);
        let profile_id = profile.id.clone();
        #[cfg(test)]
        self.test_launch_requests.push(TestLaunchRequest::Agent(host.into(), target.clone(), profile_id.clone(), resolved.clone()));
        let (cols, rows) = self.layout.viewport_grid;
        match target {
            LaunchTarget::Tab(room_id) if scoped => self.start_scoped_tab(WorktreeCommand::Tab(TabCreateParams {
                worktree_scope: scope,
                source_tab_id: None,
                default_home_cwd: false,
                default_size: false,
                name: None,
                agent_profile: Some(profile_id),
                request_id: None,
                room_id: Some(room_id),
                background: false,
                space_cwd: resolved.cwd,
                title: None,
                executor: resolved.executor,
                cols,
                rows,
            })),
            LaunchTarget::Split(anchor_tab_id) if scoped => self.start_scoped_tab(WorktreeCommand::Split(TabSplitParams {
                agent_profile: Some(profile_id),
                request_id: None,
                anchor_tab_id,
                default_size: false,
                axis: SplitAxis::Horizontal,
                ratio_bp: None,
                space_cwd: resolved.cwd,
                title: None,
                executor: resolved.executor,
                cols,
                rows,
            })),
            _ => self.bridge.launch_agent(host, target, profile_id, resolved, (cols, rows)),
        }
        self.active_overlay = None;
    }

    fn launch_from_picker(&mut self, index: usize) {
        let Some(ActiveOverlay::AgentLauncher(launcher)) = &self.active_overlay else {
            return;
        };
        let Some(profile) = launcher
            .matches(&self.agents)
            .get(index)
            .map(|p| p.id.clone())
        else {
            return;
        };
        let (host, location) = (launcher.host.clone(), launcher.target);
        self.launch_profile(&host, location, &profile);
    }

    fn launch_default(&mut self, location: usize) {
        let host = self.active_host_id.clone();
        let location = if self.launch_target(&host, location).is_some() {
            location
        } else if location == 0 && self.room().is_some_and(|room| room.repo.is_some()) {
            return;
        } else {
            2
        };
        if self.agent_error.is_none()
            && let Some(id) = self.agents.default_agent_id.clone()
        {
            self.launch_profile(&host, location, &id);
        } else {
            self.open_launcher();
            if let Some(ActiveOverlay::AgentLauncher(launcher)) = &mut self.active_overlay {
                launcher.target = location;
            }
        }
    }

    fn overlay_panel(
        &self,
        label: &'static str,
        width: f32,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .p_1p5()
            .bg(rgba(0x00000088))
            .child(
                div()
                    .w(px(self.scale.current.px(width)))
                    .debug_selector(|| "agent-overlay-panel".into())
                    .max_w_full()
                    .max_h_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x424851))
                    .bg(rgb(0x202328))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                            .child(crate::widgets::action_button(
                                cx,
                                "close-agent-overlay",
                                icon(Icon::X, self.scale.current.px(12.), rgb(0xe9e9e9)),
                                |this, window, _| {
                                    if matches!(this.active_overlay, Some(ActiveOverlay::PluginCommandPalette(_))) {
                                        this.close_plugin_palette(window);
                                    } else {
                                        this.active_overlay = None;
                                    }
                                },
                            )),
                    )
                    .child(content),
            )
    }

    fn launcher_view(&self, cx: &mut Context<Self>) -> Option<Div> {
        let Some(ActiveOverlay::AgentLauncher(launcher)) = &self.active_overlay else {
            return None;
        };
        let mut content = div()
            .flex()
            .flex_col()
            .min_h_0()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child("Target:")
                    .children(self.machines.iter().map(|m| {
                        let id = m.profile.id.clone();
                        crate::widgets::action_button_with_style(
                            cx,
                            stable_elem_id("launch-host", &[&id]),
                            m.profile.label.clone(),
                            true,
                            |button| {
                                Self::segmented_choice(button, m.profile.id == launcher.host, true, 0x394354)
                            },
                            move |this, _, _| {
                                let has_room = this.launch_target(&id, 0).is_some();
                                if let Some(ActiveOverlay::AgentLauncher(l)) =
                                    &mut this.active_overlay
                                {
                                    l.host.clone_from(&id);
                                    if !has_room && l.target < 2 {
                                        l.target = 2;
                                    }
                                }
                            },
                        )
                    })),
            )
            .child(
                div().flex().flex_wrap().gap_1().children(
                    ["New Tab in Current Room", "Split", "New Room", "Background"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let enabled = self.launch_target(&launcher.host, i).is_some();
                            crate::widgets::action_button_with_style(
                                cx,
                                ("launch-location", i),
                                name,
                                enabled,
                                |button| {
                                    Self::segmented_choice(button, i == launcher.target, enabled, 0x394354)
                                },
                                move |this, _, _| {
                                    if enabled
                                        && let Some(ActiveOverlay::AgentLauncher(l)) =
                                            &mut this.active_overlay
                                    {
                                        l.target = i;
                                    }
                                },
                            )
                        }),
                ),
            )
            .child(
                div()
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(0x688ac1))
                    .child(if launcher.filter.is_empty() {
                        "Filter by name or command…".into()
                    } else {
                        launcher.filter.clone()
                    }),
            );
        if let Some(error) = &self.agent_error {
            content = content.child(
                div()
                    .text_color(rgb(0xffad9a))
                    .child(format!("Could not load agents.json: {error}")),
            );
        } else if self.agents.agents.is_empty() {
            content = content.child("No agents configured. Add one in Agent Settings.");
        } else {
            let matches = launcher.matches(&self.agents);
            if matches.is_empty() {
                content = content.child("No results found.");
            }
            let mut rows = div()
                .id("launcher-rows")
                .overflow_y_scroll()
                .min_h_0()
                .max_h(px(self.scale.current.px(234.)));
            for (i, profile) in matches.into_iter().enumerate() {
                let is_default = self.agents.default_agent_id.as_deref() == Some(&profile.id);
                let (profile_icon, argv) = self.launch_profile_presentation(&launcher.host, profile);
                let label = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(profile_icon)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(format!(
                                "{}{}",
                                profile.label,
                                if is_default { " · Default" } else { "" }
                            )))
                            .child(
                                div()
                                    .truncate()
                                    .text_color(rgb(0xb6bbc1))
                                    .child(agent_modal::argv_text(argv)),
                            ),
                    )
                    .when(i < 9, |d| {
                        d.child(format!(
                            "{}+{}",
                            if cfg!(target_os = "macos") {
                                "Cmd"
                            } else {
                                "Ctrl"
                            },
                            i + 1
                        ))
                    });
                rows = rows.child(
                    crate::widgets::action_button(cx, ("launch-agent", i), label, move |this, _, _| {
                        this.launch_from_picker(i)
                    })
                    .when(i == launcher.selected, |d| d.bg(rgb(0x30456b))),
                );
            }
            content = content.child(rows);
        }
        Some(self.overlay_panel(
            "Launch Agent",
            429.,
            content.child(crate::widgets::action_button(cx, "launcher-plugin-commands", "Plugin Commands…",
                |this, window, cx| this.open_plugin_palette(window, cx),
            )).child(crate::widgets::action_button(
                cx,
                "launcher-settings",
                "Agent Settings…",
                |this, window, cx| this.open_agent_settings(window, cx),
            )),
            cx,
        ))
    }

    fn launch_profile_presentation<'a>(
        &self,
        host: &str,
        profile: &'a ddg_agents_transport::agent::AgentProfile,
    ) -> (AnyElement, &'a [String]) {
        let argv = profile
            .host_overrides
            .get(host)
            .and_then(|o| o.argv.as_ref())
            .unwrap_or(&profile.argv);
        let programs = if self
            .machine(host)
            .is_some_and(|m| matches!(m.profile.transport, HostTransport::Local { .. }))
        {
            &self.programs
        } else {
            &BUILTIN_PROGRAMS
        };
        let fallback = programs
            .programs
            .iter()
            .find(|p| {
                p.matchers.agent_profiles.contains(&profile.id)
                    || argv.first().is_some_and(|a| {
                        p.matchers
                            .comms
                            .iter()
                            .any(|k| a.rsplit('/').next() == Some(k))
                    })
            })
            .map(|p| p.icon.as_str())
            .unwrap_or_default();
        (
            self.display_agent_icon(
                host,
                &Self::named_program_icon(programs, profile.icon.as_deref().unwrap_or(fallback)),
                self.scale.current.px(14.),
            ),
            argv,
        )
    }

    fn open_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_modal(SettingsTab::Agents, window, cx);
    }

    fn save_agent_settings(&mut self, overwrite: bool) {
        if let Some(config) = self.active_agent_modal_mut().and_then(|m| m.save(overwrite)) {
            self.agent_ui.invalidate();
            self.agents = config;
            self.agent_error = None;
        }
    }

    fn reload_agent_settings(&mut self) {
        if let Some(m) = self.active_agent_modal_mut() {
            let host = m.detect_host.clone();
            *m = AgentSettingsModal::load(m.path.clone());
            self.preset_control = None;
            self.request_preset_detection(host);
        }
    }

    fn request_preset_detection(&mut self, host: String) {
        let request = self.bridge.detect_agent_presets(&host);
        if let Some(modal) = self.any_agent_modal_mut() {
            modal.begin_preset_detection(host, request);
            self.preset_connection = None;
            if matches!(self.preset_control, Some(PresetControl::Add(_))) {
                self.preset_control = Some(PresetControl::Refresh);
            }
        }
    }

    fn select_preset_machine(&mut self, backwards: bool) {
        let Some(modal) = self.active_agent_modal() else {
            return;
        };
        let host = self.machines.iter().position(|m| m.profile.id == modal.detect_host);
        let index = match (host, backwards) {
            (Some(i), false) => (i + 1) % self.machines.len(),
            (Some(i), true) => (i + self.machines.len() - 1) % self.machines.len(),
            (None, _) => 0,
        };
        if let Some(machine) = self.machines.get(index)
            && machine.profile.id != modal.detect_host
        {
            self.request_preset_detection(machine.profile.id.clone());
        }
    }

    fn activate_preset_control(&mut self, control: PresetControl, window: &mut Window) {
        let Some(host) = self.active_agent_modal().map(|modal| modal.detect_host.clone()) else {
            return;
        };
        match control {
            PresetControl::Machine => self.select_preset_machine(false),
            PresetControl::Refresh => self.request_preset_detection(host),
            PresetControl::Add(id) => {
                if self.preset_connection.is_none()
                    || self.preset_connection != self.bridge.preset_connection(&host)
                {
                    self.request_preset_detection(host);
                } else if let Some(preset) = find_agent_preset(id)
                    && self.active_agent_modal_mut().is_some_and(|modal| modal.add_preset(preset))
                {
                    self.preset_control = None;
                    self.focus.focus(window);
                }
            }
        }
    }


    fn preset_controls(modal: &AgentSettingsModal) -> Vec<Option<PresetControl>> {
        let mut controls = vec![None, Some(PresetControl::Machine), Some(PresetControl::Refresh)];
        if let PresetDetectionState::Loaded { found, .. } = &modal.detection {
            controls.extend(found.iter().filter_map(|id| {
                if modal.config.find(id).is_some() {
                    None
                } else {
                    find_agent_preset(id).map(|preset| Some(PresetControl::Add(preset.id)))
                }
            }));
        }
        controls
    }

    fn agent_field(
        modal: &AgentSettingsModal,
        field: agent_modal::Field,
        id: impl Into<ElementId>,
        label: &str,
        value: &str,
        masked: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let active = modal.field == field;
        let value = if masked && !value.is_empty() {
            "••••".into()
        } else {
            value.to_owned()
        };
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xb6bbc1))
                    .child(label.to_owned()),
            )
            .child(
                div()
                    .id(id)
                    .px_1()
                    .py_0p5()
                    .rounded_sm()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .border_1()
                    .border_color(rgb(if active { 0x92b6ff } else { 0x424851 }))
                    .bg(rgb(0x191919))
                    .text_xs()
                    .cursor_text()
                    .child(if value.is_empty() { "—".into() } else { value })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.preset_control = None;
                        if let Some(m) = this.active_agent_modal_mut() {
                            m.field = field.clone();
                        }
                        this.focus.focus(window);
                        cx.notify();
                    })),
            )
    }

    fn preset_button(
        &self,
        host: &str,
        control: PresetControl,
        id: impl Into<ElementId>,
        label: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let host = host.to_owned();
        crate::widgets::action_button(cx, id, label, move |this, window, _| {
            if this.active_agent_modal().is_some_and(|modal| modal.detect_host == host) {
                this.preset_control = Some(control);
                this.activate_preset_control(control, window);
            }
        })
        .when(self.preset_control == Some(control), |button| {
            button.bg(rgb(0x30456b)).border_1().border_color(rgb(0x92b6ff))
        })
    }

    fn unadded_detected_presets(
        found: &[String],
        config: &AgentsConfig,
    ) -> impl Iterator<Item = &'static ddg_agents_transport::presets::AgentPreset> {
        found
            .iter()
            .filter_map(|id| find_agent_preset(id))
            .filter(move |preset| config.find(preset.id).is_none())
    }

    fn detected_presets_view(&self, modal: &AgentSettingsModal, cx: &mut Context<Self>) -> Div {
        let host = modal.detect_host.as_str();
        let label = self.machine(host).map_or(host, |m| m.profile.label.as_str());
        let mut section = div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_1()
            .border_t_1()
            .border_color(rgb(0x424851))
            .child(div().text_xs().child("Detected"))
            .child(self.preset_button(
                host,
                PresetControl::Machine,
                "preset-machine",
                div().truncate().child(format!("Machine: {label}")),
                cx,
            ))
            .child(self.preset_button(host, PresetControl::Refresh, "preset-refresh", "Refresh", cx));
        let help = |label: &str| div().text_xs().text_color(rgb(0xb6bbc1)).child(label.to_owned());
        section = match &modal.detection {
            PresetDetectionState::Loading => section.child(help("Checking…")),
            PresetDetectionState::Unsupported => section.child(help("Detection unsupported")),
            PresetDetectionState::Unavailable(reason) => section.child(help("Unavailable")).child(help(reason)),
            PresetDetectionState::Loaded { found, incomplete } if found.is_empty() && !incomplete => {
                section.child(help("No presets found"))
            }
            PresetDetectionState::Loaded { found, .. } => {
                for preset in Self::unadded_detected_presets(found, &modal.config) {
                    let label = div().flex().items_center().gap_1()
                        .child(self.display_agent_icon(
                            host,
                            &Self::named_program_icon(&self.programs, preset.icon),
                            self.scale.current.px(12.),
                        ))
                        .child(preset.label);
                    section = section.child(self.preset_button(
                        host,
                        PresetControl::Add(preset.id),
                        stable_elem_id("add-detected-preset", &[preset.id]),
                        div().flex().items_center().gap_1().child("+").child(label),
                        cx,
                    ));
                }
                section
            }
        };
        section
    }

    fn handle_preset_key(&mut self, key: &Keystroke, window: &mut Window) -> bool {
        let Some(modal) = self.active_agent_modal().filter(|m| !m.blocked && m.confirm.is_none()) else {
            return false;
        };
        let m = key.modifiers;
        if m.control || m.platform || m.alt || m.function {
            return false;
        }
        if key.key == "tab" {
            let controls = Self::preset_controls(modal);
            let current = controls.iter().position(|c| *c == self.preset_control).unwrap_or(0);
            let next = if m.shift {
                current + controls.len() - 1
            } else {
                current + 1
            };
            self.preset_control = controls[next % controls.len()];
            return true;
        }
        match (self.preset_control, key.key.as_str()) {
            (Some(control), "enter" | "space") => self.activate_preset_control(control, window),
            (Some(PresetControl::Machine), "left" | "right") => {
                self.select_preset_machine(key.key == "left");
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn agent_settings_body(&self, modal: &AgentSettingsModal, cx: &mut Context<Self>) -> Div {
        use agent_modal::{Confirm, Field};
        let mut content = div()
            .id("agent-settings-scroll")
            .debug_selector(|| "settings-agent-body".into())
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .truncate()
                    .text_color(rgb(0xb6bbc1))
                    .child(modal.path.display().to_string()),
            );
        if let Some(error) = &modal.error {
            content = content.child(div().text_color(rgb(0xffad9a)).child(error.clone()));
        }
        if modal.blocked {
            let mut actions = div()
                .flex()
                .flex_wrap()
                .gap_2()
                .child(crate::widgets::action_button(
                    cx,
                    "agent-reload",
                    "Reload",
                    |this, _, _| this.reload_agent_settings(),
                ))
                .child(crate::widgets::action_button(
                    cx,
                    "agent-path",
                    "Copy Path",
                    |this, _, cx| {
                        if let Some(m) = this.active_agent_modal_mut() {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                m.path.display().to_string(),
                            ));
                        }
                    },
                ));
            if let Some(backup) = &modal.recovery {
                content = content.child(
                    div()
                        .text_xs()
                        .child(format!("Protected backup: {}", backup.display())),
                );
                actions = actions.child(crate::widgets::action_button(
                    cx,
                    "agent-reset",
                    if modal.confirm == Some(Confirm::Reset) {
                        "Confirm Reset"
                    } else {
                        "Back Up and Reset"
                    },
                    |this, _, _| {
                        if let Some(m) = this.active_agent_modal_mut() {
                            if m.confirm == Some(Confirm::Reset) {
                                if m.reset() {
                                    this.agent_ui.invalidate();
                                    this.agents = AgentsConfig::default();
                                    this.agent_error = None;
                                }
                            } else {
                                m.confirm = Some(Confirm::Reset);
                            }
                        }
                    },
                ));
            }
            if modal.confirm.is_some() {
                actions = actions.child(crate::widgets::action_button(
                    cx,
                    "agent-reset-cancel",
                    "Cancel",
                    |this, _, _| {
                        if let Some(m) = this.active_agent_modal_mut() {
                            m.confirm = None;
                        }
                    },
                ));
            }
            return div().min_h_0().child(content.child(actions));
        }
        if modal.conflict {
            content = content.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1()
                    .bg(rgb(0x403421))
                    .child("agents.json changed externally. Your current draft is preserved.")
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .child(crate::widgets::action_button(
                                cx,
                                "agent-load-external",
                                "Load External Changes",
                                |this, _, _| this.reload_agent_settings(),
                            ))
                            .child(crate::widgets::action_button(
                                cx,
                                "agent-overwrite",
                                "Overwrite with My Changes",
                                |this, _, _| this.save_agent_settings(true),
                            )),
                    ),
            );
        }
        let selector = div()
            .flex()
            .flex_col()
            .gap_1()
            .w(px(self.scale.current.px(111.)))
            .max_w(relative(0.42))
            .debug_selector(|| "agent-settings-selector".into())
            .flex_none()
            .child(crate::widgets::action_button(
                cx,
                "agent-add-profile",
                "+ Add",
                |this, _, _| {
                    this.preset_control = None;
                    if let Some(m) = this.active_agent_modal_mut() {
                        m.add();
                    }
                },
            ))
            .children(modal.config.agents.iter().enumerate().map(|(i, p)| {
                crate::widgets::action_button(
                    cx,
                    ("settings-profile", i),
                    div().truncate().child(format!(
                        "{}{}",
                        p.label,
                        if modal.config.default_agent_id.as_deref() == Some(&p.id) {
                            " · Default"
                        } else {
                            ""
                        }
                    )),
                    move |this, _, _| {
                        this.preset_control = None;
                        if let Some(m) = this.active_agent_modal_mut()
                            && m.commit_fields()
                        {
                            m.select(i);
                        }
                    },
                )
                .when(i == modal.selected, |d| d.bg(rgb(0x30456b)))
            }))
            .child(self.detected_presets_view(modal, cx));
        let mut fields = div().flex_1().min_w_0().flex().flex_col().gap_2();
        if let Some(profile) = modal.profile() {
            let selected_default = modal.config.default_agent_id.as_deref() == Some(&profile.id);
            fields = fields.child(div().flex().gap_2()
                .child(Self::agent_field(modal, Field::Id, "profile-id", "ID", &profile.id, false, cx).flex_1())
                .child(Self::agent_field(modal, Field::Name, "profile-name", "Name", &profile.label, false, cx).flex_1()))
                .child(Self::agent_field(modal, Field::Command, "profile-command", "Launch command (argv, run directly without a shell)", &modal.command, false, cx))
                .child(div().flex().flex_wrap().gap_1().children(ddg_agents_transport::split_safe_tokens(&modal.command).unwrap_or_default()
                    .into_iter().map(|arg| div().px_0p5().rounded_sm().bg(rgb(0x343e4e)).text_xs().child(arg))))
                .child(div().flex().items_end().gap_2()
                    .child(Self::agent_field(modal, Field::Icon, "profile-icon", "Icon key or local filename", profile.icon.as_deref().unwrap_or(""), false, cx).flex_1())
                    .child(self.display_agent_icon(
                        "local",
                        &Self::named_program_icon(&self.programs, profile.icon.as_deref().unwrap_or_default()),
                        self.scale.current.px(15.),
                    ))
                    .child(crate::widgets::action_button(cx, "profile-default", if selected_default { "Unset Default" } else { "Set as Default" }, move |this, _, _| {
                        if let Some(m) = this.active_agent_modal_mut() {
                            m.saved_hint = false;
                            m.config.default_agent_id = if selected_default { None } else { m.profile().map(|p| p.id.clone()) };
                        }
                    })))
                .child(div().flex().items_center().justify_between().child("Environment Variables")
                    .child(crate::widgets::action_button(cx, "agent-reveal-env", if modal.reveal_env { "Hide Values" } else { "Show Values" }, |this, _, _| {
                        if let Some(m) = this.active_agent_modal_mut() { m.reveal_env = !m.reveal_env; }
                    })))
                .child(div().text_xs().text_color(rgb(0xe5c07b)).child("Do not enter secrets. DDG_*, LD_PRELOAD, LD_AUDIT, DYLD_INSERT_LIBRARIES, and DYLD_FORCE_FLAT_NAMESPACE are blocked. Values are stored in the host catalog."));
            let mut keys: std::collections::BTreeSet<_> = profile.env.keys().cloned().collect();
            for (key, value) in &profile.env {
                let id = key.clone();
                fields = fields.child(
                    div()
                        .flex()
                        .items_end()
                        .gap_1()
                        .child(
                            Self::agent_field(
                                modal,
                                Field::EnvValue(key.clone()),
                                stable_elem_id("agent-env-value", &[key]),
                                key,
                                value,
                                !modal.reveal_env,
                                cx,
                            )
                            .flex_1(),
                        )
                        .child(crate::widgets::action_button(
                            cx,
                            stable_elem_id("agent-env-delete", &[key]),
                            "Remove",
                            move |this, _, _| {
                                if let Some(profile) = this
                                    .active_agent_modal_mut()
                                    .and_then(AgentSettingsModal::profile_mut)
                                {
                                    profile.env.remove(&id);
                                }
                            },
                        )),
                );
            }
            fields = fields.child(
                div()
                    .flex()
                    .items_end()
                    .gap_1()
                    .child(
                        Self::agent_field(
                            modal,
                            Field::EnvKey,
                            "agent-env-key",
                            "Variable name",
                            &modal.env_key,
                            false,
                            cx,
                        )
                        .flex_1(),
                    )
                    .child(crate::widgets::action_button(
                        cx,
                        "agent-env-add",
                        "+ Environment Variable",
                        |this, _, _| {
                            if let Some(m) = this.active_agent_modal_mut()
                                && !m.env_key.is_empty()
                            {
                                let key = std::mem::take(&mut m.env_key);
                                if let Some(p) = m.profile_mut() {
                                    p.env.entry(key.clone()).or_default();
                                }
                                m.field = Field::EnvValue(key);
                            }
                        },
                    )),
            );
            let remotes: Vec<_> = self
                .machines
                .iter()
                .filter(|m| !matches!(m.profile.transport, HostTransport::Local { .. }))
                .collect();
            if !remotes.is_empty() {
                fields = fields.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child("Per-Machine Overrides")
                        .children(remotes.into_iter().map(|machine| {
                            let id = machine.profile.id.clone();
                            crate::widgets::action_button_with_style(
                                cx,
                                stable_elem_id("override-agent-host", &[&id]),
                                machine.profile.label.clone(),
                                true,
                                |button| {
                                    Self::segmented_choice(
                                        button,
                                        modal.host.as_ref() == Some(&machine.profile.id),
                                        true,
                                        0x394354,
                                    )
                                },
                                move |this, _, _| {
                                    if let Some(m) = this.active_agent_modal_mut()
                                        && m.commit_fields()
                                    {
                                        m.saved_hint = false;
                                        m.host = if m.host.as_ref() == Some(&id) {
                                            None
                                        } else {
                                            Some(id.clone())
                                        };
                                        m.reload_host_command();
                                    }
                                },
                            )
                        })),
                );
                if let Some(host) = &modal.host {
                    let over = profile.host_overrides.get(host);
                    fields = fields.child(Self::agent_field(
                        modal,
                        Field::HostCommand,
                        "override-argv",
                        "Launch command (leave blank to inherit)",
                        &modal.host_command,
                        false,
                        cx,
                    ));
                    if let Some(over) = over {
                        keys.extend(over.env.keys().cloned());
                    }
                    for key in keys {
                        let value = over.and_then(|o| o.env.get(&key));
                        let state = match value {
                            None => 0,
                            Some(Some(_)) => 1,
                            Some(None) => 2,
                        };
                        let mut row = div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().truncate().child(key.clone()));
                        if let Some(Some(value)) = value {
                            row = row.child(
                                Self::agent_field(
                                    modal,
                                    Field::HostValue(key.clone()),
                                    stable_elem_id("host-value", &[&key]),
                                    "Value",
                                    value,
                                    !modal.reveal_env,
                                    cx,
                                )
                                .flex_1(),
                            );
                        }
                        fields = fields.child(
                            row.children(["Inherit", "Override", "Remove"].into_iter().enumerate().map(
                                |(i, name)| {
                                    let key = key.clone();
                                    Desktop::action_button_with_style(
                                        cx,
                                        stable_elem_id("host-env-state", &[&key, name]),
                                        name,
                                        true,
                                        |button| {
                                            Self::segmented_choice(button, state == i, true, 0x394354)
                                        },
                                        move |this, _, _| {
                                            if let Some(m) = this.active_agent_modal_mut() {
                                                let inherited = m
                                                    .profile()
                                                    .and_then(|p| p.env.get(&key))
                                                    .cloned()
                                                    .unwrap_or_default();
                                                if let Some(o) = m.host_override() {
                                                    match i {
                                                        0 => {
                                                            o.env.remove(&key);
                                                        }
                                                        1 => {
                                                            o.env
                                                                .entry(key.clone())
                                                                .or_insert(None)
                                                                .get_or_insert(inherited);
                                                        }
                                                        _ => {
                                                            o.env.insert(key.clone(), None);
                                                        }
                                                    }
                                                }
                                                if i == 1 {
                                                    m.field = Field::HostValue(key.clone());
                                                }
                                            }
                                        },
                                    )
                                },
                            )),
                        );
                    }
                }
            }
        } else {
            fields = fields.child("No agents configured. Click Add to get started.");
        }
        let mut footer = div().flex().items_center().gap_2();
        if modal.profile().is_some() {
            let confirming_delete = modal.confirm == Some(Confirm::Delete);
            footer = footer.child(crate::widgets::action_button_with_style(
                cx,
                "agent-delete",
                if confirming_delete { "Confirm Delete" } else { "Delete" },
                true,
                |button| {
                    if confirming_delete {
                        button.text_color(rgb(0xf5c2c7))
                            .hover(|s| s.bg(rgb(0x4a2226)).text_color(rgb(0xffffff)))
                    } else {
                        button.hover(|s| s.bg(rgb(0x394354)))
                    }
                },
                |this, _, _| {
                    if let Some(m) = this.active_agent_modal_mut() {
                        if m.confirm == Some(Confirm::Delete) {
                            m.delete();
                        } else {
                            m.confirm = Some(Confirm::Delete);
                        }
                    }
                },
            ));
        }
        if modal.confirm.is_some() {
            footer = footer.child(crate::widgets::action_button(
                cx,
                "agent-confirm-cancel",
                "Cancel",
                |this, _, _| {
                    if let Some(m) = this.active_agent_modal_mut() {
                        m.confirm = None;
                    }
                },
            ));
        }
        footer = footer.child(
            crate::widgets::action_button_with_style(
                cx,
                "agent-save",
                "Save",
                true,
                |button| Self::primary_action(button, true),
                |this, _, _| this.save_agent_settings(false),
            )
            .ml_auto(),
        );
        div().flex().flex_col().min_h_0().gap_2()
            .child(content.child(div().flex().gap_3().child(selector).child(fields)))
            .child(footer.flex_none().when(modal.saved_hint, |el| {
                el.child(div().debug_selector(|| "settings-agent-saved".into()).text_color(rgb(0x9ece6a)).child("Saved."))
            }))
    }


    fn open_rename(
        &mut self,
        target: RenameTarget,
        draft: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = match &target {
            RenameTarget::Room(key) => &key.host_id,
            RenameTarget::Tab(key) => &key.host_id,
        };
        if !self.machine(host).is_some_and(MachineView::has_live_catalog) {
            return;
        }
        self.cancel_tab_drag(window, cx);
        self.dismiss_rename(false, cx);
        let desktop = cx.weak_entity();
        self.rename_input = Some(cx.new(|_| ModalTextInput::new(desktop.clone(), &draft)));
        let mut state = RenameModalState::new(target);
        if let RenameTarget::Room(key) = &state.target {
            self.next_rename_modal_id += 1;
            let initial = self.machine(&key.host_id).and_then(|m| m.rooms.iter().find(|r| r.id == key.room_id))
                .and_then(|r| r.name.clone());
            state.room_edit = Some(Box::new(RoomEdit::new(
                self.next_rename_modal_id, initial, self.room_connection(&key.host_id),
            )));
        }
        self.active_overlay = Some(ActiveOverlay::RenameModal(state));
        self.focus.focus(window);
        self.sync_terminal_interaction(Some(window), cx);
        cx.notify();
    }

    fn open_tab_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_active_connected() || self.active_overlay.is_some() || self.peek.is_some() {
            return;
        }
        let Some((room, tab)) = self.room().and_then(|room| Some((room, room.focused_tab()?)))
        else {
            return;
        };
        if tab.closing {
            return;
        }
        let key = TabKey {
            host_id: self.active_host_id.clone(),
            room_id: room.id.clone(),
            tab_id: tab.id.clone(),
        };
        self.open_rename(RenameTarget::Tab(key), tab.name.clone().unwrap_or_default(), window, cx);
    }

    fn dismiss_rename(&mut self, target_lost: bool, cx: &mut Context<Self>) {
        if matches!(self.active_overlay, Some(ActiveOverlay::RenameModal(_)))
            && let Some(ActiveOverlay::RenameModal(state)) = self.active_overlay.take()
        {
            if target_lost && state.saving && !state.room_edit.as_ref().is_some_and(|edit| edit.delete_locked()) {
                let message = match &state.target {
                    RenameTarget::Tab(_) => "Stopped waiting for tab rename: tab no longer available.",
                    RenameTarget::Room(key) if self.room_connection(&key.host_id).is_none() =>
                        "Connection lost while saving. Check the room after reconnecting.",
                    RenameTarget::Room(_) => "The room is no longer available.",
                };
                self.notice = Some(message.into());
            }
            if let Some(edit) = state.room_edit {
                release_preview(edit.draft, cx);
            }
            self.rename_input = None;
        }
    }

    fn dismiss_unavailable_tab_rename(&mut self) {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return; };
        let RenameTarget::Tab(key) = &state.target else { return; };
        if key.host_id != self.active_host_id || !self.machine(&key.host_id).is_some_and(|machine| {
            machine.has_live_catalog() && machine.rooms.iter().any(|room| {
                room.id == key.room_id && room.tabs.iter().any(|tab| tab.id == key.tab_id && !tab.closing)
            })
        }) {
            if state.saving {
                self.notice = Some("Stopped waiting for tab rename: tab no longer available.".into());
            }
            self.active_overlay = None;
            self.rename_input = None;
        }
    }

    fn rename_request_matches(&self, host_id: &str, req_id: u64) -> bool {
        matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(RenameModalState {
            target: RenameTarget::Tab(key), pending_req_id: Some(pending), ..
        })) if key.host_id == host_id && *pending == req_id)
    }

    fn finish_rename(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return };
        if save {
            let Some(input) = self.rename_input.as_ref().map(|input| input.read(cx)) else { return };
            if state.saving || self.rename_has_marked(cx) {
                return;
            }
            let name = input.value().trim();
            let name = (!name.is_empty()).then(|| name.to_owned());
            match state.target.clone() {
                RenameTarget::Room(key) => {
                    if self.save_room_edit(key, name, cx) { return; }
                }
                RenameTarget::Tab(key) => {
                    let req_id = self.bridge.rename_tab(&key.host_id, key.tab_id, name);
                    if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay {
                        state.saving = req_id.is_some();
                        state.pending_req_id = req_id;
                        state.error = req_id.is_none().then(|| "Cannot rename tab while disconnected.".into());
                    }
                    cx.notify();
                    return;
                }
            }
        } else {
            let pending_save = match (&state.target, state.pending_req_id) {
                (RenameTarget::Room(key), Some(req_id)) => Some((key.host_id.clone(), req_id)),
                _ => None,
            };
            if self.cancel_room_delete(cx) { return; }
            if let Some((host, req_id)) = pending_save {
                self.note_room_update_sent(host, req_id);
            }
        }
        self.dismiss_rename(false, cx);
        self.focus.focus(window);
        cx.notify();
    }

    fn rename_has_marked(&self, cx: &App) -> bool {
        self.rename_input.as_ref().is_some_and(|input| input.read(cx).has_marked())
    }

    fn rename_editable_input(&self, state: &RenameModalState) -> Option<&Entity<ModalTextInput>> {
        if state.saving || state.room_edit.as_ref().is_some_and(|edit| edit.delete_locked()) {
            return None;
        }
        self.rename_input.as_ref()
    }

    fn rename_input_is_current(&self, id: EntityId) -> bool {
        matches!(&self.active_overlay, Some(ActiveOverlay::RenameModal(state))
            if self.rename_editable_input(state).is_some_and(|input| input.entity_id() == id))
    }

    fn rename_field_view(&self, input: &Entity<ModalTextInput>, active: bool, cx: &App) -> Stateful<Div> {
        let draft = input.read(cx);
        let input = input.clone();
        let focus = self.focus.clone();
        div().id("rename-name-input").debug_selector(|| "rename-name-input".into())
            .relative().px_1().py_1().rounded_sm().border_1().border_color(rgb(0x808080))
            .bg(rgb(0x191919)).overflow_hidden().whitespace_nowrap()
            .child(div().flex().child(draft.value().to_owned())
                .child(div().underline().child(draft.marked.clone())).when(active, |d| d.child("▏")))
            .when(active, |d| d.child(canvas(|_, _, _| (), move |bounds, _, window, cx| {
                window.handle_input(&focus, ElementInputHandler::new(bounds, input), cx);
            }).absolute().size_full().top_0().left_0()))
    }

    fn rename_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else {
            return None;
        };
        let input = self.rename_input.clone()?;
        let text = input.read(cx).value().to_owned();
        let (title, current_label, helper) = match &state.target {
            RenameTarget::Room(key) => (
                "Edit Room",
                self.machine(&key.host_id)?.rooms.iter().find(|r| r.id == key.room_id)?.label(),
                None,
            ),
            RenameTarget::Tab(key) => {
                let machine = self.machine(&key.host_id)?;
                let tab = machine.rooms.iter().find(|r| r.id == key.room_id)?
                    .tabs.iter().find(|t| t.id == key.tab_id)?;
                (
                    "Rename Tab",
                    self.automatic_tab_identity(machine, tab).name.to_string(),
                    Some("Leave the name blank to use the automatic tab name."),
                )
            }
        };
        let delete_locked = state.room_edit.as_ref().is_some_and(|edit| edit.delete_locked());
        let saving = state.saving;
        let room_edit = state.room_edit.is_some();
        let (delete_prompt, delete_action) = self.room_delete_controls(state, cx);
        let save_enabled = self.rename_editable_input(state).is_some()
            && !state.room_edit.as_ref().is_some_and(|edit| edit.picking)
            && !self.rename_has_marked(cx);
        let input_id = input.entity_id();
        let icon_controls = match &state.target {
            RenameTarget::Room(key) => self.room_icon_controls(state, key, &text, cx),
            RenameTarget::Tab(_) => None,
        };
        Some(deferred(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgba(0x00000099))
                .occlude()
                .p_2()
                .child(
                    div()
                        .id("rename-modal-panel")
                        .debug_selector(|| "rename-modal-panel".into())
                        .w(px(self.scale.current.px(if room_edit { 340. } else { 306. })))
                        .max_w_full()
                        .max_h_full()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x252525))
                        .border_1()
                        .border_color(rgb(0x505050))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(div().text_base().child(title))
                        .child(
                            div()
                                .text_color(rgb(0xbcbcbc))
                                .truncate()
                                .child(current_label),
                        )
                        .children(icon_controls)
                        .when(room_edit, |d| d.child(div().text_xs().child("Name")))
                        .child(self.rename_field_view(&input, self.rename_editable_input(state).is_some(), cx))
                        .children(helper.map(|helper| div().text_xs().text_color(rgb(0xbcbcbc)).child(helper)))
                        .children(delete_prompt)
                        .children(state.error.as_ref().map(|error| {
                            div().debug_selector(|| "rename-error".into()).text_color(rgb(0xe5a074)).child(error.clone())
                        }))
                        .child(
                            div().flex().justify_end().gap_2()
                                .when_some(delete_action, |footer, action| footer.items_center().child(action).child(div().flex_1()))
                                .children(
                                [(false, "Cancel"), (true, if saving { "Saving..." } else { "Save" })].into_iter()
                                    .filter(move |(save, _)| !*save || !delete_locked).map(
                                    |(save, label)| {
                                        div()
                                            .id(("rename-action", usize::from(save)))
                                            .debug_selector(move || if save { "rename-save".into() } else { "rename-cancel".into() })
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .when(!save || save_enabled, |b| b.cursor_pointer())
                                            .when(save, |button| Self::primary_action(button, save_enabled))
                                            .when(!save, |button| {
                                                button.text_color(rgb(0xf2f2f2))
                                                    .hover(|s| s.bg(rgb(0x373737)))
                                            })
                                            .when(!save || save_enabled, |button| {
                                                button.on_click(cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    if this.rename_input.as_ref().is_some_and(|input| input.entity_id() == input_id) {
                                                        this.finish_rename(save, window, cx);
                                                    }
                                                }))
                                            })
                                            .child(label)
                                    },
                                ),
                            ),
                        ),
                ),
        ))
    }

    fn run_tab_action(&mut self, action: TabAction, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_active_connected() || self.layout.pane_drag.is_some() {
            return;
        }
        let had_find = self.find.is_some();
        if had_find && !matches!(action, TabAction::ToggleZoom) {
            self.close_find(window);
        }
        match action {
            TabAction::NewRoom => self.new_room(window, cx),
            TabAction::Add => self.add_tab(),
            TabAction::Close => {
                self.close_focused_tab(window, cx);
            }
            TabAction::Rename => return self.open_tab_rename(window, cx),
            TabAction::SplitHorizontal => self.split_focused(SplitAxis::Horizontal),
            TabAction::SplitVertical => self.split_focused(SplitAxis::Vertical),
            TabAction::FocusDir(dir) => self.focus_direction(dir),
            TabAction::ToggleZoom => self.toggle_zoom(),
            TabAction::Unsplit => self.unsplit_focused(),
            TabAction::Previous | TabAction::Next | TabAction::Number(_) => {
                if let Some(room) = self.room_mut() {
                    let groups = room.projected_groups();
                    if let Some(active) = groups.iter().position(|(index, _)| *index == room.selected_group)
                        && let Some(index) = action.target(active, groups.len())
                    {
                        room.select_projected_group(index);
                    }
                }
            }
        }
        if !had_find {
            self.focus.focus(window);
        }
        if !had_find && matches!(action, TabAction::FocusDir(_) | TabAction::Previous | TabAction::Next | TabAction::Number(_)) {
            self.record_focus_control();
        }
        self.ensure_selected_attached();
        self.advance_focus_control();
    }

    fn tab_bar_button(
        &self,
        id: &'static str,
        glyph: Icon,
        size: f32,
        action: TabAction,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let scale = self.scale.current;
        icon_box(px(scale.px(17.)))
            .id(id)
            .debug_selector(|| id.into())
            .rounded_sm()
            .child(if enabled {
                hover_icon(glyph, scale.px(size), 0xf2f2f2)
            } else {
                icon(glyph, scale.px(size), rgb(0x808080))
            })
            .when(enabled, |button| {
                button
                    .group(ICON_HOVER_GROUP)
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x505050)))
                    // GPUI arms the button before bubbling to the tab’s drag source.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.run_tab_action(action, window, cx);
                        cx.notify();
                    }))
            })
    }

    fn show_tab_controls(&self) -> bool {
        self.show_tab_controls_for(self.peek.is_some())
    }

    fn show_tab_controls_for(&self, peeking: bool) -> bool {
        !peeking
            && self.is_active_connected()
            && self.has_selectable_active_room()
    }

    fn tab_add_context_is_current(&self, menu: &TabAddMenu) -> bool {
        self.show_tab_controls()
            && self.active_host_id == menu.host_id
            && self.machine(&menu.host_id).is_some()
            && self.room().is_some_and(|room| room.id == menu.room_id)
    }

    fn tab_add_rows(&self) -> Vec<TabAddMenuRow> {
        let mut rows = menu_rows(
            &self.agents,
            self.agent_error.is_some(),
            self.is_active_connected() && self.active_scope_available(),
            self.room().map_or(0, |room| room.tabs.len()),
        );
        rows.insert(rows.len() - 1, TabAddMenuRow { id: TabAddMenuItemId::PluginCommands, enabled: true, digit: None });
        rows
    }

    fn open_tab_add_menu(&mut self, window: &mut Window, cx: &App) {
        if !self.show_tab_controls() || self.active_overlay.is_some() {
            return;
        }
        let Some(room_id) = self.room().map(|room| room.id.clone()) else {
            return;
        };
        self.tab_add_agent_scroll = ScrollHandle::new();
        self.tab_add_panel_scroll = ScrollHandle::new();
        self.tab_add_scroll_selected = true;
        self.active_overlay = Some(ActiveOverlay::TabAddMenu(TabAddMenu::open(
            self.active_host_id.clone(),
            room_id,
            &self.tab_add_rows(),
        )));
        self.focus.focus(window);
        self.sync_terminal_interaction(Some(window), cx);
    }

    fn close_tab_add_menu(&mut self, window: &mut Window) {
        self.active_overlay = None;
        self.focus.focus(window);
    }

    fn activate_tab_add_item(
        &mut self,
        item: TabAddMenuItemId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ActiveOverlay::TabAddMenu(menu)) = &self.active_overlay else {
            return;
        };
        let current = self.tab_add_context_is_current(menu);
        let live = current
            && self
                .tab_add_rows()
                .iter()
                .any(|row| row.id == item && row.enabled);
        let host = menu.host_id.clone();
        self.close_tab_add_menu(window);
        if !live {
            return;
        }
        match item {
            TabAddMenuItemId::Terminal => self.add_tab(),
            TabAddMenuItemId::Agent(id) => self.launch_profile(&host, 0, &id),
            TabAddMenuItemId::MoreLaunchOptions => self.open_launcher(),
            TabAddMenuItemId::AgentSettings => self.open_agent_settings(window, cx),
            TabAddMenuItemId::PluginCommands => self.open_plugin_palette(window, cx),
        }
    }

    fn tab_add_menu_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use TabAddMenuCommand::{Activate, Close};
        let Some(ActiveOverlay::TabAddMenu(menu)) = &self.active_overlay else {
            return;
        };
        let key = &event.keystroke;
        if !self.tab_add_context_is_current(menu) {
            self.close_tab_add_menu(window);
            return;
        }
        let mac = cfg!(target_os = "macos");
        let m = key.modifiers;
        let primary = m.platform == mac && m.control != mac;
        let command = if !event.is_held && tab_action(&key.key, m, mac) == Some(TabAction::Add) {
            Activate(TabAddMenuItemId::Terminal)
        } else if !event.is_held && primary && m.shift && !m.alt && !m.function && key.key == "p" {
            Activate(TabAddMenuItemId::MoreLaunchOptions)
        } else if !event.is_held && plugin_overlay::palette_chord(key, mac) {
            Activate(TabAddMenuItemId::PluginCommands)
        } else if !event.is_held && settings_key(&key.key, m, mac) {
            Activate(TabAddMenuItemId::AgentSettings)
        } else {
            let live = self.tab_add_rows();
            let Some(ActiveOverlay::TabAddMenu(menu)) = &mut self.active_overlay else {
                return;
            };
            let previous = menu.selected.clone();
            let command = menu.key(key, event.is_held, live);
            self.tab_add_scroll_selected |= previous != menu.selected;
            command
        };
        match command {
            Activate(item) => self.activate_tab_add_item(item, window, cx),
            Close => self.close_tab_add_menu(window),
            TabAddMenuCommand::None => {}
        }
    }

    fn tab_add_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let scale = self.scale.current;
        let open = matches!(self.active_overlay, Some(ActiveOverlay::TabAddMenu(_)));
        let anchor = self.tab_add_anchor.clone();
        icon_box(px(scale.px(17.)))
            .id("add")
            .debug_selector(|| "add".into())
            .relative()
            .rounded_sm()
            .cursor_pointer()
            .when(open, |button| {
                button
                    .bg(rgb(0x373737))
                    .border_1()
                    .border_color(rgb(0x5a6069))
            })
            .when(!open, |button| button.hover(|s| s.bg(rgb(0x505050))))
            .child(icon(Icon::Plus, scale.px(11.), rgb(0xf2f2f2)))
            .child(
                canvas(
                    move |bounds, window, _| {
                        let bounds = if open { bounds.dilate(px(1.)) } else { bounds };
                        if anchor.replace(Some(bounds)) != Some(bounds) && open {
                            window.request_animation_frame();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .tooltip(move |_, cx| {
                cx.new(|_| AgentTooltip("New terminal or agent".into(), scale.px(190.)))
                    .into()
            })
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                if matches!(this.active_overlay, Some(ActiveOverlay::TabAddMenu(_))) {
                    this.close_tab_add_menu(window);
                } else {
                    this.open_tab_add_menu(window, cx);
                }
                cx.notify();
            }))
    }

    fn tab_add_menu_view(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        use TabAddMenuItemId::*;
        if !matches!(self.active_overlay, Some(ActiveOverlay::TabAddMenu(_))) {
            return None;
        }
        let rows = self.tab_add_rows();
        let Some(ActiveOverlay::TabAddMenu(menu)) = &mut self.active_overlay else {
            return None;
        };
        let previous = menu.selected.clone();
        menu.present(rows);
        let Some(ActiveOverlay::TabAddMenu(menu)) = &self.active_overlay else {
            return None;
        };
        let scale = self.scale.current;
        let row_h = scale.px(25.);
        let header_h = scale.px(20.);
        let pad = scale.px(4.);
        let rule_margin = scale.px(3.);
        let rule = || {
            div()
                .flex_none()
                .h(px(1.))
                .my(px(rule_margin))
                .bg(rgb(0x383c42))
        };
        let profile_count = menu.presented_rows.len() - 4;
        let connected = self.is_active_connected();
        let scope_available = self.active_scope_available();
        let unavailable = if !connected {
            "Offline"
        } else if !scope_available {
            "Host update required"
        } else {
            "Full (16/16)"
        };
        let note = if self.agent_error.is_some() {
            Some(("Could not load agents.json", 0xffad9a, header_h))
        } else if profile_count == 0 {
            Some(("No saved agents", 0x8a8f98, header_h))
        } else if !menu.presented_rows[0].enabled {
            Some((
                if connected && !scope_available {
                    "Host update required — use More launch options…"
                } else if connected {
                    "Room full (16/16) — use More launch options…"
                } else {
                    "Offline — use More launch options…"
                },
                0xbcbcbc,
                2. * header_h,
            ))
        } else {
            None
        };
        let note_h = note.map_or(0., |(_, _, height)| height);
        let fixed_h =
            4. * row_h + header_h + note_h + 2. * (1. + 2. * rule_margin) + 2. * (1. + pad);
        let layout = compute_popover_origin(
            self.tab_add_anchor.get(),
            window.viewport_size(),
            scale,
            self.layout.canvas.y,
            fixed_h,
            profile_count as f32 * row_h,
        );

        if std::mem::take(&mut self.tab_add_scroll_selected) || previous != menu.selected {
            match menu.selected.as_ref() {
                Some(Terminal) => self.tab_add_panel_scroll.scroll_to_item(0),
                Some(MoreLaunchOptions) => self
                    .tab_add_panel_scroll
                    .scroll_to_item(5 + usize::from(note.is_some())),
                Some(PluginCommands) => self.tab_add_panel_scroll.scroll_to_item(6 + usize::from(note.is_some())),
                Some(AgentSettings) => self.tab_add_panel_scroll.scroll_to_item(7 + usize::from(note.is_some())),
                Some(id @ Agent(_)) => {
                    if let Some(index) = menu.presented_rows.iter().position(|row| &row.id == id) {
                        self.tab_add_panel_scroll
                            .scroll_to_item(3 + usize::from(note.is_some()));
                        self.tab_add_agent_scroll.scroll_to_item(index - 1);
                    }
                }
                None => {}
            }
        }
        let host = &menu.host_id;
        let machine = self.machine(host)?;
        let room_label = self.room()?.label();
        let mac = cfg!(target_os = "macos");
        let mut items = menu.presented_rows.iter();
        let mut render_row = |row: &TabAddMenuRow| {
            let text = if row.enabled { 0xf2f2f2 } else { 0x6e7278 };
            let glyph = |kind| {
                icon(
                    kind,
                    scale.px(13.),
                    rgb(if row.enabled { 0xd0d4da } else { text }),
                )
                .into_any_element()
            };
            let (selector, label, leading, hint, is_default) = match &row.id {
                Terminal => (
                    "tab-add-terminal".into(),
                    "Terminal".into(),
                    glyph(Icon::Terminal),
                    if !row.enabled {
                        unavailable
                    } else if mac {
                        "⌘T"
                    } else {
                        "Ctrl+T"
                    }
                    .into(),
                    false,
                ),
                Agent(id) => {
                    let profile = self
                        .agents
                        .find(id)
                        .expect("row built from current saved profiles");
                    (
                        format!("tab-add-agent:{id}"),
                        profile.label.clone(),
                        self.launch_profile_presentation(host, profile).0,
                        row.digit.map_or_else(String::new, |n| n.to_string()),
                        self.agents.default_agent_id.as_ref() == Some(id),
                    )
                }
                MoreLaunchOptions => (
                    "tab-add-more".into(),
                    "More launch options…".into(),
                    glyph(Icon::Server),
                    if mac { "⌘⇧P" } else { "Ctrl+Shift+P" }.into(),
                    false,
                ),
                PluginCommands => (
                    "tab-add-plugins".into(), "Plugin Commands…".into(), glyph(Icon::Terminal),
                    if mac { "⌘⇧K" } else { "Ctrl+Shift+K" }.into(), false,
                ),
                AgentSettings => (
                    "tab-add-settings".into(),
                    "Agent Settings…".into(),
                    glyph(Icon::Settings),
                    if mac { "⌘," } else { "Ctrl+Shift+," }.into(),
                    false,
                ),
            };
            let select_id = row.id.clone();
            let click_id = select_id.clone();
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone())
                .flex()
                .flex_none()
                .h(px(row_h))
                .items_center()
                .overflow_hidden()
                .px(px(scale.px(8.)))
                .gap(px(scale.px(8.)))
                .rounded_sm()
                .text_color(rgb(text))
                .when(
                    row.enabled && menu.selected.as_ref() == Some(&row.id),
                    |el| el.bg(rgb(0x373737)),
                )
                .child(div().flex_none().mr(px(scale.px(6.))).child(leading))
                .child(div().min_w_0().truncate().child(label))
                .when(is_default, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(0x8aa8d6))
                            .child("· Default"),
                    )
                })
                .when(!hint.is_empty(), |el| {
                    let selector = format!("tab-add-hint:{hint}");
                    el.child(
                        div()
                            .ml_auto()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(0x8a8f98))
                            .debug_selector(move || selector.clone())
                            .child(hint),
                    )
                })
                .when(row.enabled, |el| {
                    el.cursor_pointer()
                        .on_hover(cx.listener(move |this, entered, _, cx| {
                            if *entered
                                && let Some(ActiveOverlay::TabAddMenu(menu)) =
                                    &mut this.active_overlay
                                && menu.selected.as_ref() != Some(&select_id)
                            {
                                menu.selected = Some(select_id.clone());
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.activate_tab_add_item(click_id.clone(), window, cx);
                            cx.notify();
                        }))
                })
        };
        let terminal = render_row(items.next()?);
        let agents = div()
            .id("tab-add-menu-agents")
            .debug_selector(|| "tab-add-menu-agents".into())
            .flex()
            .flex_col()
            .flex_none()
            .min_h_0()
            .max_h(layout.agent_list_h)
            .overflow_y_scroll()
            .track_scroll(&self.tab_add_agent_scroll)
            .children(items.by_ref().take(profile_count).map(&mut render_row));
        let more = render_row(items.next()?);
        let plugins = render_row(items.next()?);
        let settings = render_row(items.next()?);
        let header = div()
            .flex()
            .flex_none()
            .h(px(header_h))
            .px(px(scale.px(8.)))
            .gap_1()
            .items_center()
            .text_xs()
            .text_color(rgb(0x8a8f98))
            .child(div().flex_none().child("Start an agent"))
            .child(
                div()
                    .ml_auto()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(0x6e7278))
                    .child(format!(
                        "{} · {room_label}",
                        sanitize_display_text(&machine.profile.label, DISPLAY_TEXT_LIMIT),
                    )),
            );
        Some(
            div()
                .id("tab-add-menu-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        if matches!(this.active_overlay, Some(ActiveOverlay::TabAddMenu(_))) {
                            this.close_tab_add_menu(window);
                            cx.notify();
                        }
                    }),
                )
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("tab-add-menu-panel")
                        .debug_selector(|| "tab-add-menu-panel".into())
                        .absolute()
                        .left(layout.panel.left())
                        .top(layout.panel.top())
                        .w(layout.panel.size.width)
                        .max_h(layout.panel.size.height)
                        .flex()
                        .flex_col()
                        .overflow_y_scroll()
                        .track_scroll(&self.tab_add_panel_scroll)
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(0x464a52))
                        .bg(rgb(0x252525))
                        .p(px(pad))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(terminal)
                        .child(rule())
                        .child(header)
                        .children(note.map(|(label, color, height)| {
                            div()
                                .flex_none()
                                .h(px(height))
                                .overflow_hidden()
                                .px(px(scale.px(8.)))
                                .text_xs()
                                .text_color(rgb(color))
                                .child(label)
                        }))
                        .child(agents)
                        .child(rule())
                        .child(more)
                        .child(plugins)
                        .child(settings),
                ),
        )
    }

    fn render_tab_controls(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let room = self.room()?;
        let scale = self.scale.current;
        let projected = room.projected_groups();
        let count = projected.len();
        let drag_connection = self.connection_id(&self.active_host_id)
            .filter(|_| count > 1 && self.tab_drag_allowed());
        let painted_ids = Rc::new(
            projected.iter().map(|(_, group)| first_leaf(group).to_owned()).collect::<Vec<_>>(),
        );
        let tabs = projected
            .into_iter()
            .enumerate()
            .map(|(i, (raw_index, group))| {
                let primary = first_leaf(&group).to_owned();
                let active = raw_index == room.selected_group;
                let label_id = if active {
                    room.focused_tab_id().unwrap_or(&primary)
                } else {
                    &primary
                };
                let tab = room.tabs.iter().find(|tab| tab.id == label_id);
                let identity = self.active_machine().zip(tab);
                let (name, tab_icon) = identity.map_or_else(
                    || ("Terminal".into(), None),
                    |(machine, tab)| {
                        let identity = self.top_tab_label(machine, tab);
                        (
                            identity.name,
                            Some(self.display_agent_icon(
                                &self.active_host_id,
                                &identity.icon,
                                scale.px(12.),
                            )),
                        )
                    },
                );
                let tab_status = tab
                    .filter(|t| t.is_running())
                    .and_then(|t| t.activity.as_ref())
                    .and_then(|a| {
                        a.agent_status
                            .as_ref()
                            .map(|s| self.tab_status_badge(s.state, a.activity_seq > a.seen_seq))
                    });
                let drag = self.layout.tab_drag.as_ref();
                let source = drag.is_some_and(|drag| drag.source.primary_tab_id == primary);
                let before = drag.and_then(|drag| drag.insert_before_vis);
                let left = before == Some(i);
                let right = i + 1 == count && before == Some(count);
                let ids = painted_ids.clone();
                let start_drag = cx.listener(move |this, drag: &TabDrag, window, cx| {
                    this.start_tab_drag(drag, ids.clone(), window, cx);
                });
                div()
                    .id(stable_elem_id(
                        "terminal-tab",
                        &[&self.active_host_id, &primary],
                    ))
                    .debug_selector({
                        let primary = primary.clone();
                        move || format!("terminal-tab-{primary}")
                    })
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .py_0p5()
                    .cursor_pointer()
                    .when(active, |tab| tab.bg(rgb(0x373737)))
                    .when(!active, |tab| tab.hover(|s| s.bg(rgb(0x262626))))
                    .when(source, |tab| tab.opacity(0.45))
                    .when(left || right, |tab| tab.relative().child(
                        div().absolute().w(px(2.)).top_0p5().bottom_0p5().rounded_full()
                            .bg(rgb(0x6b9fff))
                            .debug_selector(|| "tab-insertion-cue".into())
                            .when(left, |bar| bar.left(px(-3.)))
                            .when(right, |bar| bar.right(px(-3.))),
                    ))
                    .when_some(drag_connection, |tab, conn_id| tab.on_drag(
                        TabDrag {
                            host_id: self.active_host_id.clone(),
                            conn_id,
                            room_id: room.id.clone(),
                            scope: room.active_scope.clone(),
                            primary_tab_id: primary.clone(),
                            label: name.clone(),
                        },
                        move |drag, _, window, cx| {
                            start_drag(drag, window, cx);
                            cx.new(|_| TabDragPreview(drag.label.clone(), scale))
                        },
                    ))
                    .child((i + 1).to_string())
                    .children(tab_icon)
                    .child(div().max_w(px(scale.px(95.))).truncate().child(name.clone()))
                    .tooltip(move |_, cx| {
                        cx.new(|_| AgentTooltip(name.to_string(), scale.px(280.))).into()
                    })
                    .children(tab_status.map(|badge| div().flex_none().debug_selector(|| "tab-built-in-status".into()).child(badge)))
                    .children(tab.filter(|_| active && room.visible_tab_ids().len() == 1).and_then(Self::normal_control_status).map(|status| div().text_xs().child(status)))
                    .children(tab.and_then(|tab| self.plugin_badge_slot(&self.active_host_id, &room.id, &tab.id)))
                    .when(active, |el| {
                        el.child(self.tab_bar_button(
                            "close-tab",
                            Icon::X,
                            9.,
                            TabAction::Close,
                            self.is_active_connected(),
                            cx,
                        ))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(room) = this.room_mut()
                            && !room.is_tab_closing(&primary)
                            && let Some(index) = room
                                .layout
                                .groups
                                .iter()
                                .position(|group| room.in_active_scope(group) && group.contains(&primary))
                        {
                            if room.selected_group == index {
                                let selected = room.focused_tab_id().unwrap_or(&primary).to_owned();
                                if this.try_lazy_resume(&selected, window) { cx.notify(); return; }
                                this.open_tab_rename(window, cx);
                                return;
                            }
                            room.select_group(index);
                            let selected = room.focused_tab_id().unwrap_or(&primary).to_owned();
                            this.try_lazy_resume(&selected, window);
                            this.focus.focus(window);
                            this.record_focus_control();
                            this.ensure_selected_attached();
                            this.advance_focus_control();
                            cx.notify();
                        }
                    }))
            })
            .collect::<Vec<_>>();

        Some(
            div()
                .id("tab-bar-controls")
                .debug_selector(|| "tab-bar-controls".into())
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .id("tab-scroll")
                        .debug_selector(|| "tab-scroll".into())
                        .flex()
                        .flex_1()
                        .items_center()
                        .gap_1()
                        .px(px(3.)) // Keep the leading and trailing cues inside the clip.
                        .min_w_0()
                        .overflow_x_scroll()
                        .track_scroll(&self.layout.tab_scroll)
                        .children(tabs)
                        .on_drag_move(cx.listener(Self::move_tab_drag))
                        .on_drop(cx.listener(Self::drop_tab_drag)),
                ),
        )
    }

    fn normal_control_status(tab: &TabView) -> Option<&'static str> {
        (tab.is_running() && tab.channel.is_some() && tab.mode == ControlMode::Readonly).then_some(
            if tab.control.pending.is_some() { "Taking control…" } else { "Read-only" },
        )
    }

    #[cfg(test)]
    #[cfg(test)]
    fn assert_terminal_actions(cx: &mut gpui::VisualTestContext, expected: &'static str) {
        assert!(cx.debug_bounds(expected).is_some());
        assert!(cx.debug_bounds("terminal-action-text:Take Control").is_none());
        assert!(cx.debug_bounds("terminal-action-text:Release Control").is_none());
    }

    fn terminal_action_label(label: &'static str) -> Div {
        crate::widgets::terminal_action_label(label)
    }

    #[cfg(test)]
    fn track_terminal_children(container: Div, surface: &'static str) -> Div {
        crate::widgets::track_terminal_children(container, surface)
    }

    fn peek_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.plugins.overlay.is_some() {
            return self.plugin_overlay_banner(cx);
        }
        let peek = self.peek.as_ref()?;
        let machine = self.machine(&peek.host);
        let connected = machine.is_some_and(MachineView::is_connected);
        let running = peek.tab.is_running();
        let control = peek.tab.mode == ControlMode::Control;
        let busy = peek.tab.control.pending.is_some();
        let title = peek.tab.display_title(80);
        let label = match (running, connected, control) {
            (false, _, _) => peek.tab.status.clone(),
            (_, false, _) => "Disconnected".into(),
            (_, _, true) => if cfg!(target_os = "macos") { "Control · Esc: Terminal · ⌘W: Close" } else { "Control · Esc: Terminal · Ctrl+W: Close" }.into(),
            _ if busy => "Taking control…".into(),
            _ => "Read-only · Esc: Close preview".into(),
        };
        let current_room = self
            .room()
            .filter(|r| self.active_host_id == peek.host && r.tabs.len() < MAX_TABS_PER_ROOM)
            .map(|r| r.id.clone());
        let mut top = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().text_xs().child("BG"))
            .children(machine.map(|m| {
                self.display_agent_icon(
                    &peek.host,
                    &self.resolve_tab_identity(m, &peek.tab).icon,
                    self.scale.current.px(13.),
                )
            }))
            .child(div().flex_1().min_w_0().truncate().child(format!(
                "{title} · {}",
                machine.map_or(peek.host.as_str(), |m| &m.profile.label)
            )))
            .children(peek.tab.activity.as_ref().and_then(|a| {
                a.agent_status
                    .as_ref()
                    .map(|s| self.tab_status_badge(s.state, a.activity_seq > a.seen_seq))
            }))
            .child(
                div()
                    .text_xs()
                    .min_w_0()
                    .truncate()
                    .text_color(rgb(0xd0d6df))
                    .child(label),
            );
        let mut actions = div().flex().items_center().gap_1();
        if running && connected {
            if let Some(room_id) = current_room {
                let move_button = crate::widgets::action_button(
                    cx,
                    "peek-move",
                    "Move to Current Room",
                    move |this, _, _| {
                        if let Some(peek) = &this.peek {
                            this.bridge.move_tab(
                                &peek.host,
                                peek.tab.id.clone(),
                                SessionMoveTarget::ExistingRoom {
                                    room_id: room_id.clone(),
                                },
                            );
                        }
                    },
                );
                actions = actions.child(move_button.debug_selector(|| "peek-move".into()));
            }
            let promote_button = crate::widgets::action_button(
                cx,
                "peek-promote",
                "Promote to New Room",
                |this, _, _| {
                    if let Some(peek) = &this.peek {
                        this.bridge.move_tab(
                            &peek.host,
                            peek.tab.id.clone(),
                            SessionMoveTarget::NewRoom { name: None },
                        );
                    }
                },
            );
            actions = actions.child(promote_button.debug_selector(|| "peek-promote".into()));
        }
        top = top
            .child(crate::widgets::action_button(cx, "peek-close", Self::terminal_action_label("Close preview"), |this, window, _| {
                this.dismiss_background_peek(window);
            }).flex_none().debug_selector(|| "peek-close".into()))
            .when(self.peek_end_available(peek), |top| {
                let pending = self.has_pending_close(&peek.host, &peek.tab.id, peek.tab.run_generation);
                let checking = self.pending_closes.values().any(|close| close.phase == PendingClosePhase::AwaitingCatalog && close.matches_peek(peek));
                let label = if checking { "Checking close…" } else if pending { "Ending…" } else { "End session" };
                top.child(crate::widgets::action_button_with_style(cx, "peek-end", label, !pending, |button| {
                    button.text_color(rgb(if pending { 0x9a9a9a } else { 0xffadb5 }))
                        .when(!pending, |button| button.hover(|b| b.bg(rgb(0x562e34))))
                }, Self::end_peek_session)
                    .flex_none().debug_selector(|| "peek-end".into()))
            });
        #[cfg(test)]
        let (top, actions) = (Self::track_terminal_children(top, "peek-header"), Self::track_terminal_children(actions, "peek-actions"));
        Some(
            div()
                .flex()
                .flex_col()
                .justify_center()
                .flex_none()
                .h(px(self.scale.current.px(PEEK_BANNER_HEIGHT)))
                .px_1()
                .gap_1()
                .overflow_hidden()
                .bg(rgb(0x263343))
                .child(top)
                .child(actions),
        )
    }



    fn old_host_banner_machine(&self, peek_host: Option<&str>) -> Option<&MachineView> {
        self.machine(peek_host.unwrap_or(&self.active_host_id))
            .filter(|m| {
                m.lacks_activity()
                    || (m.installing_progress.is_some()
                        && !matches!(
                            m.conn_state,
                            ConnectionState::HostNotInstalled(_)
                                | ConnectionState::HostKeyMismatch(_)
                                | ConnectionState::AuthRequired(_)
                                | ConnectionState::ProtocolIncompatible { .. }
                        ))
            })
    }

    fn reset_banner_machine(&self, peeking: bool) -> Option<&MachineView> {
        self.active_machine()
            .filter(|m| !peeking && m.reset_notice.is_some())
    }

    fn old_host_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let machine = self.old_host_banner_machine(self.peek.as_ref().map(|p| p.host.as_str()))?;
        let host = &machine.profile.id;
        let id = host.clone();
        let mut banner = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_1()
            .flex_none()
            .h(px(self.scale.current.px(RESET_BANNER_HEIGHT)))
            .overflow_hidden()
            .text_xs()
            .bg(rgb(0x3a3020))
            .text_color(rgb(0xf0d5a4))
            .child(div().flex_1().min_w_0().truncate().child(if matches!(machine.profile.transport, HostTransport::Local { .. }) {
                "Older local daemon: Process names & agent status unavailable · Restart ddg-host and ddg-terminal-server"
            } else if machine.install_refusal.is_some() {
                "Automatic remote installation refused · See manual instructions in the sidebar"
            } else if machine.update_confirm {
                "Update the remote host and keep the same Host ID?"
            } else if machine.installing_progress.is_some() {
                "Updating remote host"
            } else if matches!(machine.profile.transport, HostTransport::DockerExec { .. }) {
                "Older host: Agent status unavailable · Update the container manually"
            } else {
                "Older host: Agent status unavailable"
            }));
        if let Some(progress) = &machine.installing_progress {
            banner = banner.child(
                div().flex().items_center().gap_2().min_w_0()
                    .when_some(progress.percent(), |row, pct| {
                        row.child(Self::render_determinate_progress_bar(pct, Some(64.0), self.scale.current))
                    })
                    .child(div().min_w_0().truncate().child(progress.format_compact())),
            );
        } else if machine.install_refusal.is_none() && matches!(
            machine.profile.transport,
            HostTransport::Ssh { .. } | HostTransport::ContainerSsh { .. }
        ) {
            let confirm = machine.update_confirm;
            banner = banner.child(crate::widgets::action_button(
                cx,
                "legacy-host-update",
                if confirm {
                    "Confirm Update"
                } else {
                    "Update Remote Host"
                },
                move |this, _, cx| this.start_machine_install(&id, cx),
            ));
            if confirm {
                let id = host.to_owned();
                banner = banner.child(crate::widgets::action_button(
                    cx,
                    "legacy-host-update-cancel",
                    "Cancel",
                    move |this, _, _| {
                        if let Some(machine) = this.machine_mut(&id) {
                            machine.update_confirm = false;
                        }
                    },
                ));
            }
        }
        Some(banner)
    }

    fn render_terminal_panes(&mut self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let grid = self.terminal_font_grid();
        let FontGrid {
            family,
            width,
            height,
            ..
        } = grid;
        let scale = self.scale.current;
        let inset = px(scale.px(PANE_INSET));
        let (panes, dividers) = self.pane_geometry();
        let peek = self.peek.is_some();
        let (host_id, focused) = self
            .active_terminal_target()
            .map_or((self.active_host_id.clone(), None), |(host, tab)| {
                (host.to_owned(), Some(tab.id.clone()))
            });
        let connected = self
            .machine(&host_id)
            .is_some_and(MachineView::is_connected);
        let show_cursor = self.focus.is_focused(window)
            && self.focus_ctl.window_active
            && self.active_overlay.is_none();
        let input = if self.find.is_none() {
            self.prepare_terminal_input(window, cx)
        } else {
            None
        };
        let focus = self.focus.clone();
        let is_split = panes.len() > 1;
        let header_h = pane_header_height(scale, is_split);
        let mut terminal = div()
            .id("terminal")
            .debug_selector(|| "terminal".into())
            .flex_1()
            .min_h_0()
            .relative()
            .overflow_hidden();

        for (tab_id, rect) in panes {
            let size = scaled_pane_grid(pane_body_rect(rect, header_h), width, height, scale);
            let header = if is_split {
                self.machine(&host_id).and_then(|machine| {
                    machine
                        .rooms
                        .iter()
                        .flat_map(|r| &r.tabs)
                        .find(|tab| tab.id == tab_id)
                        .map(|tab| {
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .right_0()
                                .h(px(header_h))
                                .px_1()
                                .flex()
                                .items_center()
                                .gap_1()
                                .bg(rgb(0x252a31))
                                .font_family(".SystemUIFont")
                                .text_xs()
                                .child(self.display_agent_icon(
                                    &host_id,
                                    &self.top_tab_label(machine, tab).icon,
                                    scale.px(12.),
                                ))
                                .child(div().flex_1().min_w_0().truncate().child(tab.display_title(100)))
                                .children(Self::normal_control_status(tab).map(|status| div().child(status)))
                                .children(tab.activity.as_ref().and_then(|a| {
                                    a.agent_status.as_ref().map(|s| {
                                        self.tab_status_badge(s.state, a.activity_seq > a.seen_seq)
                                    })
                                }))
                        })
                })
            } else {
                None
            };
            let is_focused = focused.as_ref() == Some(&tab_id);
            let capture_move = is_focused.then(|| {
                let desktop = cx.weak_entity();
                Box::new(
                    move |event: &MouseMoveEvent, window: &mut Window, app: &mut App| {
                        let _ = desktop.update(app, |this, cx| {
                            if this.terminal_mouse.is_some() {
                                this.terminal_mouse_move(event, window, cx);
                            }
                        });
                    },
                ) as Box<dyn Fn(&MouseMoveEvent, &mut Window, &mut App)>
            });
            let find_open = self.find.as_ref().is_some_and(|find| find.target.tab == tab_id && find.target.host == host_id);
            let search = self.find.as_ref().filter(|_| find_open).and_then(|find| find.highlights.clone());
            let badge_offset = px(if find_open { self.find_bar_height() } else { 0. });
            let resize_allowed = is_focused && self.terminal_key_context()
                && self.terminal_tab(&host_id, &tab_id).is_some_and(|tab| self.terminal_channel_allowed(&host_id, tab));
            let Some(tab) = self.find_tab_mut(&host_id, &tab_id) else {
                continue;
            };
            let running = tab.is_running();
            let readonly = tab.mode != ControlMode::Control || tab.channel.is_none();
            let stopped = !running && !tab.closing;
            let status = tab.status.clone();
            let mut resize = None;
            if connected
                && resize_allowed
                && running
                && !tab.closing
                && tab.mode == ControlMode::Control
                && let Some(ch) = tab.channel
                && tab.reconcile_size(size)
            {
                resize = Some((ch, tab.control.conn_id));
            }
            let surface = &mut tab.surface;
            let frame = tab
                .vt
                .as_mut()
                .filter(|_| connected || peek)
                .map(|vt| {
                    terminal_canvas::prepare(&mut surface.cache, vt, grid, window, surface.id)
                })
                .unwrap_or_default();
            let search_pending = find_open && tab.vt.as_ref().is_some_and(|vt| vt.search_status() != Ok(SearchStatus::Complete));
            let search_dirty = find_open && tab.vt.as_ref().is_some_and(Vt::search_viewport_dirty);
            let body = terminal_canvas::body(
                frame,
                BodyOptions {
                    pane_id: surface.id,
                    tab_id: tab_id.clone(),
                    show_cursor: is_focused && show_cursor && running && !readonly && !tab.closing,
                    ime: input
                        .as_ref()
                        .filter(|_| is_focused)
                        .map(|input| (focus.clone(), input.clone())),
                    bounds: surface.bounds.clone(),
                    ime_bounds: surface.ime_bounds.clone(),
                    capture_move,
                    local_scroll_from_bottom: surface.local_scroll_from_bottom,
                    search: if search_dirty { None } else { search },
                    scroll_badge_top_offset: badge_offset,
                },
            );
            if search_pending {
                self.schedule_find_step(window, cx);
            }
            if let Some((ch, conn_id)) = resize {
                if let Some(connection) = self.plugin_overlay_connection(&host_id, ch) {
                    self.bridge.plugin_call(&host_id, connection, PluginCall::Resize(ch, size.0, size.1));
                } else {
                    self.bridge.send_resize(&host_id, conn_id, ch, size.0, size.1);
                }
            }

            let find_bar = find_open.then(|| self.render_find_bar(search_dirty, cx)).flatten();
            let click_id = tab_id.clone();
            let drop_id = tab_id.clone();
            let button_id = tab_id.clone();
            let button_host = host_id.clone();
            let platform_hover = self.file_drop.platform_drag_hover_tab.as_ref() == Some(&tab_id)
                && !self.file_drop_blocked();
            let pane = pane_box(rect)
                .debug_selector(|| format!("pane-{tab_id}"))
                .id(stable_elem_id("terminal-pane", &[&host_id, &tab_id]))
                .overflow_hidden()
                .when(is_split, |d| {
                    d.border(inset)
                        .border_color(rgb(if is_focused { 0x5c8aff } else { 0x2b2b2b }))
                })
                .when(!is_split && !platform_hover, |d| d.p(inset))
                .when(platform_hover, |d| d.border(inset).border_color(rgb(0x6b9fff)))
                .font_family(family)
                .text_size(px(scale.term_font_px()))
                .line_height(px(height))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        if this.focus_pane(&click_id, window) {
                            notify(cx, "pane_focus");
                        }
                    }),
                )
                .drag_over::<ExternalPaths>(move |style, _, _, _| {
                    let style = if is_split { style } else { style.p_0() };
                    style.border(inset).border_color(rgb(0x6b9fff))
                })
                .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                    this.handle_file_drop(&drop_id, paths.paths(), window, cx);
                    cx.notify();
                }))
                .children(header)
                .child({
                    let content = div()
                        .absolute()
                        .top(px(header_h))
                        .bottom_0()
                        .left(inset)
                        .right(inset)
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .children((!peek && connected && stopped).then(|| {
                            div().flex_none().flex().items_center().justify_between().gap_1().px_1().py_0p5()
                                .bg(rgb(0x222832)).font_family(".SystemUIFont").text_xs().line_height(px(scale.px(14.)))
                                .child(div().min_w_0().truncate().child(status))
                                .child(div().id(stable_elem_id("restart", &[&host_id, &tab_id]))
                                    .flex_none().px_1().rounded_sm().cursor_pointer().whitespace_nowrap()
                                    .text_color(rgb(0xf2f2f2)).hover(|s| s.bg(rgb(0x505b6b)))
                                    .child(Self::terminal_action_label("Start New Session"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.bridge.restart_tab(&button_host, button_id.clone(), size.0, size.1);
                                        this.focus_pane(&button_id, window);
                                        cx.notify();
                                    })))
                        }))
                        .children((!peek && connected).then(|| self.tab_recovery_banner(&host_id, &tab_id, cx)).flatten())
                        .child(
                            self.terminal_body_events(&host_id, &tab_id, cx)
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .child(body)
                                .children(find_bar),
                        );
                    #[cfg(test)]
                    let content = if !peek && is_focused { Self::track_terminal_children(content, "normal-body") } else { content };
                    content
                });
            terminal = terminal.child(pane);
        }
        terminal
            .children(dividers.into_iter().enumerate().map(|(i, hit)| {
                pane_box(hit.rect)
                    .id(("pane-divider", i))
                    .debug_selector(|| format!("pane-divider-{i}"))
                    .bg(rgb(0x2b2b2b))
                    .hover(|style| style.bg(rgb(0x5c8aff)))
                    .cursor(match hit.axis {
                        SplitAxis::Horizontal => CursorStyle::ResizeColumn,
                        SplitAxis::Vertical => CursorStyle::ResizeRow,
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.begin_pane_drag(&hit, event.position);
                            cx.notify();
                        }),
                    )
            }))
            .children(self.render_pending_paste(cx))
            .children(self.render_pending_attachment(cx))
    }

    fn switch_agent(
        &mut self,
        dir: RoomNavDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let rows = self.agent_rows();
        let eligible = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                let entry = &row.entry;
                self.machine(&entry.host).is_some_and(|machine| {
                    machine.is_connected() && machine.catalog_seq.is_some() && if entry.background {
                        machine.background.iter().any(|(room, tab)| {
                            room == &entry.room && tab.id == entry.tab && tab.is_running() && tab.is_selectable()
                        })
                    } else {
                        machine.rooms.iter().any(|room| {
                            room.id == entry.room && room.tabs.iter().any(|tab| {
                                tab.id == entry.tab && tab.is_selectable()
                            })
                        })
                    }
                })
            })
            .collect::<Vec<_>>();
        let len = eligible.len();
        if len == 0 {
            return false;
        }
        let current = self.active_terminal_target().and_then(|(host, tab)| {
            eligible
                .iter()
                .position(|(_, row)| row.entry.host == host && row.entry.tab == tab.id)
        });
        let next = match (dir, current) {
            (_, Some(_)) if len == 1 => return false,
            (RoomNavDir::Previous, Some(i)) => (i + len - 1) % len,
            (RoomNavDir::Next, Some(i)) => (i + 1) % len,
            (RoomNavDir::Previous, None) => len - 1,
            (RoomNavDir::Next, None) => 0,
        };
        let (index, row) = eligible[next];
        let top_changed = self.scale.ui_prefs.collapsed_sections.remove("section:agents");
        if self.reveal_agent_row(&rows, index) || top_changed {
            self.save_ui_prefs();
        }
        self.select_agent(&row.entry, window);
        self.sync_terminal_interaction(Some(window), cx);
        true
    }

    fn jump_urgent(&mut self, window: &mut Window) {
        let tree = self.agent_rows();
        let mut rows = tree
            .iter()
            .filter(|r| r.entry.urgent() < 4)
            .collect::<Vec<_>>();
        rows.sort_by_key(|r| r.entry.urgent());
        if rows.is_empty() {
            return;
        }
        let current = self.active_terminal_target().and_then(|(host, tab)| {
            rows.iter()
                .position(|r| r.entry.host == host && r.entry.tab == tab.id)
        });
        let index = current.map_or(0, |i| (i + 1) % rows.len());
        let row = rows[index];
        let row_index = tree
            .iter()
            .position(|r| std::ptr::eq(r, row))
            .expect("urgent row in tree");
        if self.reveal_agent_row(&tree, row_index) {
            self.save_ui_prefs();
        }
        self.select_agent(&row.entry, window);
    }

    fn route_key(
        zoom: Option<ZoomAction>,
        update: Option<bool>,
        machine: bool,
        settings: bool,
        rename: bool,
        reset: bool,
        key: &str,
    ) -> KeyRoute {
        if let Some(zoom) = zoom {
            KeyRoute::Zoom(zoom)
        } else if let Some(confirm) = update {
            match (key, confirm) {
                ("escape", true) => KeyRoute::UpdateCancel,
                ("escape", false) => KeyRoute::UpdateClose,
                _ => KeyRoute::UpdateTrap,
            }
        } else if machine {
            KeyRoute::Machine
        } else if settings {
            KeyRoute::Settings
        } else if rename {
            KeyRoute::Rename
        } else if reset && key == "escape" {
            KeyRoute::ResetNotice
        } else {
            KeyRoute::Terminal
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && self.cancel_tab_drag(window, cx) {
            self.input_owner_repeat.insert(event.keystroke.key.clone());
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if self.recovery_review_has_input() {
            self.pause_recovery();
            cx.stop_propagation();
            window.prevent_default();
            cx.notify();
            return;
        }
        if self.invalidate_find_if_stale(window) {
            cx.notify();
        }
        let key = &event.keystroke;
        if matches!(self.active_overlay, Some(ActiveOverlay::PluginCommandPalette(_))) {
            self.plugin_palette_key(event, window, cx);
            return;
        }
        let before = self.active_terminal_target().map(|(host, tab)| (host.to_owned(), tab.id.clone()));
        if self.worktree_key(event, window, cx) {
            if self.active_terminal_target().is_some_and(|(host, tab)| before.as_ref().is_none_or(|(h, id)| h != host || id != &tab.id))
                && self.focus.is_focused(window) {
                self.record_focus_control();
                self.advance_focus_control();
            }
            return;
        }
        if matches!(self.active_overlay, Some(ActiveOverlay::TabAddMenu(_))) {
            self.input_owner_repeat.insert(key.key.clone());
            cx.stop_propagation();
            window.prevent_default();
            self.tab_add_menu_key(event, window, cx);
            cx.notify();
            return;
        }
        // A key pressed in a local input owner must not repeat into the PTY.
        if event.is_held && self.find.is_none() && self.input_owner_repeat.contains(&key.key) {
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        self.input_owner_repeat.remove(&key.key);

        let m = key.modifiers;
        let reset = self.active_overlay.is_none()
            && self.peek.is_none()
            && self.active_room_id.is_none()
            && self
                .active_machine()
                .is_some_and(|machine| machine.reset_notice.is_some());
        let route = Self::route_key(
            zoom_action(&key.key, m, cfg!(target_os = "macos")),
            self.active_update_modal()
                .map(UpdateModal::has_confirmation),
            self.active_machine_modal().is_some(),
            self.settings_modal().is_some(),
            matches!(self.active_overlay, Some(ActiveOverlay::RenameModal(..))),
            reset,
            &key.key,
        );
        match route {
            KeyRoute::Zoom(action) => {
                cx.stop_propagation();
                self.apply_zoom_action(action, window, cx);
                return;
            }
            KeyRoute::UpdateCancel | KeyRoute::UpdateClose | KeyRoute::UpdateTrap => {
                cx.stop_propagation();
                if route == KeyRoute::UpdateClose {
                    self.close_update_modal(window, cx);
                } else if route == KeyRoute::UpdateCancel
                    && let Some(modal) = self.active_update_modal_mut()
                {
                    modal.cancel_confirmation();
                    cx.notify();
                }
                return;
            }
            _ => {}
        }
        if route == KeyRoute::Machine {
            match key.key.as_str() {
                "escape" => {
                    self.dismiss_machine_modal(cx);
                    cx.stop_propagation();
                    return;
                }
                "enter" => {
                    cx.stop_propagation();
                    self.save_machine_modal(cx);
                    return;
                }
                "tab" => {
                    if let Some(modal) = self.active_machine_modal_mut() {
                        modal.cycle_field(m.shift);
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                "backspace" => {
                    if let Some(modal) = self.active_machine_modal_mut().filter(|m| !m.is_busy()) {
                        modal.active_value_mut().pop();
                        modal.error = None;
                        modal.test_state = TestState::Idle;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                _ => {
                    let paste = (m.platform || m.control) && key.key == "v";
                    let text = if paste {
                        cx.read_from_clipboard().and_then(|item| item.text())
                    } else if !m.platform && !m.control {
                        key.key_char.clone()
                    } else {
                        None
                    };
                    if let Some(text) = text
                        && let Some(modal) = self.active_machine_modal_mut().filter(|m| !m.is_busy())
                    {
                        let target = modal.active_value_mut();
                        target.extend(
                            text.chars()
                                .filter(|c| !c.is_control())
                                .take(512usize.saturating_sub(target.chars().count())),
                        );
                        modal.error = None;
                        modal.test_state = TestState::Idle;
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
            }
        }
        let mac = cfg!(target_os = "macos");
        let primary = if mac {
            m.platform && !m.control
        } else {
            m.control && !m.platform
        };
        if route == KeyRoute::Rename
            && let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay
        {
            let input = self.rename_editable_input(state).cloned();
            let room_picking = state.room_edit.as_ref().is_some_and(|edit| edit.picking);
            if state.room_edit.as_ref().is_some_and(|edit| edit.delete_locked()) {
                if key.key == "escape" && !event.is_held {
                    self.finish_rename(false, window, cx);
                }
                window.prevent_default();
                cx.stop_propagation();
                return;
            }
            if self.rename_has_marked(cx)
                && !(room_picking && key.key == "escape")
            {
                return;
            }
            match key.key.as_str() {
                "escape" if !event.is_held => self.finish_rename(false, window, cx),
                "enter" if !event.is_held && input.is_some() && !room_picking => {
                    self.finish_rename(true, window, cx);
                }
                "backspace" if input.is_some() => {
                    if let Some(input) = input {
                        input.update(cx, |input, _| input.pop_char());
                    }
                    cx.notify();
                }
                "v" if primary && input.is_some() => {
                    if let Some(input) = input
                        && let Some(clip) = cx.read_from_clipboard().and_then(|item| item.text())
                    {
                        input.update(cx, |input, _| input.paste(&clip));
                        cx.notify();
                    }
                }
                _ if input.is_some() && !m.control && !m.alt && !m.platform
                    && key.key_char.as_ref().is_some_and(|s| !s.chars().any(char::is_control)) =>
                {
                    return;
                }
                _ => {}
            }
            cx.stop_propagation();
            return;
        }
        let global = primary && m.shift && !m.alt;
        if plugin_overlay::palette_chord(key, mac) && route == KeyRoute::Terminal
            && self.peek.is_none() && self.find.is_none() && self.pending_paste.is_none()
            && self.terminal_input.as_ref().is_none_or(|input| input.read(cx).marked.is_empty())
        {
            if !event.is_held { self.open_plugin_palette(window, cx); }
            self.input_owner_repeat.insert(key.key.clone());
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if let Some(ActiveOverlay::AgentLauncher(launcher)) = &mut self.active_overlay {
            if key.key == "escape" || (global && key.key == "p") {
                self.active_overlay = None;
            } else if settings_key(&key.key, m, mac) {
                self.open_agent_settings(window, cx);
            } else {
                let count = if self.agent_error.is_none() {
                    launcher.matches(&self.agents).len()
                } else {
                    0
                };
                if let Some(index) = launcher.key(key, count) {
                    self.launch_from_picker(index);
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.handle_preset_key(key, window) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if route == KeyRoute::Settings {
            cx.stop_propagation();
            let Some(modal) = self.active_agent_modal_mut() else {
                if key.key == "escape" {
                    self.close_settings_modal(window, cx);
                }
                return;
            };
            if key.key == "escape" {
                if modal.confirm.is_some() {
                    modal.confirm = None;
                } else {
                    self.close_settings_modal(window, cx);
                }
            } else if !modal.blocked
                && key.key == "enter"
                && modal.confirm.is_none()
                && !modal.conflict
            {
                self.save_agent_settings(false);
            } else if !modal.blocked {
                let text = if primary && key.key == "v" {
                    cx.read_from_clipboard().and_then(|item| item.text())
                } else if !m.platform && !m.control {
                    key.key_char.clone()
                } else {
                    None
                };
                if key.key == "backspace" || text.is_some() {
                    modal.update_value(key.key == "backspace", text.as_deref());
                    self.preset_control = None;
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.plugins.overlay.is_some() && self.plugin_overlay_key(event, window, cx) {
            return;
        }
        if settings_key(&key.key, m, mac)
            || global && matches!(key.key.as_str(), "p" | "a" | "t" | "n")
        {
            match key.key.as_str() {
                "p" => self.open_launcher(),
                "a" => self.jump_urgent(window),
                "t" => self.launch_default(0),
                "n" => self.launch_default(2),
                _ => self.open_agent_settings(window, cx),
            }
            self.invalidate_find_if_stale(window);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.plugins.overlay.is_none() && let Some(peek) = &self.peek
            && peek_close_key(&key.key, primary && !m.shift && !m.alt, peek.tab.mode)
        {
            self.dismiss_background_peek(window);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if route == KeyRoute::ResetNotice
            && let Some(machine) = self
                .machines
                .iter_mut()
                .find(|m| m.profile.id == self.active_host_id)
            && let Some(notice) = &machine.reset_notice
        {
            machine.dismiss_reset_notice(&notice.notice_id.clone());
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if terminal_interaction::is_find_shortcut(key, mac) && self.open_find(window, cx) {
            self.input_owner_repeat.insert(key.key.clone());
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if self.find.is_some() && tab_action(&key.key, m, mac).is_none() {
            self.find_key(event, window, cx);
            return;
        }
        if self.plugin_shortcut(event, window, cx) {
            self.input_owner_repeat.insert(key.key.clone());
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        let agent = agent_nav_action(&key.key, m, mac);
        let room = room_nav_action(&key.key, m, mac).filter(|_| self.peek.is_none());
        if self.terminal_has_keyboard()
            && self.focus.contains_focused(window, cx)
            && let Some(dir) = agent.or(room)
        {
            let had_marked_ime = self
                .terminal_input
                .as_ref()
                .is_some_and(|input| !input.read(cx).marked.is_empty());
            let stale_paste = self.sync_terminal_interaction(Some(window), cx);
            let has_marked_text = self
                .terminal_input
                .as_ref()
                .is_some_and(|input| !input.read(cx).marked.is_empty());
            if self.pending_paste.is_some() || has_marked_text {
                if stale_paste {
                    cx.notify();
                }
                return self.terminal_key(event, window, cx);
            }
            let switched = if self.layout.pane_drag.is_some() {
                false
            } else if agent.is_some() {
                self.switch_agent(dir, window, cx)
            } else {
                self.switch_room(dir, window, cx)
            };
            cx.stop_propagation();
            window.prevent_default();
            if switched {
                notify(cx, "keyboard");
            } else if stale_paste || (had_marked_ime && self.terminal_input.is_none()) {
                cx.notify();
            }
            return;
        }
        if self.peek.is_none()
            && let Some(action) = tab_action(&key.key, m, mac)
        {
            if event.is_held && matches!(action, TabAction::Add | TabAction::Close) {
                cx.stop_propagation();
                return;
            }
            self.run_tab_action(action, window, cx);
        } else {
            return self.terminal_key(event, window, cx);
        }
        cx.stop_propagation();
        notify(cx, "keyboard");
    }
}

impl Desktop {
    fn find_target(&self) -> Option<FindTarget> {
        if self.peek.is_some()
            || self.pending_paste.is_some()
            || self.active_overlay.is_some()
        {
            return None;
        }
        let (host, tab) = self.active_terminal_target()?;
        if tab.closing || tab.vt.is_none() || !self.machine(host)?.has_live_catalog() {
            return None;
        }
        Some(FindTarget {
            host: host.into(),
            tab: tab.id.clone(),
            run: tab.run_generation,
            surface: tab.surface.id,
            channel: tab.channel,
        })
    }

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.focus_ctl.window_active {
            return false;
        }
        let Some(target) = self.find_target() else {
            return false;
        };
        if let Some(find) = &self.find
            && find.target == target
        {
            find.input.update(cx, |input, _| {
                if !input.has_marked() {
                    input.select_all();
                }
            });
            find.focus.focus(window);
            cx.notify();
            return true;
        }
        if !self.focus.is_focused(window)
            || self
                .terminal_input
                .as_ref()
                .is_some_and(|input| !input.read(cx).marked.is_empty())
        {
            return false;
        }
        self.close_find(window);
        self.cancel_attachment();
        self.cancel_pending_file_drop(None);
        self.terminal_input = None;
        let desktop = cx.weak_entity();
        let input = cx.new(|_| FindTextInput::new(desktop, target.clone()));
        let focus = cx.focus_handle();
        focus.focus(window);
        self.find = Some(FindSession {
            target,
            input,
            focus,
            highlights: None,
            status: String::new(),
            auto_select: false,
            pending_navigation: None,
            scheduled: false,
        });
        cx.notify();
        true
    }

    fn close_find(&mut self, window: &mut Window) {
        if self
            .find
            .as_ref()
            .is_some_and(|find| find.focus.is_focused(window))
        {
            self.focus.focus(window);
        }
        if let Some(find) = self.find.take()
            && let Some(tab) = self.find_tab_mut(&find.target.host, &find.target.tab)
            && tab.surface.id == find.target.surface
            && let Some(vt) = &mut tab.vt
        {
            vt.search_close();
        }
    }

    fn invalidate_find_if_stale(&mut self, window: &mut Window) -> bool {
        let stale = self
            .find
            .as_ref()
            .is_some_and(|find| self.find_target().as_ref() != Some(&find.target));
        if stale {
            self.close_find(window);
        }
        stale
    }

    fn is_active_find_input(&self, id: EntityId, target: &FindTarget, window: &Window) -> bool {
        self.focus_ctl.window_active
            && self.find.as_ref().is_some_and(|find| {
                find.input.entity_id() == id
                    && &find.target == target
                    && find.focus.is_focused(window)
            })
            && self.find_target().as_ref() == Some(target)
    }

    fn on_find_query_changed(&mut self, query: &str, window: &Window, cx: &mut Context<Self>) {
        let Some(find) = &self.find else {
            return;
        };
        let target = find.target.clone();
        let Some(vt) = self
            .find_tab_mut(&target.host, &target.tab)
            .and_then(|tab| tab.vt.as_mut())
        else {
            return;
        };
        let result = vt.search_set_needle(query);
        if result.is_err() {
            vt.search_close();
        }
        let find = self.find.as_mut().unwrap();
        find.highlights = None;
        find.auto_select = !query.is_empty() && result.is_ok();
        find.pending_navigation = None;
        find.status = match result {
            Err(_) => "Error",
            Ok(_) if query.is_empty() => "",
            Ok(_) => "Searching…",
        }
        .into();
        if find.auto_select {
            self.schedule_find_step(window, cx);
        }
    }

    fn schedule_find_step(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut().filter(|find| !find.scheduled) else {
            return;
        };
        find.scheduled = true;
        let id = find.input.entity_id();
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Retain one frame callback even if the timer wins repeatedly in an occluded window.
        if let Some(slot) = &self.find_frame {
            slot.set(Some(tx));
        } else {
            let slot = Rc::new(Cell::new(Some(tx)));
            self.find_frame = Some(slot.clone());
            let desktop = cx.weak_entity();
            window.on_next_frame(move |_, app| {
                let _ = desktop.update(app, |desktop, _| desktop.find_frame = None);
                if let Some(tx) = slot.take() {
                    let _ = tx.send(());
                }
            });
        }
        cx.spawn_in(window, async move |desktop, cx| {
            tokio::select! {
                _ = rx => {},
                _ = cx.background_executor().timer(Duration::from_millis(32)) => {},
            }
            let _ = cx.update(|window, app| {
                let _ = desktop.update(app, |this, cx| {
                    if this
                        .find
                        .as_ref()
                        .is_some_and(|find| find.input.entity_id() == id)
                    {
                        if !this.invalidate_find_if_stale(window) {
                            this.find.as_mut().unwrap().scheduled = false;
                            if this.advance_find() {
                                this.schedule_find_step(window, cx);
                            }
                        }
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    fn advance_find(&mut self) -> bool {
        let Some(find) = &self.find else {
            return false;
        };
        if find.status.is_empty() || find.status == "Error" {
            return false;
        }
        let target = find.target.clone();
        let auto_select = find.auto_select;
        let pending = find.pending_navigation;
        let h = self.terminal_font_grid().height;
        let margin = (self.find_bar_height() / h).ceil() as u16;
        let Some(tab) = self.find_tab_mut(&target.host, &target.tab) else {
            return false;
        };
        let Some(vt) = &mut tab.vt else {
            return false;
        };
        let surface = &mut tab.surface;
        let result = (|| {
            let status = vt.search_step(64, Duration::from_millis(2))?;
            let mut snapshot = vt.search_snapshot()?;
            if status == SearchStatus::Complete
                && snapshot.total_matches > 0
                && (pending.is_some() || (auto_select && snapshot.selected_index.is_none()))
            {
                // Before the initial selection, navigation still starts at the newest hit.
                if (auto_select && snapshot.selected_index.is_none()) || pending != Some(false) {
                    vt.search_select_next()?;
                } else {
                    vt.search_select_prev()?;
                }
                snapshot = vt.search_snapshot()?;
                if let Some(row) = snapshot.selected_vt_row {
                    let viewport = surface.viewport(vt, h);
                    let margin = margin.min(viewport.visible_rows.saturating_sub(1));
                    // In VT history the pane crops from the top, so move the VT viewport.
                    // At live bottom or on alt-screen the pane can move its local crop.
                    if viewport.vt_history > 0 || (row < margin && !vt.alt_screen()) {
                        let delta = if row < margin {
                            row as isize - margin as isize
                        } else {
                            (row.saturating_sub(viewport.visible_rows.saturating_sub(1)) as u64)
                                .min(viewport.vt_history) as isize
                        };
                        if delta != 0 {
                            vt.scroll(delta);
                            vt.search_feed()?;
                            snapshot = vt.search_snapshot()?;
                        }
                    }
                    if let Some(row) = snapshot.selected_vt_row {
                        surface.viewport(vt, h).ensure_vt_row_visible(
                            &mut surface.local_scroll_from_bottom,
                            row,
                            margin,
                        );
                    }
                }
            }
            Ok::<_, vt::terminal::SearchError>(snapshot)
        })();
        if result.is_err() {
            vt.search_close();
        }
        let find = self.find.as_mut().unwrap();
        match result {
            Ok(snapshot) => {
                let running = snapshot.status != SearchStatus::Complete;
                find.status = if running {
                    "Searching…".into()
                } else {
                    find.auto_select = false;
                    find.pending_navigation = None;
                    format!(
                        "{}/{}",
                        snapshot.selected_index.map_or(0, |i| i + 1),
                        snapshot.total_matches
                    )
                };
                find.highlights = Some(snapshot.highlights.into());
                running
            }
            Err(_) => {
                find.status = "Error".into();
                find.highlights = None;
                false
            }
        }
    }

    fn find_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        self.input_owner_repeat.insert(key.key.clone());
        let Some(find) = &self.find else {
            return;
        };
        if find.input.read(cx).has_marked() {
            // Leave IME composition keys to the platform; none can take the terminal route.
            return;
        }
        let m = key.modifiers;
        let plain = !m.control && !m.platform && !m.alt && !m.function;
        if plain && !m.shift && key.key == "escape" {
            cx.stop_propagation();
            window.prevent_default();
            if !event.is_held {
                self.dismiss_find(window, cx);
            }
        } else if plain
            && (key.key == "enter" || (!m.shift && matches!(key.key.as_str(), "up" | "down")))
        {
            cx.stop_propagation();
            window.prevent_default();
            if !event.is_held {
                self.navigate_find(!m.shift && key.key != "down", window, cx);
            }
        } else {
            let (handled, query) = find.input.update(cx, |input, cx| {
                let handled = input.edit_key(key, cx);
                (handled, input.take_query_change())
            });
            if handled {
                cx.stop_propagation();
                window.prevent_default();
                if let Some(query) = query {
                    self.on_find_query_changed(&query, window, cx);
                }
                cx.notify();
            } else if (m.control || m.platform)
                || key
                    .key_char
                    .as_ref()
                    .is_none_or(|text| text.chars().any(char::is_control))
            {
                cx.stop_propagation();
                window.prevent_default();
            }
        }
    }

    fn find_navigation_enabled(&self, cx: &App) -> bool {
        self.find.as_ref().is_some_and(|find| {
            !find.status.is_empty()
                && find.status != "Error"
                && !find.input.read(cx).has_marked()
                && (find.status != "0/0"
                    || self
                        .terminal_tab(&find.target.host, &find.target.tab)
                        .and_then(|tab| tab.vt.as_ref())
                        .is_some_and(Vt::search_viewport_dirty))
        })
    }

    fn navigate_find(&mut self, older: bool, window: &Window, cx: &mut Context<Self>) {
        if !self.find_navigation_enabled(cx) {
            return;
        }
        let target = &self.find.as_ref().unwrap().target;
        let ready = self
            .terminal_tab(&target.host, &target.tab)
            .and_then(|tab| tab.vt.as_ref())
            .is_some_and(|vt| vt.search_status() == Ok(SearchStatus::Complete));
        self.find.as_mut().unwrap().pending_navigation = Some(older);
        if !ready || self.advance_find() {
            self.schedule_find_step(window, cx);
        }
        cx.notify();
    }

    fn dismiss_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_find(window);
        cx.notify();
    }

    fn find_bar_height(&self) -> f32 {
        self.scale.current.px(28.)
    }

    fn render_find_bar(&self, dirty: bool, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let find = self.find.as_ref()?;
        let focus = find.focus.clone();
        let input = find.input.clone();
        let clicked = input.clone();
        let entity = input.entity_id();
        let target = find.target.clone();
        let h = px(self.find_bar_height());
        let can_navigate = self.find_navigation_enabled(cx);
        Some(
            div()
                .id("terminal-find")
                .debug_selector(|| "terminal-find".into())
                .absolute()
                .top_0()
                .right_0()
                .max_w_full()
                .h(h)
                .occlude()
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .rounded_sm()
                .bg(rgb(0x272b31))
                .text_color(rgb(0xffffff))
                .text_xs()
                .font_family(".SystemUIFont")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("find-text")
                        .debug_selector(|| "find-text".into())
                        .track_focus(&focus)
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .w(px(168.))
                        .h(h - px(6.))
                        .bg(rgb(0x141619))
                        .cursor(CursorStyle::IBeam)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                if this.is_active_find_input(entity, &target, window) {
                                    clicked.update(cx, |input, _| input.click(event.position));
                                    cx.notify();
                                }
                                cx.stop_propagation();
                            }),
                        )
                        .child(
                            canvas(
                                |_, _, _| (),
                                move |bounds, _, window, app| {
                                    input.update(app, |input, cx| input.paint(bounds, window, cx));
                                    window.handle_input(
                                        &focus,
                                        ElementInputHandler::new(bounds, input),
                                        app,
                                    );
                                },
                            )
                            .absolute()
                            .size_full()
                            .top_0()
                            .left_0(),
                        ),
                )
                .child(div().flex_none().child(if dirty {
                    "Searching…".into()
                } else {
                    find.status.clone()
                }))
                .children(
                    [("older", "↑"), ("newer", "↓"), ("close", "×")]
                        .into_iter()
                        .map(|(id, label)| {
                            div()
                                .id(SharedString::from(format!("find-{id}")))
                                .debug_selector(move || format!("find-{id}"))
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .map(|button| {
                                    if id != "close" && !can_navigate {
                                        return button.text_color(rgb(0x868b93));
                                    }
                                    button
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(0x454b54)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if this.find.as_ref().is_some_and(|find| find.input.entity_id() == entity) {
                                                if this.invalidate_find_if_stale(window) {
                                                    cx.notify();
                                                } else if id == "close" {
                                                    this.dismiss_find(window, cx);
                                                } else if this.find_navigation_enabled(cx) {
                                                    this.navigate_find(id == "older", window, cx);
                                                }
                                            }
                                            cx.stop_propagation();
                                        }))
                                })
                                .child(label)
                        }),
                ),
        )
    }

    fn terminal_font_grid(&self) -> FontGrid {
        let (family, width, height) = self.scale.font_grid;
        FontGrid {
            family,
            width,
            height,
            font_size: self.scale.current.term_font_px(),
        }
    }

    fn terminal_has_keyboard(&self) -> bool {
        self.find.is_none() && self.terminal_key_context()
    }

    fn terminal_key_context(&self) -> bool {
        self.focus_ctl.window_active && self.active_overlay.is_none() && !self.recovery_review_has_input() && self.plugin_terminal_input_allowed()
    }

    fn terminal_tab(&self, host: &str, tab_id: &str) -> Option<&TabView> {
        if let Some(peek) = &self.peek
            && peek.host == host
            && peek.tab.id == tab_id
        {
            return Some(&peek.tab);
        }
        self.machine(host)?
            .rooms
            .iter()
            .flat_map(|room| &room.tabs)
            .find(|tab| tab.id == tab_id)
    }

    fn mouse_target(&self, host: &str, tab_id: &str) -> Option<MouseTarget> {
        let tab = self.terminal_tab(host, tab_id)?;
        let connected = self.machine(host)?.is_connected();
        if tab.closing || !connected && self.peek.is_none() {
            return None;
        }
        Some(MouseTarget {
            host_id: host.to_owned(),
            tab_id: tab.id.clone(),
            run_generation: tab.run_generation,
            channel: tab.channel,
            mode: tab.mode,
            connected,
            running: tab.is_running(),
            can_report: connected
                && tab.is_running()
                && tab.mode == ControlMode::Control
                && tab.channel.is_some(),
        })
    }

    fn terminal_mouse_is_current(&self, state: &TerminalMouseState) -> bool {
        let MouseTarget {
            host_id, tab_id, ..
        } = state.target();
        self.terminal_key_context()
            && self.layout.pane_drag.is_none()
            && self.layout.sidebar_drag.is_none()
            && self.layout.sidebar_split_drag.is_none()
            && self
                .active_terminal_target()
                .is_some_and(|(host, tab)| host == host_id && &tab.id == tab_id)
            && self.tab_is_visible(host_id, tab_id)
            && self.mouse_target(host_id, tab_id).is_some_and(|target| {
                self.terminal_tab(host_id, tab_id)
                    .and_then(|tab| tab.vt.as_ref())
                    .is_some_and(|vt| state.matches(&target, vt))
            })
    }

    fn sync_terminal_interaction(&mut self, window: Option<&mut Window>, cx: &App) -> bool {
        self.cancel_stale_file_drop();
        // The windowless autoscroll tick leaves Find invalidation to the window callbacks.
        let (closed_find, focused) = window.map_or((false, true), |window| {
            let stale_attachment = self.sync_attachment(window);
            let closed_find = self.invalidate_find_if_stale(window);
            (closed_find || stale_attachment, self.focus.contains_focused(window, cx))
        });
        if self
            .terminal_mouse
            .as_ref()
            .is_some_and(|state| !focused || !self.terminal_mouse_is_current(state))
        {
            self.cancel_terminal_mouse();
        }
        if self.pending_paste.is_none() && self.terminal_input.is_none() {
            return closed_find;
        }
        let control = focused.then(|| self.control_target()).flatten();
        let stale_ime = self.terminal_input.as_ref().is_some_and(|input| {
            let (host, tab, run, channel) = &input.read(cx).target;
            control != Some((host.as_str(), tab.as_str(), *run, *channel))
        });
        let stale_paste = self.pending_paste.as_ref().is_some_and(|pending| {
            let target = control
                .filter(|_| self.peek.is_none())
                .map(|(host, tab, run, channel)| (host.to_owned(), tab.to_owned(), run, channel));
            let bracketed = self.paste_is_bracketed(target.as_ref());
            !pending.matches(target.as_ref(), bracketed)
        });
        if stale_ime {
            self.terminal_input = None;
        }
        if stale_paste {
            self.pending_paste = None;
        }
        stale_paste || closed_find
    }

    fn cancel_terminal_mouse(&mut self) {
        self.terminal_autoscroll = None;
        if let Some(state @ TerminalMouseState::AppMouse { button, .. }) =
            self.terminal_mouse.take()
        {
            self.release_app_mouse(&state, button, self.terminal_pointer, Modifiers::default());
        }
    }

    fn release_app_mouse(
        &mut self,
        state: &TerminalMouseState,
        button: MouseButton,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) {
        let MouseTarget {
            host_id, tab_id, ..
        } = state.target();
        let Some(live) = self
            .mouse_target(host_id, tab_id)
            .filter(|target| target.can_report)
        else {
            return;
        };
        if !self
            .terminal_tab(host_id, tab_id)
            .and_then(|tab| tab.vt.as_ref())
            .is_some_and(|vt| state.matches(&live, vt))
        {
            return;
        }
        // The encoder clamps an outside release to the original pane's grid.
        self.send_terminal_mouse(
            &live,
            position,
            modifiers,
            vt::terminal::MouseAction::Release,
            Some(button),
        );
    }

    fn send_terminal_mouse(
        &mut self,
        target: &MouseTarget,
        position: Point<Pixels>,
        modifiers: Modifiers,
        action: vt::terminal::MouseAction,
        button: Option<MouseButton>,
    ) -> bool {
        let (_, width, height) = self.scale.font_grid;
        let Some(channel) = target.channel.filter(|_| target.can_report) else {
            return false;
        };
        let bytes = self
            .find_tab_mut(&target.host_id, &target.tab_id)
            .and_then(|tab| {
                terminal_interaction::encode_mouse(
                    tab.vt.as_mut()?,
                    tab.surface.bounds.get()?,
                    position,
                    (width, height),
                    modifiers,
                    action,
                    button,
                )
            });
        bytes.is_some_and(|bytes| self.send_terminal_bytes(&target.host_id, channel, &bytes))
    }

    fn terminal_body_events(&self, host: &str, tab: &str, cx: &mut Context<Self>) -> Div {
        let mut body = div();
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            let (host, tab) = (host.to_owned(), tab.to_owned());
            body = body.on_mouse_down(
                button,
                cx.listener(move |this, event, window, cx| {
                    this.terminal_mouse_down(&host, &tab, event, window, cx);
                }),
            );
        }
        let (host, tab) = (host.to_owned(), tab.to_owned());
        let (hover_host, hover_tab) = (host.clone(), tab.clone());
        body.on_scroll_wheel(cx.listener(move |this, event, _, cx| {
            this.terminal_wheel(&host, &tab, event, cx);
        }))
        .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, window, _| {
            if this.terminal_mouse.is_none()
                && this.layout.pane_drag.is_none()
                && this.layout.sidebar_drag.is_none()
                && this.layout.sidebar_split_drag.is_none()
                && event.pressed_button.is_none()
                && !event.modifiers.shift
                && this
                    .input_target(window)
                    .is_some_and(|(host, tab, ..)| host == hover_host && tab == hover_tab)
                && let Some(target) = this.mouse_target(&hover_host, &hover_tab)
            {
                this.send_terminal_mouse(
                    &target,
                    event.position,
                    event.modifiers,
                    vt::terminal::MouseAction::Motion,
                    None,
                );
            }
        }))
    }

    fn terminal_mouse_down(
        &mut self,
        host: &str,
        tab_id: &str,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use terminal_interaction::{
            GestureModes, PointerRoute, pointer_route, return_to_bottom,
        };
        if event.first_mouse {
            self.terminal_mouse = None;
            self.terminal_autoscroll = None;
            if event.button == MouseButton::Left && self.active_overlay.is_none() && self.tab_is_visible(host, tab_id) {
                self.focus_pane(tab_id, window);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if self.layout.pane_drag.is_some()
            || self.layout.sidebar_drag.is_some()
            || self.layout.sidebar_split_drag.is_some()
            || self.terminal_mouse.is_some()
            || !self.focus_ctl.window_active
            || self.active_overlay.is_some()
            || !self.tab_is_visible(host, tab_id)
        {
            return;
        }
        let grid = self.terminal_font_grid();
        let Some(target) = self.mouse_target(host, tab_id) else {
            return;
        };
        let Some((route, bounds, viewport, modes, badge)) =
            self.terminal_tab(host, tab_id).and_then(|tab| {
                let vt = tab.vt.as_ref()?;
                let bounds = tab.surface.bounds.get()?;
                let viewport = tab.surface.viewport(vt, grid.height);
                Some((
                    pointer_route(
                        target.can_report && !self.find.as_ref().is_some_and(|find| find.target.surface == tab.surface.id),
                        vt.mouse_tracking(),
                        event.modifiers.shift,
                    ),
                    bounds,
                    viewport,
                    GestureModes::read(vt),
                    terminal_canvas::offset_scroll_badge_bounds(
                        bounds, viewport.history(), grid,
                        px(if self.find.as_ref().is_some_and(|find| find.target.surface == tab.surface.id) {
                            self.find_bar_height()
                        } else { 0. }),
                    ),
                ))
            })
        else {
            return;
        };
        if route == PointerRoute::Local && event.button != MouseButton::Left {
            return;
        }
        if !self.focus_pane(tab_id, window) {
            return;
        }

        self.terminal_pointer = event.position;
        let button = event.button;
        if button == MouseButton::Left
            && badge.is_some_and(|bounds| bounds.contains(&event.position))
        {
            if let Some(tab) = self.find_tab_mut(host, tab_id)
                && let Some(vt) = &mut tab.vt
            {
                return_to_bottom(vt, &mut tab.surface.local_scroll_from_bottom);
            }
        } else {
            match route {
                PointerRoute::App => {
                    if self.send_terminal_mouse(
                        &target,
                        event.position,
                        event.modifiers,
                        vt::terminal::MouseAction::Press,
                        Some(button),
                    ) {
                        self.terminal_mouse = Some(TerminalMouseState::AppMouse {
                            target,
                            modes,
                            button,
                        });
                    }
                }
                PointerRoute::Local => {
                    if let Some(vt) = self
                        .find_tab_mut(host, tab_id)
                        .and_then(|tab| tab.vt.as_mut())
                        && let Some(hit) = viewport.hit(
                            bounds,
                            event.position,
                            (grid.width, grid.height),
                            vt.size().0,
                        )
                    {
                        self.terminal_mouse = Some(TerminalMouseState::start_selection(
                            target,
                            vt,
                            event.position,
                            hit,
                            event.click_count,
                        ));
                    }
                }
            }
        }
        cx.stop_propagation();
        notify(cx, "terminal_mouse_down");
    }

    fn terminal_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sync_terminal_interaction(Some(window), cx) {
            cx.notify();
        }
        let Some(mut state) = self.terminal_mouse.take() else {
            return;
        };
        let button = match &state {
            TerminalMouseState::AppMouse { button, .. } => *button,
            TerminalMouseState::Selecting { .. } => MouseButton::Left,
        };
        if event.pressed_button != Some(button) {
            self.terminal_mouse = Some(state);
            self.cancel_terminal_mouse();
            return;
        }
        self.terminal_pointer = event.position;
        let mut outside = false;
        match &state {
            TerminalMouseState::AppMouse { target, .. } => {
                self.send_terminal_mouse(
                    target,
                    event.position,
                    event.modifiers,
                    vt::terminal::MouseAction::Motion,
                    Some(button),
                );
            }
            TerminalMouseState::Selecting { .. } => {
                if let Some((vt, _, viewport, hit)) =
                    self.selection_at(state.target(), event.position)
                {
                    outside = hit.vertical_outside != 0
                        && (!vt.alt_screen()
                            || (state.target().mode == ControlMode::Readonly
                                && viewport.max_local > 0));
                    if state.update_selection(vt, event.position, hit) {
                        notify(cx, "selection");
                    }
                }
            }
        }
        self.terminal_mouse = Some(state);
        if outside && self.terminal_autoscroll.is_none() {
            self.terminal_autoscroll = Some(cx.spawn(async |desktop, cx| {
                loop {
                    cx.background_executor()
                        .timer(terminal_interaction::AUTOSCROLL_INTERVAL)
                        .await;
                    if !desktop
                        .update(cx, |this, cx| this.tick_terminal_autoscroll(cx))
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
            }));
        } else if !outside {
            self.terminal_autoscroll = None;
        }
    }

    fn selection_at(
        &mut self,
        target: &MouseTarget,
        position: Point<Pixels>,
    ) -> Option<(
        &mut Vt,
        &mut u16,
        terminal_interaction::Viewport,
        terminal_interaction::CellHit,
    )> {
        let (_, width, height) = self.scale.font_grid;
        let tab = self.find_tab_mut(&target.host_id, &target.tab_id)?;
        let vt = tab.vt.as_mut()?;
        let viewport = tab.surface.viewport(vt, height);
        let hit = viewport.hit(
            tab.surface.bounds.get()?,
            position,
            (width, height),
            vt.size().0,
        )?;
        Some((vt, &mut tab.surface.local_scroll_from_bottom, viewport, hit))
    }

    fn tick_terminal_autoscroll(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_terminal_interaction(None, cx);
        let Some(mut state @ TerminalMouseState::Selecting { .. }) = self.terminal_mouse.take()
        else {
            return false;
        };
        let changed = self
            .selection_at(state.target(), self.terminal_pointer)
            .is_some_and(|(vt, local, viewport, hit)| state.autoscroll(vt, hit, viewport, local));
        self.terminal_mouse = Some(state);
        if changed {
            notify(cx, "selection_autoscroll");
        } else {
            self.terminal_autoscroll = None;
        }
        changed
    }

    fn terminal_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_terminal_interaction(Some(window), cx) {
            cx.notify();
        }
        let Some(mut state) = self.terminal_mouse.take() else {
            return;
        };
        match &state {
            TerminalMouseState::AppMouse { button, .. } if *button == event.button => {
                self.release_app_mouse(&state, *button, event.position, event.modifiers);
            }
            TerminalMouseState::Selecting { .. } if event.button == MouseButton::Left => {
                if let Some((vt, _, _, hit)) = self.selection_at(state.target(), event.position)
                    && state.update_selection(vt, event.position, hit)
                {
                    notify(cx, "selection");
                }
            }
            _ => {
                self.terminal_mouse = Some(state);
                return;
            }
        }
        self.terminal_autoscroll = None;
    }

    fn terminal_wheel(
        &mut self,
        host: &str,
        tab_id: &str,
        event: &ScrollWheelEvent,
        cx: &mut Context<Self>,
    ) {
        use terminal_interaction::{WheelRoute, encode_wheel, wheel_route};
        if self.terminal_mouse.is_some()
            || self.layout.pane_drag.is_some()
            || self.layout.sidebar_drag.is_some()
            || self.layout.sidebar_split_drag.is_some()
            || !self.focus_ctl.window_active
            || self.active_overlay.is_some()
            || !self.tab_is_visible(host, tab_id)
        {
            return;
        }
        let (_, width, height) = self.scale.font_grid;
        let finding = self.find.as_ref().is_some_and(|find| find.target.host == host && find.target.tab == tab_id);
        let Some(target) = self.mouse_target(host, tab_id) else {
            return;
        };
        let Some(tab) = self.find_tab_mut(host, tab_id) else {
            return;
        };
        let (Some(vt), Some(bounds)) = (tab.vt.as_mut(), tab.surface.bounds.get()) else {
            return;
        };
        let viewport = tab.surface.viewport(vt, height);
        let local_alt = target.mode == ControlMode::Readonly && viewport.max_local > 0;
        let route = if finding { WheelRoute::Local } else {
            wheel_route(target.can_report, vt, event.modifiers.shift, local_alt)
        };
        tab.surface.scroll.set_route(route);
        cx.stop_propagation();
        if matches!(route, WheelRoute::Ignore) {
            tab.surface.scroll.reset();
            return;
        }
        let rows = tab
            .surface
            .scroll
            .rows(f32::from(event.delta.pixel_delta(px(height)).y), height);
        if rows == 0 {
            return;
        }
        if matches!(route, WheelRoute::Local) {
            if viewport.scroll(vt, &mut tab.surface.local_scroll_from_bottom, rows) {
                notify(cx, "scroll");
            }
        } else if let Some(channel) = target.channel {
            let bytes = encode_wheel(
                vt,
                route,
                rows,
                bounds,
                event.position,
                (width, height),
                event.modifiers,
            );
            if !bytes.is_empty() {
                self.send_terminal_bytes(host, channel, &bytes);
            }
        }
    }

    fn send_terminal_bytes(&self, host: &str, channel: u32, bytes: &[u8]) -> bool {
        let Some((target_host, tab)) = self.active_terminal_target() else { return false };
        if target_host != host || tab.channel != Some(channel) || !self.terminal_has_keyboard()
            || !self.terminal_channel_allowed(host, tab) { return false; }
        #[cfg(test)]
        if let Some(sink) = &self.test_input_sink {
            sink(host, channel, bytes);
            return true;
        }
        if let Some(connection) = self.plugin_overlay_connection(host, channel) {
            self.plugin_terminal_input_allowed()
                && self.bridge.plugin_call(host, connection, PluginCall::Input(channel, bytes.to_vec())).is_some()
        } else {
            self.bridge.send_input(host, tab.control.conn_id, channel, bytes)
        }
    }

    fn send_terminal_text(
        &mut self,
        target: &InputTarget,
        bytes: &[u8],
        cx: &mut Context<Self>,
    ) -> bool {
        let (host, tab_id, run, channel) = target;
        if self.control_target() != Some((host, tab_id, *run, *channel)) { return false; }
        if self.find.is_some() || bytes.is_empty() || !self.send_terminal_bytes(host, *channel, bytes) {
            return false;
        }
        if let Some(tab) = self.find_tab_mut(host, tab_id) {
            tab.surface.scroll.reset();
            if tab.vt.as_mut().is_some_and(|vt| {
                terminal_interaction::return_to_bottom(
                    vt,
                    &mut tab.surface.local_scroll_from_bottom,
                )
            }) {
                notify(cx, "terminal_input");
            }
        }
        true
    }

    fn paste_target(&self, window: &Window) -> Option<InputTarget> {
        self.peek
            .is_none()
            .then(|| self.input_target(window))
            .flatten()
    }

    fn paste_is_bracketed(&self, target: Option<&InputTarget>) -> bool {
        target
            .and_then(|(host, tab_id, ..)| self.terminal_tab(host, tab_id))
            .and_then(|tab| tab.vt.as_ref())
            .is_some_and(Vt::bracketed_paste)
    }

    fn send_paste(&mut self, target: &InputTarget, bytes: &[u8], cx: &mut Context<Self>) {
        if !bytes.is_empty() && !self.send_terminal_text(target, bytes, cx) {
            self.notice = Some("Failed to paste into terminal.".into());
            cx.notify();
        }
    }

    fn confirm_paste(&mut self, accept: bool, window: &Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_paste.take() else {
            return;
        };
        if accept {
            let target = self.paste_target(window);
            let bracketed = self.paste_is_bracketed(target.as_ref());
            if let Some(bytes) = pending.into_bytes(target.as_ref(), bracketed)
                && let Some(target) = target
            {
                self.send_paste(&target, &bytes, cx);
            }
        }
        cx.notify();
    }

    fn render_pending_paste(&self, cx: &mut Context<Self>) -> Option<Div> {
        let pending = self.pending_paste.as_ref()?;
        Some(
            div()
                .debug_selector(|| "paste-confirmation".into())
                .absolute()
                .left_0()
                .right_0()
                .top_0()
                .occlude()
                .flex()
                .items_center()
                .gap_2()
                .px_1()
                .py_0p5()
                .bg(rgb(0x2d2415))
                .child(div().flex_1().child(format!(
                    "Paste multiple lines? {} lines · {} bytes",
                    pending.line_count, pending.byte_len
                )))
                .child(crate::widgets::action_button(
                    cx,
                    "confirm-paste",
                    "Paste (Enter)",
                    |this, window, cx| this.confirm_paste(true, window, cx),
                ))
                .child(crate::widgets::action_button(
                    cx,
                    "cancel-paste",
                    "Cancel (Esc)",
                    |this, window, cx| this.confirm_paste(false, window, cx),
                )),
        )
    }

    fn terminal_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_some() {
            cx.stop_propagation();
            return;
        }
        let key = &event.keystroke;
        let was_pending = self.pending_paste.is_some();
        if self.sync_terminal_interaction(Some(window), cx) {
            cx.notify();
        }
        if key.key == "enter" {
            if event.is_held && self.swallow_paste_enter_repeat {
                cx.stop_propagation();
                return;
            }
            self.swallow_paste_enter_repeat = false;
        }
        let m = key.modifiers;
        if was_pending && !m.control && !m.platform && !m.shift && !m.alt && !m.function {
            match key.key.as_str() {
                "enter" | "escape" => {
                    if !event.is_held {
                        self.swallow_paste_enter_repeat = key.key == "enter";
                        self.confirm_paste(key.key == "enter", window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.terminal_shortcut(key, window, cx) {
            cx.stop_propagation();
            return;
        }
        if self.pending_attachment.is_some() {
            cx.stop_propagation();
            window.prevent_default();
            return;
        }
        if self.pending_paste.is_some() {
            if m.control && !m.shift && !m.alt && !m.platform && key.key == "c" {
                self.confirm_paste(false, window, cx);
            } else {
                cx.stop_propagation();
                return;
            }
        }
        let Some(target) = self.input_target(window) else {
            self.input_owner_repeat.insert(key.key.clone());
            return;
        };
        let mac = cfg!(target_os = "macos");
        // Leave navigation chords to the platform while composing text.
        if m.platform
            || (agent_nav_action(&key.key, m, mac).is_some()
                || room_nav_action(&key.key, m, mac).is_some())
                && self
                    .terminal_input
                    .as_ref()
                    .is_some_and(|input| !input.read(cx).marked.is_empty())
        {
            return;
        }
        if !m.control
            && !m.alt
            && key
                .key_char
                .as_ref()
                .is_some_and(|s| !s.chars().any(char::is_control))
        {
            // The platform input handler owns committed text and IME composition.
            return;
        }
        if let Some(bytes) = self
            .find_tab_mut(&target.0, &target.1)
            .and_then(|tab| tab.vt.as_mut())
            .and_then(|vt| vt.key(&key.key, m.shift, m.control, m.alt))
        {
            self.send_terminal_text(&target, &bytes, cx);
        }
        cx.stop_propagation();
    }

    fn request_terminal_paste(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        read: impl FnOnce(&mut Context<Self>) -> Option<String>,
    ) {
        use terminal_interaction::{Paste, prepare_paste};
        if self.pending_paste.take().is_some() {
            cx.notify();
        }
        let Some(target) = self.paste_target(window) else {
            return;
        };
        let Some(vt) = self
            .terminal_tab(&target.0, &target.1)
            .and_then(|tab| tab.vt.as_ref())
        else {
            return;
        };
        match prepare_paste(Some(target.clone()), vt, || read(cx)) {
            Ok(Some(Paste::Ready(bytes))) => self.send_paste(&target, &bytes, cx),
            Ok(Some(Paste::Confirm(pending))) => {
                self.pending_paste = Some(pending);
                self.terminal_input = None;
                cx.notify();
            }
            Ok(None) => {}
            Err(error) => {
                self.notice = Some(
                    match error {
                        vt::terminal::PasteError::TooLarge => "The paste limit is 64 KiB.",
                        _ => "This paste is unsafe or cannot be processed.",
                    }
                    .into(),
                );
                cx.notify();
            }
        }
    }

    fn terminal_shortcut(
        &mut self,
        key: &Keystroke,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use terminal_interaction::copy_selection;
        if !self.terminal_has_keyboard() || !self.focus.is_focused(window) {
            return false;
        }
        let Some(shortcut) = TerminalShortcut::from_keystroke(key, cfg!(target_os = "macos"))
        else {
            return false;
        };
        match shortcut {
            TerminalShortcut::Copy => {
                if let Some(vt) = self
                    .active_terminal_target()
                    .and_then(|(_, tab)| tab.vt.as_ref())
                {
                    copy_selection(vt, |text| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text))
                    });
                }
            }
            TerminalShortcut::Paste => {
                let read = platform_clipboard::read;
                #[cfg(test)]
                let read = self.test_paste_reader.unwrap_or(read);
                self.paste_clipboard(window, cx, read);
            }
            _ => {
                let Some((host, tab)) = self.active_terminal_target() else {
                    return false;
                };
                let (host, tab) = (host.to_owned(), tab.id.clone());
                let cell_h = self.scale.font_grid.2;
                let Some(tab) = self.find_tab_mut(&host, &tab) else {
                    return false;
                };
                let Some(vt) = &mut tab.vt else {
                    return false;
                };
                let viewport = tab.surface.viewport(vt, cell_h);
                if vt.alt_screen() && (tab.mode != ControlMode::Readonly || viewport.max_local == 0) {
                    return false;
                }
                if viewport.scroll_shortcut(vt, &mut tab.surface.local_scroll_from_bottom, shortcut)
                {
                    notify(cx, "scroll");
                }
            }
        }
        true
    }
}

fn pane_box(rect: PaneRect) -> Div {
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
}

impl Desktop {
    fn viewport_layout(
        &self,
        viewport: gpui::Size<gpui::Pixels>,
        peek_host: Option<&str>,
        show_update_banner: bool,
    ) -> (PaneRect, (u16, u16), bool) {
        let viewport_width = f32::from(viewport.width);
        let (sidebar, divider) = self.sidebar_layout(viewport_width);
        let peeking = peek_host.is_some();
        let scale = self.scale.current;
        let mut top = 0.;
        // GPUI 0.2.2 snaps the tab bar's layout bounds to whole pixels.
        if self.show_tab_controls_for(peeking) || self.zoom_badge_pct().is_some() {
            top += scale.px(TAB_BAR_HEIGHT_REM * BASE_REM_PX);
        }
        if peeking {
            top += scale.px(PEEK_BANNER_HEIGHT);
        }
        if self.old_host_banner_machine(peek_host).is_some() {
            top += scale.px(RESET_BANNER_HEIGHT);
        }
        if self.reset_banner_machine(peeking).is_some() {
            top += scale.px(RESET_BANNER_HEIGHT);
        }
        if show_update_banner {
            top += scale.px(UPDATE_BANNER_HEIGHT);
        }
        let canvas = PaneRect {
            x: sidebar + divider,
            y: top,
            w: (viewport_width - sidebar - divider).max(0.),
            h: (f32::from(viewport.height) - top).max(0.),
        };
        let (_, width, height) = self.scale.font_grid;
        (canvas, scaled_pane_grid(canvas, width, height, scale), canvas.w > 0. && canvas.h > 0.)
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.observe_plugin_view();
        let live_catalog = self.is_active_connected();
        if live_catalog {
            self.maybe_auto_link(window);
        }
        let recovery = live_catalog.then(|| self.recovery_view(window, cx)).flatten();
        let link_offer = live_catalog.then(|| self.recovery_link_offer(window, cx)).flatten();
        perf(|p| p.desktop_renders += 1);
        self.sync_worktree_context();
        if !cx.has_active_drag() {
            self.layout.tab_drag = None; // GPUI clears drags when mouse-up misses the drop handler.
        } else if self.layout.tab_drag.as_ref().is_some_and(|drag| !self.tab_drag_is_current(drag)) {
            self.cancel_tab_drag(window, cx);
        }
        self.sync_worktree_inventory();
        self.sync_terminal_interaction(Some(window), cx);
        self.spinner_slots.borrow_mut().clear();
        self.sync_spinner(cx);
        self.sync_agent_age(cx);
        if let Some(scale) = self.scale.pending_ui_scale.take() {
            self.apply_ui_scale(scale, window, cx);
        }
        let viewport = window.viewport_size();
        let viewport_width = f32::from(viewport.width);
        let scale = self.scale.current;
        let (sidebar, divider) = self.sidebar_layout(viewport_width);
        let split_bounds = self.layout.sidebar_split_bounds.clone();
        let divider_bounds = self.layout.sidebar_divider_bounds.clone();
        let measured_divider = divider_bounds.clone();
        let stored_ratio = self.layout.sidebar_split_ratio;
        let min_pane_px = scale.px(SIDEBAR_PANE_MIN_HEIGHT);
        let rendered_ratio = effective_sidebar_split_ratio(
            stored_ratio,
            usable_sidebar_split_height(split_bounds.get(), divider_bounds.get()),
            min_pane_px,
        );
        let splitting = self.layout.sidebar_split_drag.is_some();
        let tab_bar_height = scale.lookup(&const {
            ui_scale::zoom_table(TAB_BAR_HEIGHT_REM * BASE_REM_PX, false, 0.)
        });
        let reset_banner_height = scale.px(RESET_BANNER_HEIGHT);
        let protocol_card = self.active_machine().and_then(BlockedCard::for_machine);
        let update_banner = self.update_banner_view(cx);
        let install_refusal = self.machine(self.peek.as_ref().map_or(self.active_host_id.as_str(), |peek| peek.host.as_str()))
            .and_then(|m| m.install_refusal.clone());
        let blocked_msg = self.active_machine().and_then(|m| match &m.conn_state {
            ConnectionState::HostKeyMismatch(msg) => Some(format!(
                "Security warning: Connection blocked because the remote host key does not match.\n{msg}"
            )),
            ConnectionState::AuthRequired(msg) => Some(format!("SSH authentication is required.\n{msg}")),
            ConnectionState::ProtocolIncompatible { .. } => protocol_card
                .as_ref()
                .map(|BlockedCard::ProtocolIncompatible { title, .. }| title.clone()),
            ConnectionState::HostNotInstalled(msg) => {
                Some(if let Some(refusal) = &m.install_refusal {
                    refusal.clone()
                } else if msg.trim() == "DDG_HOST_NOT_INSTALLED" {
                    REMOTE_INSTALL_MISSING.to_owned()
                } else {
                    format!(
                        "{REMOTE_INSTALL_MISSING}\n{}",
                        sanitize_display_text(msg, 1024)
                    )
                })
            }
            _ => None,
        });
        let install_target = self
            .active_machine()
            .filter(|m| {
                m.install_refusal.is_none()
                    && matches!(m.conn_state, ConnectionState::HostNotInstalled(_))
                    && matches!(
                        m.profile.transport,
                        HostTransport::Ssh { .. } | HostTransport::ContainerSsh { .. }
                    )
            })
            .map(|m| {
                (
                    m.profile.id.clone(),
                    m.installing_progress.clone(),
                    m.update_confirm,
                )
            });

        let peek_banner = self.peek_banner(cx);
        let old_host_banner = self.old_host_banner(cx);
        let peeking = peek_banner.is_some();
        let show_tabs = self.show_tab_controls();
        if matches!(&self.active_overlay, Some(ActiveOverlay::TabAddMenu(menu)) if !self.tab_add_context_is_current(menu)) {
            self.close_tab_add_menu(window);
        }
        if !show_tabs {
            self.tab_add_anchor.set(None);
        }
        let room_pane_live = !peeking && blocked_msg.is_none() && self.is_active_connected();
        let show_closing = room_pane_live && self.is_closing_last_room();
        let show_empty = room_pane_live && !show_tabs && !show_closing;
        let offline_message = (!peeking && blocked_msg.is_none()).then(|| {
            let m = self.active_machine().filter(|m| !m.has_live_catalog())?;
            let label = sanitize_display_text(&m.profile.label, DISPLAY_TEXT_LIMIT);
            Some(match m.conn_state {
                ConnectionState::Connected { .. } => format!("Syncing rooms from {label}…"),
                ConnectionState::Connecting => format!("Connecting to {label}…"),
                ConnectionState::Reconnecting { .. } => format!("Reconnecting to {label}…"),
                _ => format!("{label} is offline."),
            })
        }).flatten();

        let reset_banner = self
            .reset_banner_machine(peeking)
            .and_then(|machine| {
                let notice = machine.reset_notice.as_ref()?;
                let host_id = machine.profile.id.clone();
                let notice_id = notice.notice_id.clone();
                Some(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .h(px(reset_banner_height))
                        .overflow_hidden()
                        .px_1p5()
                        .bg(rgb(0x222832))
                        .text_color(rgb(0xdbe5f6))
                        .text_xs()
                        .child(div().flex_1().min_w_0().truncate().child(format!(
                            "Backed up the existing v1 catalog ({})",
                            reset_backup_label(notice)
                        )))
                        .child(
                            icon_box(px(scale.px(17.)))
                                .id(stable_elem_id("dismiss-reset", &[&host_id, &notice_id]))
                                .group(ICON_HOVER_GROUP)
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x394354)))
                                .child(hover_icon(Icon::X, scale.px(10.), 0xdbe5f6))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(machine) = this.machine_mut(&host_id) {
                                        machine.dismiss_reset_notice(&notice_id);
                                    }
                                    cx.notify();
                                })),
                        ),
                )
            });
        let zoom_badge_pct = self.zoom_badge_pct();
        let show_tab_bar = show_tabs || zoom_badge_pct.is_some();
        (self.layout.canvas, self.layout.viewport_grid, self.layout.viewport_measured) = self.viewport_layout(
            viewport,
            self.peek.as_ref().map(|p| p.host.as_str()),
            update_banner.is_some(),
        );
        let tab_bar = show_tab_bar.then(|| {
            let controls = if show_tabs {
                self.render_tab_controls(cx)
            } else {
                None
            };
            let show_add = controls.is_some();
            let external_input = self
                .external_input_indicator
                .as_ref()
                .filter(|_| show_tabs)
                .and_then(|badge| badge.label_at(Instant::now(), self.active_tab_key()));
            div()
                .debug_selector(|| "tab-bar".into())
                .flex()
                .flex_none()
                .items_center()
                .gap(px(scale.px(2.)))
                .h(px(tab_bar_height))
                .children(controls)
                .when_some(external_input, |bar, label| {
                    bar.child(
                        div()
                            .debug_selector(|| "tab-bar-external-input".into())
                            .flex_initial()
                            .min_w_0()
                            .max_w(px(scale.px(136.)))
                            .px(px(scale.px(2.)))
                            .py_0p5()
                            .truncate()
                            .rounded_sm()
                            .bg(rgb(0x28332b))
                            .text_color(rgb(0xc5e6cb))
                            .text_xs()
                            .child(label.to_owned()),
                    )
                })
                .when_some(zoom_badge_pct, |bar, pct| {
                    bar.child(
                        div()
                            .id("global-ui-zoom-reset")
                            .debug_selector(|| "global-ui-zoom-reset".into())
                            .when(!show_add, |el| el.ml_auto().mr_1())
                            .px_1()
                            .py_0p5()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(rgb(0xbcbcbc))
                            .rounded_sm()
                            .hover(|s| s.bg(rgb(0x373737)).text_color(rgb(0xf2f2f2)))
                            .cursor_pointer()
                            .child(format!("{pct}%"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.apply_zoom_action(ZoomAction::Reset, window, cx);
                            })),
                    )
                })
                .when(show_add, |bar| bar.child(self.tab_add_button(cx).mr_1()))
        });
        let empty_scope = show_tabs && self.room().is_some_and(|room| room.focused_tab_id().is_none());
        let terminal = (peeking || room_pane_live && !show_empty && !show_closing && !empty_scope)
            .then(|| self.render_terminal_panes(window, cx));

        div()
            .size_full()
            .relative()
            .flex()
            .bg(rgb(0x191919))
            .text_color(rgb(0xf2f2f2))
            .text_sm()
            .track_focus(&self.focus)
            .when(self.layout.sidebar_split_drag.is_some(), |el| el.cursor_row_resize())
            .capture_key_down(cx.listener(Self::attachment_keys))
            .on_key_down(cx.listener(Self::key))
            .on_drag_move::<ExternalPaths>(cx.listener(|this, _, _, _| {
                this.supersede_file_drops();
            }))
            .capture_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                this.attachment_confirmation_keys.up(&event.keystroke.key);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                this.input_owner_repeat.remove(&event.keystroke.key);
            }))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    if this.layout.pane_drag.is_some() {
                        if this.move_pane_divider(event.position) {
                            notify(cx, "pane_drag");
                        }
                    } else if this.layout.sidebar_split_drag.is_some() {
                        if this.move_sidebar_split_divider(event.position) {
                            notify(cx, "sidebar_split_drag");
                        }
                    } else if layout::move_sidebar_divider(this, f32::from(event.position.x), viewport_width, sidebar) {
                        notify(cx, "sidebar_drag");
                    }
                } else {
                    this.layout.sidebar_drag = None;
                    let split_ended = this.finish_sidebar_split_drag();
                    if this.finish_pane_drag() || split_ended {
                        cx.notify();
                    }
                }
            }))
            .capture_any_mouse_up(cx.listener(Self::end_resize_drag))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                // The strip’s drop runs first in bubble order.
                if this.layout.tab_drag.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_resize_drag))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::end_resize_drag))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::end_resize_drag))
            .child(
                div()
                    .debug_selector(|| "sidebar".into())
                    .flex_none()
                    .w(px(sidebar))
                    .min_w_0()
                    .overflow_hidden()
                    .when(sidebar >= scale.px(20.), |el| el.p_1p5())
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(scale.px(9.)))
                            .flex_none()
                            .child(
                                img(self.icon.clone())
                                    .size(px(scale.px(14.)))
                                    .rounded(px(scale.px(3.))),
                            )
                            .child("Ddg"),
                    )
                    .child(
                        div()
                            .debug_selector(|| "sidebar-split".into())
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(self.room_sidebar(sidebar, rendered_ratio, cx))
                            .child(
                                div()
                                    .id("sidebar-pane-divider-handle")
                                    .debug_selector(|| "sidebar-pane-divider-handle".into())
                                    .group("sidebar-pane-divider")
                                    .relative()
                                    .flex_none()
                                    .w_full()
                                    .py_1p5()
                                    .flex()
                                    .items_center()
                                    .cursor_row_resize()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                            this.begin_sidebar_split_drag(event.position);
                                            cx.stop_propagation();
                                            if this.layout.sidebar_split_drag.is_some() {
                                                notify(cx, "sidebar_split_drag");
                                            }
                                        }),
                                    )
                                    .child(
                                        div()
                                            .debug_selector(|| "sidebar-pane-divider".into())
                                            .w_full()
                                            .h(px(1.))
                                            .bg(rgb(if splitting { 0x5c8aff } else { 0x2b2b2b }))
                                            .group_hover("sidebar-pane-divider", |s| s.bg(rgb(0x5c8aff))),
                                    )
                                    .child(
                                        canvas(
                                            move |bounds, _, _| divider_bounds.set(Some(bounds)),
                                            |_, _, _, _| {},
                                        )
                                        .absolute()
                                        .inset_0(),
                                    ),
                            )
                            .child(self.agent_sidebar(sidebar, 1. - rendered_ratio, cx))
                            .child(
                                canvas(
                                    move |bounds, window, cx| {
                                        split_bounds.set(Some(bounds));
                                        let usable = usable_sidebar_split_height(
                                            Some(bounds),
                                            measured_divider.get(),
                                        );
                                        let next_effective = effective_sidebar_split_ratio(
                                            stored_ratio, usable, min_pane_px,
                                        );
                                        if (next_effective - rendered_ratio).abs() > 1e-4 {
                                            window.defer(cx, |window, _| window.refresh());
                                        }
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            ),
                    )
                    .when_some(install_refusal, |el, msg| {
                        el.child(div().flex_none().text_xs().text_color(rgb(0xe5c07b)).child(msg))
                    })
                    .when_some(self.notice.clone(), |el, msg| {
                        el.child(
                            div()
                                .debug_selector(|| "sidebar-notice".into())
                                .flex_none()
                                .text_xs()
                                .text_color(rgb(0xe5c07b))
                                .child(msg),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .pt_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .border_t_1()
                            .border_color(rgb(0x2b2b2b))
                            .child(
                                div()
                                    .id("add-machine-btn")
                                    .debug_selector(|| "add-machine-btn".into())
                                    .group(ICON_HOVER_GROUP)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_1()
                                    .py_0p5()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_color(rgb(0x9a9a9a))
                                    .hover(|s| s.bg(rgb(0x262626)).text_color(rgb(0xffffff)))
                                    .child(hover_icon(Icon::Server, scale.px(12.), 0x9a9a9a))
                                    .child(if sidebar <= scale.px(SIDEBAR_COMPACT_MAX) {
                                        "+ Machine"
                                    } else {
                                        "Add Machine"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_add_machine(window);
                                        cx.notify();
                                    })),
                            )
                            .child(crate::widgets::action_button_with_style(
                                cx,
                                "settings-btn",
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(icon(Icon::Settings, scale.px(12.), rgb(0xdddddd)))
                                    .when(sidebar > scale.px(SIDEBAR_COMPACT_MAX), |d| d.child("Settings"))
                                    .children(self.update_status_dot("settings-button-update-dot")),
                                true,
                                |b| b.debug_selector(|| "settings-btn".into())
                                    .hover(|s| s.bg(rgb(0x394354)))
                                    .when(sidebar <= scale.px(SIDEBAR_COMPACT_MAX), |b| {
                                        b.tooltip(move |_, cx| cx.new(|_| AgentTooltip(
                                            if cfg!(target_os = "macos") { "Settings (⌘,)" } else { "Settings (Ctrl+Shift+,)" }.into(),
                                            scale.px(160.),
                                        )).into())
                                    }),
                                |this, window, cx| this.open_agent_settings(window, cx),
                            )),
                    ),
            )
            .child(
                div()
                    .w(px(divider))
                    .flex_none()
                    .bg(rgb(0x353535))
                    .cursor_col_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.cancel_terminal_mouse();
                            this.layout.sidebar_drag = Some(f32::from(event.position.x) - sidebar);
                        }),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .bg(rgb(0x111513))
                    .children(update_banner)
                    .children(tab_bar)
                    .children(reset_banner)
                    .children(old_host_banner)
                    .children(peek_banner)
                    .when_some(blocked_msg.filter(|_| !peeking), |pane, msg| {
                        pane.child(
                            div()
                                .flex_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .p_3()
                                .child(
                                    div()
                                        .max_w(px(scale.px(408.)))
                                        .p_2()
                                        .rounded_md()
                                        .border_1()
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .gap_2()
                                        .bg(rgb(if install_target.is_some() {
                                            0x2d2415
                                        } else {
                                            0x2c1a1c
                                        }))
                                        .border_color(rgb(if install_target.is_some() {
                                            0x6b5225
                                        } else {
                                            0xe06c75
                                        }))
                                        .text_color(rgb(if install_target.is_some() {
                                            0xe1d4b8
                                        } else {
                                            0xf5c2c7
                                        }))
                                        .child(div().child(msg))
                                        .when_some(
                                            protocol_card,
                                            |card,
                                             BlockedCard::ProtocolIncompatible {
                                                 action,
                                                 guide,
                                                 local_old,
                                                 ..
                                             }| {
                                                card.child(crate::widgets::action_button(
                                                    cx,
                                                    "protocol-update",
                                                    action,
                                                    move |this, window, cx| {
                                                        if this.open_update_modal(guide, window, cx) && local_old
                                                        {
                                                            this.check_updates(false);
                                                        }
                                                    },
                                                ))
                                            },
                                        )
                                        .when_some(install_target, |card, (id, progress, confirm)| {
                                            if let Some(progress) = progress {
                                                card.child(
                                                    div().flex().flex_col().gap_1().w_full()
                                                        .debug_selector(|| "missing-host-install-progress".into())
                                                        .child(div().text_xs().text_color(rgb(0xe5c07b)).child(progress.format_full()))
                                                        .when_some(progress.percent(), |stack, pct| {
                                                            stack.child(Self::render_determinate_progress_bar(pct, None, self.scale.current)
                                                                .debug_selector(|| "missing-host-install-bar".into()))
                                                        }),
                                                )
                                            } else {
                                                card.child(
                                                    Self::warning_action(
                                                        div().id("machine-install-btn").px_1p5().py_0p5().rounded_sm(),
                                                    )
                                                        .cursor_pointer()
                                                        .child(if confirm {
                                                            "Confirm Remote Installation"
                                                        } else {
                                                            REMOTE_INSTALL_ACTION
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.start_machine_install(&id, cx)
                                                            },
                                                        )),
                                                )
                                            }
                                        }),
                                ),
                        )
                    })
                    .when_some(offline_message, |pane, message| {
                        pane.child(div().debug_selector(|| "offline-machine-placeholder".into())
                            .flex_1().flex().items_center().justify_center().text_color(rgb(0xa0a0a0))
                            .child(message))
                    })
                    .when(show_closing, |pane| {
                        pane.child(
                            div()
                                .debug_selector(|| "closing-room-placeholder".into())
                                .flex_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(0xa0a0a0))
                                .child("Closing session..."),
                        )
                    })
                    .when(show_empty, |pane| {
                        pane.child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap_3()
                                .child(
                                    div()
                                        .debug_selector(|| "empty-room-placeholder".into())
                                        .text_color(rgb(0xa0a0a0))
                                        .child("No open rooms."),
                                )
                                .child(crate::widgets::action_button(
                                    cx,
                                    "empty-agent",
                                    "Start Default Agent",
                                    |this, _, _| this.launch_default(2),
                                ))
                                .child(
                                    div()
                                        .id("empty-new-room")
                                        .group(ICON_HOVER_GROUP)
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .hover(|s| s.bg(rgb(0x505050)))
                                        .cursor_pointer()
                                        .child(hover_icon(Icon::Plus, scale.px(11.), 0xf2f2f2))
                                        .child("New Room")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.new_room(window, cx);
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when(empty_scope, |pane| pane.child(self.empty_scope_view(cx)))
                    .children(terminal)
                    .children(self.notification_toasts(cx)),
            )
            .children(link_offer)
            .children(recovery)
            .children(self.worktree_modal_view(cx))
            .children(self.rename_modal(cx))
            .children(self.machine_modal_view(cx))
            .children(self.launcher_view(cx))
            .children(self.plugin_palette_view(cx))
            .children(self.settings_modal_view(cx))
            .children(self.tab_add_menu_view(window, cx).map(deferred))
    }
}

#[cfg(target_os = "macos")]
actions!(ddg, [Quit, CheckUpdates]);

fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("ddg-native {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if std::env::args().any(|arg| arg == "--check-vt") {
        Vt::new(80, 24).expect("initialize Ghostty");
        println!("libghostty-vt initialized");
        return;
    }
    let hosts_path = HostsConfig::default_path().ok();
    let hosts = hosts_path
        .as_deref()
        .map(HostsConfig::load_or_default)
        .unwrap_or_default();

    let assets = AppAssets::default();
    let app = Application::new().with_assets(assets.clone());
    app.run(move |cx: &mut App| {
        let _ = platform_ime::install();
        let (outcome, file_drop_events) = file_drop::install();
        if !matches!(outcome, DropInstallOutcome::Installed | DropInstallOutcome::UnsupportedPlatform) {
            eprintln!("ddg-native: macOS file drop bridge unavailable: {outcome:?}");
        }
        let _main_window = cx
            .open_window(Default::default(), move |window, cx| {
                window.set_window_title("Ddg");
                let desktop = cx.new(|cx| {
                    let mut this = Desktop::new(hosts_path, hosts, assets, window, cx);
                    this.start_platform_notifications(window, cx);
                    this.start_platform_file_drops(file_drop_events, window, cx);
                    update::start(&mut this);
                    let desktop = cx.weak_entity();
                    window.on_window_should_close(cx, move |_, cx| {
                        desktop
                            .update(cx, |this, cx| {
                                let hold = this.hold_update_quit() || this.hold_recovery_close(false);
                                if hold {
                                    cx.notify();
                                }
                                !hold
                            })
                            .unwrap_or(true)
                    });
                    let applying = this.update.controller.applying_guard.clone();
                    cx.on_app_quit(move |desktop, cx| {
                        let flushed = desktop.room_list_cache.flush();
                        let executor = cx.background_executor().clone();
                        if !desktop.update.controller.quitting_for_update_restart {
                            // GPUI only polls shutdown futures for 100 ms. Wait before returning one.
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while applying.load(std::sync::atomic::Ordering::Acquire)
                                && Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                        }
                        async move {
                            if let Some(flushed) = flushed {
                                executor.spawn(async move {
                                    let _ = flushed.recv_timeout(Duration::from_millis(90));
                                }).await;
                            }
                        }
                    })
                    .detach();
                    this
                });
                cx.new(|cx| DesktopWindow::new(desktop, cx))
            })
            .expect("open DDG window");
        #[cfg(target_os = "macos")]
        {
            let desktop = _main_window
                .entity(cx)
                .expect("desktop root")
                .read(cx)
                .desktop
                .downgrade();
            let quit_desktop = desktop.clone();
            cx.on_action(move |_: &Quit, cx| {
                if !quit_desktop
                    .update(cx, |this, cx| {
                        let hold = this.hold_update_quit() || this.hold_recovery_close(true);
                        if hold {
                            cx.notify();
                        }
                        hold
                    })
                    .unwrap_or(false)
                {
                    cx.quit();
                }
            });
            cx.on_action(move |_: &CheckUpdates, cx| {
                let _ = cx.update_window(_main_window.into(), |_, window, cx| {
                    let _ = desktop.update(cx, |this, cx| {
                        if this.open_update_modal(false, window, cx) {
                            this.check_updates(false);
                        }
                    });
                });
            });
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.set_menus(vec![Menu {
                name: "Ddg".into(),
                items: vec![
                    MenuItem::action("Check for Updates...", CheckUpdates),
                    MenuItem::separator(),
                    MenuItem::action("Quit Ddg", Quit),
                ],
            }]);
        }
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        Catalog, ConnectionState, ControlMode, ExternalInputIndicator, HostProfile, HostTransport,
        HostsConfig, HostsConfigChanges, InstallProgress, Instant, MachineView, Modifiers, PaneDrag,
        ResetNotice, RoomId, RoomKey, RoomKind, RoomView, RoomVisibility, TabAction,
        TabFrame, TabRecord, TabRuntimeState, TabStreamHandle, TabView, Vt,
        accept_tab_attach, reconcile_hosts_config,
        reset_backup_label, stable_elem_id, sync_machine_rooms, tab_action,
    };
    use ddg_agents_proto::frame::MAX_PENDING;
    use ddg_agents_proto::host::{ExecutorSpec, PaneNode, RoomLayout, RoomRecord, SplitAxis};
    use std::time::Duration;

    #[test]
    fn unadded_detected_presets_keeps_only_unadded_known_presets() {
        use super::{AgentsConfig, Desktop, find_agent_preset};

        let mut config = AgentsConfig::default();
        config
            .agents
            .push(find_agent_preset("pi").unwrap().to_profile());
        let found = ["pi".into(), "unknown".into(), "codex".into()];
        let ids: Vec<_> = Desktop::unadded_detected_presets(&found, &config)
            .map(|preset| preset.id)
            .collect();
        assert_eq!(ids, ["codex"]);
    }

    #[test]
    fn unadded_detected_presets_is_empty_when_all_detected_presets_are_added() {
        use super::{AgentsConfig, Desktop, find_agent_preset};

        let mut config = AgentsConfig::default();
        config
            .agents
            .push(find_agent_preset("pi").unwrap().to_profile());
        let found = ["pi".into()];
        assert!(
            Desktop::unadded_detected_presets(&found, &config)
                .next()
                .is_none()
        );
    }

    pub(crate) fn tab_rec(id: u32, running: bool) -> TabRecord {
        TabRecord {
            worktree_scope: None,
            id: format!("ses_{id:026}"),
            run_generation: 1,
            parent_session_id: None,
            parent_host_id: None,
            agent_profile: None,
            space_cwd: None,
            last_cwd: None,
            name: None,
            title: String::new(),
            executor: ExecutorSpec::DefaultShell,
            plugin_origin: None,
            resume: None,
            pty_id: running.then_some(id),
            runtime: if running {
                TabRuntimeState::Running {
                    pty_id: id,
                    pid: 1000 + id,
                }
            } else {
                TabRuntimeState::StoppedAfterReboot
            },
        }
    }

    #[test]
    fn aggregate_badge_entries_show_only_nonzero_counts_in_priority_order() {
        use super::{Desktop, TabActivity};
        use ddg_agents_proto::terminal::{AgentState, AgentStatus};

        let make_tab = |id, running, state: Option<AgentState>, seen_seq| {
            let mut tab = TabView::from_record(&tab_rec(id, running), (80, 24));
            tab.activity = Some(TabActivity {
                tab_id: tab.id.clone(),
                run_generation: tab.run_generation,
                agent_status: state.map(|state| AgentStatus {
                    state,
                    kind: None,
                    progress: None,
                    app: None,
                    title: None,
                    msg: None,
                    records: Vec::new(),
                    status_ms: 0,
                }),
                foreground: None,
                activity_seq: 1,
                seen_seq,
            });
            tab
        };

        let working = make_tab(1, true, Some(AgentState::Working), 1);
        assert_eq!(
            Desktop::aggregate_badge_entries([&working].into_iter()),
            vec![(0x92b6ff, "1".to_string())],
        );

        let ignored = [
            make_tab(2, true, Some(AgentState::Idle), 0),
            make_tab(3, true, Some(AgentState::Done), 1),
            make_tab(4, false, Some(AgentState::Working), 0),
            make_tab(5, true, None, 0),
            TabView::from_record(&tab_rec(6, true), (80, 24)),
        ];
        assert!(Desktop::aggregate_badge_entries(std::iter::empty()).is_empty());
        assert!(Desktop::aggregate_badge_entries(ignored.iter()).is_empty());

        let mixed: Vec<_> = (7..)
            .zip(
                [AgentState::Done; 3]
                    .into_iter()
                    .chain([AgentState::Working; 12])
                    .chain([AgentState::Error, AgentState::Blocked, AgentState::Blocked]),
            )
            .map(|(id, state)| make_tab(id, true, Some(state), 0))
            .collect();
        assert_eq!(
            Desktop::aggregate_badge_entries(mixed.iter().chain(&ignored)),
            vec![
                (0xf2ca80, "2".to_string()),
                (0xff9292, "1".to_string()),
                (0x92b6ff, "12".to_string()),
                (0x8ad3a6, "3".to_string()),
            ],
        );
    }

    pub(crate) fn room_rec(id: u32, tabs: Vec<TabRecord>) -> RoomRecord {
        RoomRecord {
            repo: None,
            id: format!("rm_{id:026}"),
            kind: RoomKind::Standard,
            visibility: RoomVisibility::Visible,
            name: None,
            auto_name: format!("룸 {id}"),
            tabs,
            layout: None,
            icon: None,
        }
    }

    #[test]
    fn pending_close_projection_keeps_stopped_survivor_and_authoritative_layout() {
        let mut record = split_room_rec();
        record.tabs[2] = tab_rec(3, false);
        let tabs = record.tabs.iter().map(|tab| TabView::from_record(tab, (80, 24))).collect();
        let mut room = RoomView::from_record(&record, tabs);
        room.tabs[0].closing = true;
        room.tabs[1].closing = true;
        assert!(!room.select_tab_by_id(&record.tabs[1].id));
        assert!(room.select_projected_group(0));
        assert_eq!(room.selected_group, 1);
        assert_eq!(room.focused_tab_id(), Some(record.tabs[2].id.as_str()));
        assert_eq!(room.visible_tab_ids(), [record.tabs[2].id.clone()]);
        assert!(!room.is_active_group_split());
        assert!(!room.select_projected_group(1));
        room.tabs[2].closing = true;
        assert!(!room.ensure_selectable_focus());
        assert!(room.visible_tab_ids().is_empty());
        assert!(room.projected_groups().is_empty());
        assert_eq!(room.layout, *record.layout.as_ref().unwrap());
        assert_eq!(room.layout, room.server_layout);
    }

    #[test]
    fn pending_close_rejects_late_attach_without_replacing_existing_channel() {
        let record = tab_rec(1, true);
        let mut tab = TabView::from_record(&record, (80, 24));
        tab.closing = true;
        tab.channel = Some(4);
        let handle = TabStreamHandle {
            tab_id: record.id,
            channel: 5,
            mode: ControlMode::Control,
            control_epoch: 1,
            cols: 80,
            rows: 24,
            run_generation: record.run_generation,
        };
        assert_eq!(accept_tab_attach(Some(&mut tab), &handle), Some(5));
        assert_eq!(tab.channel, Some(4));
        assert!(tab.vt.is_none());
        assert!(tab.closing);
    }

    pub(crate) mod headless {
        use super::super::{
            AppAssets, Desktop, HostBridge, HostsConfig, InstallProgress, RoomView, SettingsModal,
            SettingsTab, TabView, UiScale,
        };
        use super::split_room_rec;
        use gpui::{AppContext, Entity, TestAppContext, VisualTestContext, px, size};

        pub(crate) const LEFT: &str = "pane-ses_00000000000000000000000002";
        pub(crate) const RIGHT: &str = "pane-ses_00000000000000000000000003";
        pub(crate) const LEFT_BODY: &str = "terminal-body-ses_00000000000000000000000002";

        pub(crate) fn desktop(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext) {
            desktop_with_prefs(cx, Default::default())
        }

        pub(crate) fn desktop_with_prefs(
            cx: &mut TestAppContext,
            prefs: crate::UiPrefs,
        ) -> (Entity<Desktop>, &mut VisualTestContext) {
            let (root, cx) = cx.add_window_view(|window, cx| {
                let desktop = cx.new(|cx| {
                    let mut desktop = Desktop::from_state(
                        HostsConfig::default(),
                        AppAssets::default(),
                        (None, prefs),
                        (Default::default(), None),
                        HostBridge::new(&[]),
                        window,
                        cx,
                    );
                    let record = split_room_rec();
                    let mut room = RoomView::from_record(
                        &record,
                        record
                            .tabs
                            .iter()
                            .map(|tab| TabView::from_record(tab, (80, 24)))
                            .collect(),
                    );
                    room.select_tab_by_id(&record.tabs[1].id);
                    desktop.active_room_id = Some(room.id.clone());
                    desktop.machines[0].conn_state = crate::ConnectionState::Connected {
                        host_id: "local".into(), conn_id: 1, features: vec!["agent_activity_v1".into()],
                    };
                    desktop.machines[0].catalog_seq = Some(0);
                    desktop.machines[0].rooms.push(room);
                    desktop
                });
                super::super::DesktopWindow::new(desktop, cx)
            });
            (cx.update(|_, cx| root.read(cx).desktop.clone()), cx)
        }

        mod room_list_cache_tests {
            use super::desktop;
            use crate::{ActiveOverlay, BridgeEvent, BridgeMessage, Catalog, ConnectionState, Desktop, HostBridge, HostProfile, HostTransport, HostsConfig, MachineModal, MachineView, QueuedMessage, RoomKind, RoomVisibility, room_list_cache::RoomListCacheStore};
            use crate::tests::{room_rec, tab_rec};
            use gpui::{Context, Modifiers, TestAppContext};
            use std::{path::Path, time::Duration};

            const NS: &str = "isolated fixture";
            fn flush(cache: &RoomListCacheStore) {
                cache.flush().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
            }
            fn connected(host: &str, conn_id: u64) -> ConnectionState {
                ConnectionState::Connected { host_id: host.into(), conn_id, features: vec!["agent_activity_v1".into()] }
            }
            fn send(d: &mut Desktop, cx: &mut Context<Desktop>, host: &str, event: BridgeEvent) {
                d.handle_host_event(host, None, event, &mut HostBridge::new(&[]).take_inbox(), cx);
                cx.notify();
            }
            fn catalog(host: &str, ids: &[u32]) -> Catalog {
                let mut catalog = Catalog::empty(host);
                catalog.rooms = ids.iter().map(|&id| room_rec(id, vec![tab_rec(id, true)])).collect();
                catalog
            }
            fn remote() -> HostProfile {
                HostProfile { id: "remote".into(), label: "Remote".into(), expected_host_id: None,
                    transport: HostTransport::Local { sock_path: Some("/nonexistent/ddg-test.sock".into()) } }
            }
            fn on_disk(path: &Path, profiles: &[HostProfile], id: &str) -> Vec<String> {
                let (store, mut cache) = RoomListCacheStore::open(Some(path.to_owned()), NS.into(), profiles);
                flush(&store);
                cache.remove(id).map(|(_, rows)| rows.into_iter().map(|r| r.display_label).collect()).unwrap_or_default()
            }

            #[gpui::test]
            fn cold_warm_refresh_and_security_block_in_both_sidebar_layouts(cx: &mut TestAppContext) {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("native/room-list-cache.json");
                let local = HostProfile::local_default();
                let (seed, _) = RoomListCacheStore::open(Some(path.clone()), NS.into(), std::slice::from_ref(&local));
                let old = catalog("daemon-a", &[10, 9]);
                seed.upsert(&local, "daemon-a".into(), old.rooms.iter().map(|r|
                    crate::CachedRoomEntry::new(r.id.clone(), &r.auto_name)).collect());
                flush(&seed);
                let (view, cx) = desktop(cx);
                const ROW: &str = "cached-room-row:local:rm_00000000000000000000000010";
                const SECOND_ROW: &str = "cached-room-row:local:rm_00000000000000000000000009";
                cx.update(|_, app| view.update(app, |d, cx| {
                    d.machines = vec![MachineView::new(local.clone())];
                    d.active_room_id = None;
                    d.load_room_list_cache(Some(path.clone()), NS.into());
                    let m = &d.machines[0];
                    assert!(m.rooms.is_empty() && m.catalog_seq.is_none());
                    assert_eq!(m.cached_rooms.iter().map(|r| &r.room_id).collect::<Vec<_>>(), old.rooms.iter().map(|r| &r.id).collect::<Vec<_>>());
                    cx.notify();
                }));
                let frame = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| {
                    window.refresh();
                    window.draw(app).clear();
                });
                let check_list_only = |cx: &mut gpui::VisualTestContext| {
                    frame(cx);
                    let first = cx.debug_bounds(ROW).expect("first cached row");
                    assert!(first.top() < cx.debug_bounds(SECOND_ROW).unwrap().top());
                    assert!(cx.debug_bounds("cached-rooms-status:local").is_some());
                    assert!(cx.debug_bounds("offline-machine-placeholder").is_some());
                    cx.update(|_, app| {
                        let d = view.read(app);
                        assert!(!d.is_active_connected() && !d.show_tab_controls() && d.peek.is_none());
                    });
                    cx.simulate_click(first.center(), Modifiers::none());
                };
                check_list_only(cx);
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert_eq!(d.active_room_id, None);
                    d.machines.push(MachineView::new(remote()));
                    d.apply_catalog("local", 1, 99, old.clone(), cx);
                    assert!(d.machines[0].rooms.is_empty(), "connecting is not live");
                    cx.notify();
                }));
                cx.run_until_parked();
                check_list_only(cx);
                cx.update(|_, app| view.update(app, |d, cx| {
                    send(d, cx, "local", BridgeEvent::StateChanged(connected("daemon-a", 1)));
                    d.apply_catalog("local", 1, 99, old.clone(), cx);
                    send(d, cx, "remote", BridgeEvent::StateChanged(connected("daemon-b", 2)));
                    d.apply_catalog("remote", 2, 8, catalog("daemon-b", &[20]), cx);
                    assert!(d.show_tab_controls());
                    send(d, cx, "local", BridgeEvent::StateChanged(ConnectionState::Reconnecting { attempt: 1, reason: "fixture".into() }));
                    assert!(!d.show_tab_controls());
                }));
                cx.run_until_parked();
                check_list_only(cx);
                cx.update(|window, app| view.update(app, |d, cx| {
                    send(d, cx, "local", BridgeEvent::StateChanged(connected("daemon-a", 3)));
                    let mut inbox = HostBridge::new(&[]).take_inbox();
                    d.drain(QueuedMessage { message: BridgeMessage::Host("local".into(), Some(123),
                        BridgeEvent::CatalogUpdated { conn_id: 3, seq: 500, catalog: old.clone() }), queued_at: None }, &mut inbox, window, cx);
                    d.apply_catalog("local", 1, 100, old.clone(), cx);
                    d.apply_catalog("local", 3, 100, catalog("wrong", &[30]), cx);
                    assert!(!d.machines[0].has_live_catalog());
                    assert!(d.build_agent_rows().iter().all(|r| r.entry.host != "local"));
                    assert!(d.switch_room(crate::RoomNavDir::Next, window, cx));
                    assert_eq!(d.active_host_id, "remote");
                    assert!(d.show_tab_controls());
                    d.active_host_id = "local".into();
                    d.active_room_id = None;
                    cx.notify();
                }));
                cx.run_until_parked();
                check_list_only(cx);
                cx.update(|_, app| view.update(app, |d, cx| {
                    let mut fresh = catalog("daemon-a", &[9, 11]);
                    fresh.rooms[0].name = Some("Renamed".into());
                    send(d, cx, "local", BridgeEvent::CatalogSubscribed { conn_id: 3, seq: 1, catalog: fresh, reset_notice: None, activities: vec![] });
                    d.apply_catalog("local", 3, 1, old.clone(), cx);
                    assert_eq!(d.machines[0].catalog_seq, Some(1));
                    flush(&d.room_list_cache);
                    let profiles = [local.clone(), remote()];
                    assert_eq!(on_disk(&path, &profiles, "local"), ["Renamed", "룸 11"]);
                    let mut hidden = catalog("daemon-a", &[30, 31]);
                    hidden.rooms[0].visibility = RoomVisibility::Hidden;
                    hidden.rooms[1].kind = RoomKind::Background;
                    d.apply_catalog("local", 3, 2, hidden, cx);
                    flush(&d.room_list_cache);
                    assert!(d.machines[0].cached_rooms.is_empty());
                    assert!(on_disk(&path, &profiles, "local").is_empty());
                    d.apply_catalog("local", 3, 3, old.clone(), cx);
                    for state in [ConnectionState::AuthRequired("auth".into()), ConnectionState::HostNotInstalled("missing".into()),
                        ConnectionState::ProtocolIncompatible { remote_version: None, local_protocol: 2, remote_protocol: 1, message: "protocol".into() }] {
                        send(d, cx, "local", BridgeEvent::StateChanged(state));
                        assert!(!d.machines[0].show_cached_room_list());
                        assert_eq!(d.machines[0].cached_rooms.len(), 2);
                    }
                    send(d, cx, "local", BridgeEvent::StateChanged(ConnectionState::HostKeyMismatch("blocked".into())));
                    assert!(d.machines[0].cached_rooms.is_empty() && d.machines[0].rooms.is_empty());
                    flush(&d.room_list_cache);
                    assert!(on_disk(&path, &profiles, "local").is_empty());
                }));
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert!(d.sidebar_rooms(&d.machines[0], true, false, cx).is_empty());
                    d.machines.truncate(1);
                    assert!(d.sidebar_rooms(&d.machines[0], false, false, cx).is_empty());
                }));
            }

            #[gpui::test]
            fn confirmed_room_rename_refreshes_projection_before_catalog(cx: &mut TestAppContext) {
                use crate::host_bridge::{RoomRpcReply, RoomRpcTarget, TestRoomIcons};
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("cache.json");
                let (view, cx) = desktop(cx);
                cx.update(|_, app| view.update(app, |d, cx| {
                    let local = d.machines[0].profile.clone();
                    d.load_room_list_cache(Some(path.clone()), NS.into());
                    let mut original = catalog("local", &[1]);
                    d.apply_catalog("local", 1, 1, original.clone(), cx);
                    let connection = TestRoomIcons::connection("local", 0, false);
                    let mut icons = TestRoomIcons::default();
                    icons.connections.insert("local".into(), connection.clone());
                    d.bridge.test_room_icons = Some(icons);
                    flush(&d.room_list_cache);
                    assert_eq!(on_disk(&path, std::slice::from_ref(&local), "local"), ["룸 1"]);
                    let mut record = original.rooms.remove(0);
                    record.name = Some("Confirmed rename".into());
                    d.apply_room_rpc(RoomRpcTarget { profile: "local".into(), connection }, RoomRpcReply::Update {
                        room_id: record.id.clone(), instance_id: 1, req_id: 1,
                        result: Ok(Box::new((record, Some(2)))), uploaded: None, base_seq: Some(1),
                    }, cx);
                    assert_eq!(d.machines[0].catalog_seq, Some(1));
                    flush(&d.room_list_cache);
                    assert_eq!(on_disk(&path, &[local], "local"), ["Confirmed rename"]);
                }));
            }

            #[gpui::test]
            fn reload_retarget_delete_and_new_host_do_not_resurrect_rows(cx: &mut TestAppContext) {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("cache.json");
                let (view, cx) = desktop(cx);
                cx.update(|window, app| view.update(app, |d, cx| {
                    d.hosts_path = Some(temp.path().join("hosts.json"));
                    let mut r = remote();
                    r.transport = HostTransport::Ssh { target: "test.invalid".into(), port: None, known_hosts_file: None, identity_file: None };
                    let local = d.machines[0].profile.clone();
                    d.machines.push(MachineView::new(r.clone()));
                    d.load_room_list_cache(Some(path.clone()), NS.into());
                    let seed = |d: &mut Desktop, cx: &mut Context<Desktop>, id| {
                        send(d, cx, "remote", BridgeEvent::StateChanged(connected("daemon-r", id)));
                        d.apply_catalog("remote", id, 1, catalog("daemon-r", &[22]), cx);
                    };
                    let cfg = |hosts| HostsConfig { hosts, ..HostsConfig::default() };
                    seed(d, cx, 2);
                    let mut edit = MachineModal::from_profile(&r);
                    edit.label = "Modal renamed".into();
                    d.active_overlay = Some(ActiveOverlay::MachineModal(Box::new(edit)));
                    d.save_machine_modal(cx);
                    assert_eq!(d.machine("remote").unwrap().cached_rooms.len(), 1);
                    r.label = "Reload renamed".into();
                    d.apply_hosts_config(cfg(vec![r.clone(), local.clone()]), cx);
                    assert_eq!(d.machines[0].cached_rooms.len(), 1);
                    flush(&d.room_list_cache);
                    assert_eq!(on_disk(&path, &[local.clone(), r.clone()], "remote"), ["룸 22"]);
                    send(d, cx, "remote", BridgeEvent::StateChanged(connected("replacement", 3)));
                    assert!(d.machines[0].cached_rooms.is_empty());
                    flush(&d.room_list_cache);
                    assert!(on_disk(&path, &[local.clone(), r.clone()], "remote").is_empty());
                    seed(d, cx, 4);
                    r.expected_host_id = Some("daemon-r".into());
                    d.apply_hosts_config(cfg(vec![local.clone(), r.clone()]), cx);
                    assert!(d.machine("remote").unwrap().cached_rooms.is_empty());
                    seed(d, cx, 5);
                    d.open_edit_machine("remote", window);
                    d.remove_editing_machine(cx);
                    assert!(d.machine("remote").is_none());
                    flush(&d.room_list_cache);
                    assert!(on_disk(&path, &[local.clone(), r.clone()], "remote").is_empty());
                    d.apply_hosts_config(cfg(vec![local.clone(), r.clone()]), cx);
                    assert!(d.machine("remote").unwrap().cached_rooms.is_empty());
                    seed(d, cx, 6);
                    d.apply_hosts_config(cfg(vec![local.clone()]), cx);
                    flush(&d.room_list_cache);
                    assert!(on_disk(&path, &[local, r], "remote").is_empty());
                }));
            }
        }

        pub(crate) mod cascade_close {
            use super::desktop;
            use crate::tests::{room_rec, tab_rec};
            use crate::{
                BridgeEvent, BridgeInbox, BridgeMessage, CascadeSkipReason, Catalog, ChildCloseStatus,
                CloseTargetRef, ConnectionState, Desktop, HostBridge,
                QueuedMessage, RoomKind, RoomVisibility, TabRecord, TabRuntimeState, TestTabRequest,
            };
            use crate::host_bridge::{TabCloseCascadeError, TabCloseCascadeOutcome};
            use ddg_agents_proto::host::{CascadeCloseOutcome, TabCloseCascadeResult};
            use ddg_agents_proto::plugin::{PluginTabOrigin, PluginTuiMode};
            use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

            pub(crate) const HIDDEN: &str = "rm_bg_local";

            fn frame(cx: &mut VisualTestContext) {
                cx.update(|window, app| {
                    window.refresh();
                    window.draw(app).clear();
                });
            }

            fn click(cx: &mut VisualTestContext, id: &'static str) {
                frame(cx);
                let point = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}")).center();
                cx.simulate_click(point, Modifiers::none());
                cx.run_until_parked();
            }

            pub(crate) fn inject(view: &Entity<Desktop>, cx: &mut VisualTestContext, inbox: &mut BridgeInbox, event: BridgeEvent) {
                cx.update(|window, app| view.update(app, |d, cx| {
                    d.drain(QueuedMessage {
                        message: BridgeMessage::Host("local".into(), None, event),
                        queued_at: None,
                    }, inbox, window, cx);
                }));
            }

            pub(crate) fn closes(d: &Desktop) -> Vec<&TestTabRequest> {
                d.test_tab_requests.iter().filter(|request| matches!(request,
                    TestTabRequest::Close(..) | TestTabRequest::CloseCascade { .. })).collect()
            }

            fn target(tab: &TabRecord) -> CloseTargetRef {
                CloseTargetRef { tab_id: tab.id.clone(), run_generation: tab.run_generation }
            }

            fn child(id: u32, title: &str, parent: &str, host: Option<&str>) -> TabRecord {
                let mut tab = tab_rec(id, true);
                tab.run_generation = id.into();
                tab.title = title.into();
                tab.parent_session_id = Some(parent.into());
                tab.parent_host_id = host.map(str::to_owned);
                tab
            }

            pub(crate) fn batch_fixture<'a>(cx: &'a mut TestAppContext, peek: bool, feature: Option<&str>, children: bool)
                -> (Entity<Desktop>, &'a mut VisualTestContext, Catalog, CloseTargetRef, Vec<CloseTargetRef>)
            {
                let (view, cx) = desktop(cx);
                let mut parent = tab_rec(20, true);
                parent.title = "build".into();
                parent.run_generation = 17;
                let tests = child(21, "tests", &parent.id, None);
                let docs = child(22, "docs", &parent.id, Some("daemon-local"));
                let mut overlay = child(25, "overlay", &parent.id, None);
                overlay.plugin_origin = Some(PluginTabOrigin::ActionTui {
                    plugin_name: "fixture".into(), source_digest: "fixture".into(), action_id: "edit".into(),
                    mode: PluginTuiMode::Overlay, scope_room_id: None, scope_tab_id: None,
                });
                let mut hidden = room_rec(4, vec![child(24, "remote", &parent.id, Some("remote")), overlay]);
                if children {
                    hidden.tabs.extend([tests.clone(), docs.clone(), child(23, "grandchild", &tests.id, None)]);
                }
                hidden.id = HIDDEN.into();
                hidden.kind = RoomKind::Background;
                hidden.visibility = RoomVisibility::Hidden;
                let mut visible = room_rec(1, vec![tab_rec(26, true)]);
                if peek { hidden.tabs.push(parent.clone()); } else { visible.tabs.insert(0, parent.clone()); }
                let mut catalog = Catalog::empty("daemon-local");
                catalog.rooms = vec![visible, hidden, room_rec(6, vec![child(27, "promoted", &parent.id, None)])];
                cx.update(|window, app| view.update(app, |d, cx| {
                    d.machines[0].conn_state = ConnectionState::Connected {
                        host_id: catalog.host_id.clone(), conn_id: 1,
                        features: feature.into_iter().map(str::to_owned).collect(),
                    };
                    d.apply_catalog("local", 1, 1, catalog.clone(), cx);
                    if peek {
                        assert!(d.open_background_peek("local", HIDDEN, &parent.id, window));
                    } else {
                        assert!(d.room_mut().unwrap().select_tab_by_id(&parent.id));
                    }
                    d.focus.focus(window);
                    cx.notify();
                }));
                (view, cx, catalog, target(&parent), vec![target(&tests), target(&docs)])
            }

            fn finished(request_id: String, parent: &CloseTargetRef, peek: bool, reason: Option<CascadeSkipReason>) -> BridgeEvent {
                BridgeEvent::TabCloseCascadeFinished { request_id, parent_tab_id: parent.tab_id.clone(), peek,
                    outcome: TabCloseCascadeOutcome::Completed(TabCloseCascadeResult { removed_room: false, descendants: reason.into_iter().map(|reason|
                        CascadeCloseOutcome { tab_id: "descendant".into(), run_generation: 1,
                            status: ChildCloseStatus::Skipped, skip_reason: Some(reason), error: None }).collect() }),
                }
            }

            #[gpui::test]
            fn focused_close_is_immediate_and_independent_of_local_children(cx: &mut TestAppContext) {
                let (view, cx, mut catalog, parent, _) = batch_fixture(cx, false, None, false);
                click(cx, "close-tab");
                let (first, second) = cx.update(|window, app| view.update(app, |d, cx| {
                    assert!(d.active_overlay.is_none());
                    assert_eq!(closes(d), vec![&TestTabRequest::CloseCascade { host: "local".into(), identity: "daemon-local".into(), parent: parent.clone(), peek: false }]);
                    assert!(d.find_tab_mut("local", &parent.tab_id).unwrap().closing);
                    let first = d.pending_closes.keys().next().unwrap().clone();
                    d.close_focused_tab(window, cx);
                    assert_eq!(d.pending_closes.len(), 2);
                    let second = d.pending_closes.iter().find(|(id, _)| **id != first).unwrap();
                    (first, (second.0.clone(), CloseTargetRef { tab_id: second.1.tab_id.clone(), run_generation: second.1.run_generation }))
                }));
                let mut inbox = HostBridge::new(&[]).take_inbox();
                catalog.rooms[0].tabs.retain(|tab| tab.id != parent.tab_id);
                inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 1, seq: 2, catalog: catalog.clone() });
                inject(&view, cx, &mut inbox, finished(first, &parent, false, Some(CascadeSkipReason::Busy)));
                inject(&view, cx, &mut inbox, finished(second.0.clone(), &second.1, false, Some(CascadeSkipReason::AlreadyEnded)));
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert_eq!(d.pending_closes.len(), 1);
                    assert!(d.notice.as_ref().unwrap().contains("1 busy"));
                });
                catalog.rooms[0].tabs.retain(|tab| tab.id != second.1.tab_id);
                inject(&view, cx, &mut inbox, BridgeEvent::CloseCatalogRefreshed { request_id: second.0, conn_id: 1, seq: 3, catalog });
                cx.update(|_, app| assert!(view.read(app).pending_closes.is_empty()));
            }

            fn unsupported(request_id: String, parent: &CloseTargetRef, peek: bool) -> BridgeEvent {
                BridgeEvent::TabCloseCascadeFinished { request_id, parent_tab_id: parent.tab_id.clone(), peek,
                    outcome: TabCloseCascadeOutcome::Unsupported,
                }
            }

            #[gpui::test]
            fn unsupported_cascade_restores_projection_without_retry(cx: &mut TestAppContext) {
                for feature in [None, Some("parent_close_v1")] {
                    for action in ["close-tab", "shortcut", "peek-end"] {
                        for has_children in [false, true] {
                            let peek = action == "peek-end";
                            let (view, cx, _, parent, children) = batch_fixture(cx, peek, feature, has_children);
                            if action == "shortcut" {
                                cx.update(|window, app| view.update(app, |d, cx| d.close_focused_tab(window, cx)));
                            } else {
                                click(cx, action);
                            }
                            let cascade = TestTabRequest::CloseCascade {
                                host: "local".into(), identity: "daemon-local".into(), parent: parent.clone(), peek,
                            };
                            let id = cx.update(|_, app| {
                                let d = view.read(app);
                                assert_eq!(closes(d), vec![&cascade]);
                                d.pending_closes.keys().next().unwrap().clone()
                            });
                            let mut inbox = HostBridge::new(&[]).take_inbox();
                            for _ in 0..2 {
                                inject(&view, cx, &mut inbox, unsupported(id.clone(), &parent, peek));
                            }
                            cx.update(|_, app| {
                                let d = view.read(app);
                                assert!(d.active_overlay.is_none());
                                assert!(d.notice.as_ref().unwrap().contains("Session was not closed; update the Host"));
                                assert_eq!(closes(d), vec![&cascade]);
                                assert!(d.pending_closes.is_empty());
                                if peek {
                                    let peek = d.peek.as_ref().unwrap();
                                    assert_eq!(peek.tab.id, parent.tab_id);
                                    assert!(peek.tab.is_running());
                                } else {
                                    let tab = &d.machines[0].rooms[0].tabs[0];
                                    assert_eq!(tab.id, parent.tab_id);
                                    assert!(tab.is_running() && !tab.closing);
                                }
                                if has_children {
                                    for child in children {
                                        assert!(d.machines[0].background.iter().any(|(_, tab)| tab.id == child.tab_id && tab.is_running()));
                                    }
                                }
                            });
                        }
                    }
                }
            }

            #[gpui::test]
            fn historical_advertisement_does_not_change_cascade_dispatch(cx: &mut TestAppContext) {
                let (view, cx, _, parent, _) = batch_fixture(cx, false, Some(concat!("parent_close_", "cascade_v1")), true);
                click(cx, "close-tab");
                cx.update(|_, app| assert_eq!(closes(view.read(app)), vec![&TestTabRequest::CloseCascade {
                    host: "local".into(), identity: "daemon-local".into(), parent, peek: false,
                }]));
            }

            #[gpui::test]
            fn unsupported_cascade_does_not_close_a_stale_target(cx: &mut TestAppContext) {
                for peek in [false, true] {
                    for change in ["restarted", "exited", "removed", "promoted", "reconnected"] {
                        if change == "promoted" && !peek { continue; }
                        let (view, cx, mut catalog, parent, _) = batch_fixture(cx, peek, None, false);
                        click(cx, if peek { "peek-end" } else { "close-tab" });
                        let id = cx.update(|_, app| view.read(app).pending_closes.keys().next().unwrap().clone());
                        let room = &mut catalog.rooms[usize::from(peek)];
                        let index = room.tabs.iter().position(|tab| tab.id == parent.tab_id).unwrap();
                        let mut inbox = HostBridge::new(&[]).take_inbox();
                        match change {
                            "restarted" => room.tabs[index].run_generation += 1,
                            "exited" => room.tabs[index].runtime = TabRuntimeState::Exited { status: "done".into() },
                            "removed" => { room.tabs.remove(index); }
                            "promoted" => {
                                let tab = room.tabs.remove(index);
                                catalog.rooms[0].tabs.push(tab);
                            }
                            _ => inject(&view, cx, &mut inbox, BridgeEvent::StateChanged(ConnectionState::Connected {
                                host_id: "daemon-local".into(), conn_id: 2, features: vec![],
                            })),
                        }
                        let (conn_id, seq) = if change == "reconnected" { (2, 1) } else { (1, 2) };
                        inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id, seq, catalog });
                        inject(&view, cx, &mut inbox, unsupported(id, &parent, peek));
                        cx.update(|_, app| {
                            let d = view.read(app);
                            assert_eq!(closes(d).len(), 1, "{change}, peek={peek}");
                            assert!(d.pending_closes.is_empty());
                        });
                    }
                }
            }

            #[gpui::test]
            fn peek_pending_allows_detach_and_late_reply_does_not_close_new_preview(cx: &mut TestAppContext) {
                let (view, cx, mut catalog, parent, children) = batch_fixture(cx, true, None, true);
                click(cx, "peek-end");
                click(cx, "peek-end");
                let id = cx.update(|_, app| {
                    let d = view.read(app);
                    assert_eq!(closes(d).len(), 1);
                    assert!(d.active_overlay.is_none());
                    d.pending_closes.keys().next().unwrap().clone()
                });
                click(cx, "peek-close");
                cx.update(|window, app| view.update(app, |d, _| {
                    assert!(d.peek.is_none());
                    assert!(d.open_background_peek("local", HIDDEN, &children[0].tab_id, window));
                }));
                catalog.rooms[1].tabs.retain(|tab| tab.id != parent.tab_id);
                let mut inbox = HostBridge::new(&[]).take_inbox();
                inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 1, seq: 2, catalog });
                inject(&view, cx, &mut inbox, finished(id, &parent, true, Some(CascadeSkipReason::AlreadyEnded)));
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert_eq!(d.peek.as_ref().unwrap().tab.id, children[0].tab_id);
                    assert!(d.pending_closes.is_empty());
                    assert!(d.notice.is_none());
                });
            }

            #[gpui::test]
            fn failed_close_refresh_settles_on_fresh_catalog(cx: &mut TestAppContext) {
                let (view, cx, mut catalog, parent, _) = batch_fixture(cx, false, None, false);
                let other = catalog.rooms[0].tabs[1].id.clone();
                click(cx, "close-tab");
                let id = cx.update(|_, app| view.read(app).pending_closes.keys().next().unwrap().clone());
                let mut inbox = HostBridge::new(&[]).take_inbox();
                inject(&view, cx, &mut inbox, BridgeEvent::TabCloseCascadeFinished {
                    request_id: id.clone(), parent_tab_id: parent.tab_id.clone(), peek: false,
                    outcome: TabCloseCascadeOutcome::Failed(TabCloseCascadeError { message: "Close not confirmed".into(), uncertain: true }),
                });
                cx.update(|_, app| view.update(app, |d, _| {
                    d.find_tab_mut("local", &other).unwrap().channel = Some(42);
                }));
                inject(&view, cx, &mut inbox, BridgeEvent::CloseCatalogRefreshFailed { request_id: id.clone(), conn_id: 1 });
                cx.update(|window, app| view.update(app, |d, cx| {
                    assert_eq!(d.connection_id("local"), Some(1));
                    assert_eq!(d.find_tab_mut("local", &other).unwrap().channel, Some(42));
                    assert!(!d.find_tab_mut("local", &parent.tab_id).unwrap().closing);
                    assert!(d.notice.as_ref().unwrap().contains("Waiting for the next host catalog"));
                    assert!(d.room_mut().unwrap().select_tab_by_id(&parent.tab_id));
                    d.close_focused_tab(window, cx);
                    assert_eq!(closes(d).len(), 1);
                }));
                inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 1, seq: 1, catalog: catalog.clone() });
                cx.update(|_, app| assert!(view.read(app).pending_closes.contains_key(&id)));
                let old = catalog.clone();
                catalog.rooms[0].tabs[0].run_generation += 1;
                inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 1, seq: 2, catalog });
                inject(&view, cx, &mut inbox, BridgeEvent::CloseCatalogRefreshed { request_id: id, conn_id: 1, seq: 3, catalog: old });
                cx.update(|_, app| view.update(app, |d, _| {
                    assert!(d.pending_closes.is_empty());
                    assert!(d.notice.is_none());
                    let tab = d.find_tab_mut("local", &parent.tab_id).unwrap();
                    assert_eq!(tab.run_generation, parent.run_generation + 1);
                    assert!(!tab.closing);
                    assert_eq!(d.find_tab_mut("local", &other).unwrap().channel, Some(42));
                    assert_eq!(closes(d).len(), 1);
                }));
            }

            #[gpui::test]
            fn uncertain_close_waits_for_snapshot_and_disconnect_discards_late_replies(cx: &mut TestAppContext) {
                for uncertain in [false, true] {
                    let (view, cx, catalog, parent, _) = batch_fixture(cx, false, None, false);
                    click(cx, "close-tab");
                    let id = cx.update(|_, app| view.read(app).pending_closes.keys().next().unwrap().clone());
                    let mut inbox = HostBridge::new(&[]).take_inbox();
                    inject(&view, cx, &mut inbox, BridgeEvent::TabCloseCascadeFinished {
                        request_id: id.clone(), parent_tab_id: parent.tab_id.clone(), peek: false,
                        outcome: TabCloseCascadeOutcome::Failed(TabCloseCascadeError { message: "Close not confirmed".into(), uncertain }),
                    });
                    cx.update(|_, app| view.update(app, |d, _| {
                        assert_eq!(closes(d).len(), 1);
                        assert_eq!(d.pending_closes.contains_key(&id), uncertain);
                        assert_eq!(d.find_tab_mut("local", &parent.tab_id).unwrap().closing, uncertain);
                    }));
                    if uncertain {
                        inject(&view, cx, &mut inbox, BridgeEvent::CloseCatalogRefreshed { request_id: id.clone(), conn_id: 1, seq: 1, catalog: catalog.clone() });
                        cx.update(|window, app| view.update(app, |d, cx| {
                            assert!(!d.find_tab_mut("local", &parent.tab_id).unwrap().closing);
                            assert!(d.room_mut().unwrap().select_tab_by_id(&parent.tab_id));
                            d.close_focused_tab(window, cx);
                        }));
                        let next = cx.update(|_, app| view.read(app).pending_closes.keys().next().unwrap().clone());
                        inject(&view, cx, &mut inbox, BridgeEvent::StateChanged(ConnectionState::Connected {
                            host_id: "daemon-local".into(), conn_id: 2, features: vec![],
                        }));
                        inject(&view, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 2, seq: 1, catalog });
                        inject(&view, cx, &mut inbox, finished(next, &parent, false, Some(CascadeSkipReason::AncestorFailed)));
                        cx.update(|_, app| view.update(app, |d, _| {
                            assert!(d.pending_closes.is_empty());
                            assert!(!d.find_tab_mut("local", &parent.tab_id).unwrap().closing);
                            assert!(d.notice.as_ref().unwrap().contains("Connection changed"));
                            assert_eq!(closes(d).len(), 2);
                        }));
                    }
                }
            }
        }

        const FIND_KEY: &str = if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-shift-f"
        };

        #[gpui::test]
        fn find_global_shortcuts_return_focus_for_immediate_launcher_and_retires_list_shortcut(
            cx: &mut TestAppContext,
        ) {
            use crate::{ActiveOverlay};

            let (view, cx) = desktop(cx);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.update(|window, app| {
                assert!(
                    view.read(app)
                        .find
                        .as_ref()
                        .unwrap()
                        .focus
                        .is_focused(window)
                )
            });
            cx.simulate_keystrokes("secondary-shift-p");
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.find.is_none() && d.focus.is_focused(window));
                assert!(matches!(
                    d.active_overlay,
                    Some(ActiveOverlay::AgentLauncher(_))
                ));
            });
            cx.simulate_keystrokes("escape");
            cx.update(|_, app| assert!(view.read(app).active_overlay.is_none()));

            cx.simulate_keystrokes(FIND_KEY);
            cx.simulate_keystrokes("secondary-shift-l");
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.find.as_ref().unwrap().focus.is_focused(window));
                assert!(d.active_overlay.is_none());
            });
        }

        #[gpui::test]
        fn find_stream_close_restores_root_only_for_the_current_focus_owner(
            cx: &mut TestAppContext,
        ) {
            use crate::{BridgeEvent, BridgeMessage, QueuedMessage, TabFrame};

            let (view, cx) = desktop(cx);
            let mut inbox = HostBridge::new(&[]).take_inbox();
            let close_stream = |d: &mut Desktop,
                                window: &mut gpui::Window,
                                cx: &mut gpui::Context<Desktop>,
                                inbox: &mut crate::BridgeInbox| {
                let tab = d.room().unwrap().focused_tab().unwrap();
                d.drain(
                    QueuedMessage {
                        message: BridgeMessage::Host(
                            "local".into(),
                            None,
                            BridgeEvent::TabStream {
                                tab_id: tab.id.clone(),
                                channel: tab.channel.unwrap(),
                                frame: TabFrame::Close(String::new()),
                            },
                        ),
                        queued_at: None,
                    },
                    inbox,
                    window,
                    cx,
                );
            };
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    assert!(d.find.as_ref().unwrap().focus.is_focused(window));
                    close_stream(d, window, cx, &mut inbox);
                    assert!(d.find.is_none() && d.focus.is_focused(window));
                })
            });

            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    assert!(d.find.as_ref().unwrap().focus.is_focused(window));
                    let other = cx.focus_handle();
                    other.focus(window);
                    close_stream(d, window, cx, &mut inbox);
                    assert!(d.find.is_none() && other.is_focused(window));
                    assert!(!d.focus.is_focused(window));
                })
            });
        }

        #[gpui::test]
        fn find_bar_buttons_disable_no_results_and_queue_while_searching(cx: &mut TestAppContext) {
            use std::time::Duration;

            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    d.room_mut()
                        .unwrap()
                        .focused_tab_mut()
                        .unwrap()
                        .vt
                        .as_mut()
                        .unwrap()
                        .write(b"x x");
                    cx.notify();
                })
            });
            let status = |cx: &mut VisualTestContext| {
                cx.update(|_, app| view.read(app).find.as_ref().unwrap().status.clone())
            };
            let assert_closed = |cx: &mut VisualTestContext| {
                cx.update(|window, app| {
                    let d = view.read(app);
                    assert!(d.find.is_none() && d.focus.is_focused(window));
                })
            };
            for state in ["", "0/0", "Error"] {
                cx.simulate_keystrokes(FIND_KEY);
                match state {
                    "0/0" => {
                        cx.simulate_keystrokes("z");
                        timer.advance_clock(Duration::from_millis(32));
                        cx.run_until_parked();
                    }
                    "Error" => cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            d.find.as_mut().unwrap().status = "Error".into();
                            cx.notify();
                        })
                    }),
                    _ => {}
                }
                assert_eq!(status(cx), state);
                for button in ["find-older", "find-newer"] {
                    click_settings_control(cx, button);
                }
                cx.simulate_keystrokes("enter shift-enter");
                cx.update(|window, app| {
                    let d = view.read(app);
                    let find = d.find.as_ref().unwrap();
                    assert!(!d.find_navigation_enabled(app));
                    assert!(find.pending_navigation.is_none() && !find.scheduled);
                    assert!(find.focus.is_focused(window));
                });
                click_settings_control(cx, "find-close");
                assert_closed(cx);
            }

            cx.simulate_keystrokes(FIND_KEY);
            cx.simulate_keystrokes("x");
            assert_eq!(status(cx), "Searching…");
            click_settings_control(cx, "find-older");
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.find_navigation_enabled(app));
                assert_eq!(d.find.as_ref().unwrap().pending_navigation, Some(true));
            });
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            assert_eq!(status(cx), "1/2");
            click_settings_control(cx, "find-older");
            assert_eq!(status(cx), "2/2");
            click_settings_control(cx, "find-newer");
            assert_eq!(status(cx), "1/2");
            click_settings_control(cx, "find-close");
            assert_closed(cx);
        }

        #[gpui::test]
        fn find_keyboard_ime_repeat_close_never_send_pty_input_or_resize(cx: &mut TestAppContext) {
            use crate::{ControlMode, vt::terminal::SelectionKind};
            use gpui::{ClipboardItem, EntityInputHandler, KeyDownEvent, Keystroke};
            use std::time::Duration;
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let (packets, stale_terminal) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    d.room_mut().unwrap().focused_tab_mut().unwrap().mode = ControlMode::Control;
                    d.bridge.test_terminal_requests = Some(Default::default());
                    let ime = d.prepare_terminal_input(window, cx).unwrap();
                    cx.notify();
                    (observe_input(d), ime)
                })
            });
            cx.run_until_parked();
            let body = cx.debug_bounds(LEFT_BODY).unwrap();
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.bridge.test_terminal_requests.as_ref().unwrap().take();
                    let vt = d
                        .room_mut()
                        .unwrap()
                        .focused_tab_mut()
                        .unwrap()
                        .vt
                        .as_mut()
                        .unwrap();
                    vt.write("x old\r\n".as_bytes());
                    vt.write(b"filler\r\n".repeat(80).as_slice());
                    vt.write("x new 한🙂\r\n".as_bytes());
                    cx.write_to_clipboard(ClipboardItem::new_string("x\nignored".into()));
                    cx.notify();
                })
            });
            cx.simulate_keystrokes("ctrl-f");
            assert_eq!(*packets.borrow(), [vec![6]]);
            packets.borrow_mut().clear();
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let vt = d
                        .room_mut()
                        .unwrap()
                        .focused_tab_mut()
                        .unwrap()
                        .vt
                        .as_mut()
                        .unwrap();
                    assert!(vt.select_start(0, vt.size().1 - 2, SelectionKind::Line));
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            assert_eq!(cx.debug_bounds(LEFT_BODY), Some(body));
            assert!(cx.debug_bounds("find-text").is_some());
            let input = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    assert!(d.prepare_terminal_input(window, cx).is_none());
                    assert!(d.find.as_ref().unwrap().focus.is_focused(window));
                    d.find.as_ref().unwrap().input.clone()
                })
            });
            cx.update(|window, app| {
                stale_terminal.update(app, |ime, cx| {
                    ime.replace_text_in_range(None, "must not send", window, cx);
                })
            });
            cx.simulate_keystrokes("x");
            let selection = cx.update(|_, app| {
                let d = view.read(app);
                assert_eq!(d.find.as_ref().unwrap().status, "Searching…");
                d.room()
                    .unwrap()
                    .focused_tab()
                    .unwrap()
                    .vt
                    .as_ref()
                    .unwrap()
                    .selected_text()
            });
            assert!(selection.is_some());
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            let status = |cx: &mut VisualTestContext| {
                cx.update(|_, app| view.read(app).find.as_ref().unwrap().status.clone())
            };
            assert_eq!(status(cx), "1/2");
            cx.simulate_keystrokes(FIND_KEY);
            cx.update(|window, app| {
                input.update(app, |input, cx| {
                    assert_eq!(
                        input.selected_text_range(false, window, cx).unwrap().range,
                        0..1
                    );
                })
            });
            cx.simulate_keystrokes("secondary-v");
            cx.update(|window, app| {
                input.update(app, |input, cx| {
                    assert_eq!(
                        input
                            .text_for_range(0..20, &mut None, window, cx)
                            .as_deref(),
                        Some("x")
                    );
                    input.replace_and_mark_text_in_range(None, "한🙂", None, window, cx);
                    assert_eq!(input.marked_text_range(window, cx), Some(1..4));
                })
            });
            for key in ["enter", "escape"] {
                cx.simulate_event(KeyDownEvent {
                    keystroke: Keystroke::parse(key).unwrap(),
                    is_held: false,
                });
            }
            assert_eq!(
                status(cx),
                "1/2",
                "preedit must not change the needle or navigate"
            );
            cx.update(|window, app| {
                input.update(app, |input, cx| {
                    input.replace_and_mark_text_in_range(None, "", None, window, cx);
                })
            });
            cx.simulate_keystrokes("enter");
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            assert_eq!(status(cx), "2/2");
            cx.simulate_keystrokes("shift-enter");
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            assert_eq!(status(cx), "1/2");
            cx.simulate_keystrokes("enter");
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            let offset = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    view.read(app)
                        .room()
                        .unwrap()
                        .focused_tab()
                        .unwrap()
                        .vt
                        .as_ref()
                        .unwrap()
                        .scrollbar()
                        .offset
                })
            };
            let before = offset(cx);
            cx.simulate_keystrokes("escape");
            for key in ["enter", "escape"] {
                cx.simulate_event(KeyDownEvent {
                    keystroke: Keystroke::parse(key).unwrap(),
                    is_held: true,
                });
            }
            cx.run_until_parked();
            assert_eq!(before, offset(cx));
            assert_eq!(cx.debug_bounds(LEFT_BODY), Some(body));
            cx.update(|_, app| assert!(view.read(app).find.is_none()));
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.focus.is_focused(window) && d.terminal_input.is_some());
                assert_eq!(
                    d.room()
                        .unwrap()
                        .focused_tab()
                        .unwrap()
                        .vt
                        .as_ref()
                        .unwrap()
                        .selected_text(),
                    selection
                );
                assert!(
                    d.bridge
                        .test_terminal_requests
                        .as_ref()
                        .unwrap()
                        .take()
                        .is_empty()
                );
                assert_eq!(
                    app.read_from_clipboard()
                        .and_then(|item| item.text())
                        .as_deref(),
                    Some("x\nignored")
                );
            });
            assert!(packets.borrow().is_empty());
            cx.simulate_keystrokes("z");
            assert_eq!(*packets.borrow(), [b"z".to_vec()]);
        }

        #[gpui::test]
        fn find_tab_room_and_modal_routing_preserves_new_focus_owner(cx: &mut TestAppContext) {
            use crate::{ActiveOverlay, tests::tab_rec};
            use gpui::Keystroke;
            let (view, cx) = desktop(cx);
            let (first_room, packets) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    let mut second = split_room_rec();
                    second.id = "rm_00000000000000000000000009".into();
                    second.tabs = vec![tab_rec(9, true)];
                    second.layout = None;
                    let tabs = second
                        .tabs
                        .iter()
                        .map(|tab| TabView::from_record(tab, (80, 24)))
                        .collect();
                    d.machines[0]
                        .rooms
                        .push(RoomView::from_record(&second, tabs));
                    d.machines[0].catalog_seq = Some(1);
                    d.machines[0].rooms.last_mut().unwrap().tabs[0].agent_profile = Some("pi".into());
                    d.agent_ui.invalidate();
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    cx.notify();
                    (d.active_room_id.clone(), observe_input(d))
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.simulate_keystrokes("ctrl-tab");
            cx.update(|window, app| {
                let d = view.read(app);
                assert_eq!(d.room().unwrap().selected_group, 0);
                assert!(d.find.is_none() && d.focus.is_focused(window));
            });
            cx.simulate_keystrokes(FIND_KEY);
            for chord in ["secondary-shift-left", "secondary-shift-right",
                          "secondary-shift-up", "secondary-shift-down"] {
                cx.update(|window, app| {
                    assert!(window.dispatch_keystroke(Keystroke::parse(chord).unwrap(), app));
                    let d = view.read(app);
                    assert_eq!(d.active_room_id, first_room);
                    assert!(d.find.as_ref().unwrap().focus.is_focused(window));
                });
            }
            assert!(packets.borrow().is_empty());
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    d.open_tab_rename(window, cx);
                    assert!(d.find.is_none() && d.focus.is_focused(window));
                    assert!(matches!(
                        d.active_overlay,
                        Some(ActiveOverlay::RenameModal(_))
                    ));
                })
            });
        }

        #[gpui::test]
        fn find_cut_and_paste_reset_shift_selection_anchor(cx: &mut TestAppContext) {
            use gpui::{ClipboardItem, EntityInputHandler};
            let (view, cx) = desktop(cx);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.simulate_keystrokes("a b c shift-left secondary-x shift-left");
            let assert_input = |cx: &mut VisualTestContext, expected: &str, selection| {
                cx.update(|window, app| {
                    let input = view.read(app).find.as_ref().unwrap().input.clone();
                    input.update(app, |input, cx| {
                        assert_eq!(
                            input
                                .text_for_range(0..1024, &mut None, window, cx)
                                .as_deref(),
                            Some(expected)
                        );
                        assert_eq!(
                            input.selected_text_range(false, window, cx).unwrap().range,
                            selection
                        );
                    });
                });
            };
            assert_input(cx, "ab", 1..2);
            cx.update(|_, app| app.write_to_clipboard(ClipboardItem::new_string("🙂".into())));
            cx.simulate_keystrokes("secondary-v shift-left");
            assert_input(cx, "a🙂", 1..3);
        }

        #[gpui::test]
        fn find_readonly_crop_stream_and_stale_entity_target_isolation(cx: &mut TestAppContext) {
            use crate::{TabFrame, TerminalSurface, Vt, host_bridge::TabData};
            use gpui::EntityInputHandler;
            use std::{
                sync::{
                    Arc,
                    atomic::{AtomicBool, Ordering},
                },
                time::Duration,
            };
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let record = split_room_rec();
            let left = &record.tabs[1].id;
            let right = &record.tabs[2].id;
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    d.bridge.test_terminal_requests = Some(Default::default());
                    let mut vt = Vt::new(80, 80).unwrap();
                    vt.write(b"old hit");
                    d.room_mut().unwrap().focused_tab_mut().unwrap().vt = Some(vt);
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(FIND_KEY);
            cx.simulate_keystrokes("h i t");
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            let stale = cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let find = d.find.as_ref().unwrap();
                    assert_eq!(find.status, "1/1");
                    let old = find.input.clone();
                    let h = d.terminal_font_grid().height;
                    let tab = d.find_tab_mut("local", left).unwrap();
                    assert_eq!(
                        tab.surface
                            .viewport(tab.vt.as_ref().unwrap(), h)
                            .first_visible_row,
                        0
                    );
                    let channel = tab.channel.unwrap();
                    let credited = Arc::new(AtomicBool::new(false));
                    let released = credited.clone();
                    let bytes = TabData::with_test_credit(b" and hit".to_vec(), move || {
                        released.store(true, Ordering::Relaxed)
                    });
                    assert!(d.handle_tab_frame("local", left, channel, TabFrame::Data(bytes)));
                    assert!(credited.load(Ordering::Relaxed));
                    cx.notify();
                    old
                })
            });
            cx.run_until_parked();
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    assert_eq!(
                        d.find.as_ref().unwrap().status,
                        "2/2",
                        "live output updates count without selecting newest"
                    );
                    assert!(!d.find.as_ref().unwrap().scheduled);
                    assert!(d.focus_pane(right, window));
                    assert!(d.find.is_none() && d.focus.is_focused(window));
                    assert!(d.open_find(window, cx));
                    cx.notify();
                })
            });
            cx.update(|window, app| {
                stale.update(app, |input, cx| {
                    input.replace_text_in_range(None, "stale query", window, cx);
                    assert!(input.selected_text_range(false, window, cx).is_none());
                })
            });
            for change in ["surface", "run", "channel", "closing"] {
                let stale_right = cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        assert!(d.open_find(window, cx));
                        let find = d.find.as_ref().unwrap();
                        assert_eq!(find.target.tab, *right);
                        assert_eq!(find.status, "");
                        let input = find.input.clone();
                        let tab = d.find_tab_mut("local", right).unwrap();
                        match change {
                            "surface" => tab.surface = TerminalSurface::default(),
                            "run" => tab.run_generation += 1,
                            "channel" => tab.channel = Some(99),
                            _ => tab.closing = true,
                        }
                        assert!(d.invalidate_find_if_stale(window), "{change}");
                        assert!(d.focus.is_focused(window), "{change}");
                        cx.notify();
                        input
                    })
                });
                cx.update(|window, app| {
                    stale_right.update(app, |input, cx| {
                        input.replace_text_in_range(None, "stale target", window, cx);
                        assert!(input.text_for_range(0..20, &mut None, window, cx).is_none());
                    });
                });
                cx.run_until_parked();
            }
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.find.is_none() && d.focus.is_focused(window));
                assert!(
                    d.bridge
                        .test_terminal_requests
                        .as_ref()
                        .unwrap()
                        .take()
                        .is_empty()
                );
            });
        }

        #[gpui::test]
        fn tab_rename_click_targets_the_focused_leaf_and_close_does_not_rename(cx: &mut TestAppContext) {
            use crate::{ActiveOverlay, RenameTarget, TestTabRequest};
            const FIRST: &str = "terminal-tab-ses_00000000000000000000000001";
            const SPLIT: &str = "terminal-tab-ses_00000000000000000000000002";

            let (view, cx) = desktop(cx);
            let record = split_room_rec();
            cx.update(|_, app| view.update(app, |d, cx| {
                connected_terminals(d);
                let tabs = &mut d.room_mut().unwrap().tabs;
                tabs[1].name = Some("Left".into());
                tabs[2].name = Some("Right".into());
                d.agent_ui.invalidate();
                cx.notify();
            }));
            click_settings_control(cx, FIRST);
            cx.update(|window, app| {
                let d = view.read(app);
                assert_eq!(d.room().unwrap().selected_group, 0);
                assert!(d.active_overlay.is_none() && d.focus.is_focused(window));
            });
            click_settings_control(cx, SPLIT);
            cx.update(|window, app| view.update(app, |d, cx| {
                assert!(d.active_overlay.is_none());
                assert!(d.room_mut().unwrap().select_tab_by_id(&record.tabs[2].id));
                d.focus.focus(window);
                cx.notify();
            }));
            click_settings_control(cx, SPLIT);
            cx.update(|window, app| {
                let d = view.read(app);
                let Some(ActiveOverlay::RenameModal(state)) = &d.active_overlay else {
                    panic!("active tab click must open rename");
                };
                assert!(matches!(&state.target, RenameTarget::Tab(key) if key.tab_id == record.tabs[2].id));
                assert_eq!(d.rename_input.as_ref().unwrap().read(app).value(), "Right");
                assert!(d.focus.is_focused(window));
                assert_eq!(d.room().unwrap().tabs[1].name.as_deref(), Some("Left"));
            });
            click_settings_control(cx, "rename-cancel");
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.active_overlay.is_none() && d.rename_input.is_none());
                assert!(d.focus.is_focused(window));
            });
            click_settings_control(cx, LEFT_BODY);
            cx.update(|_, app| {
                let d = view.read(app);
                let room = d.room().unwrap();
                assert_eq!(room.focused_tab_id(), Some(record.tabs[1].id.as_str()));
                assert_eq!(
                    d.top_tab_label(d.active_machine().unwrap(), room.focused_tab().unwrap()).name.as_ref(),
                    "Left"
                );
            });
            click_settings_control(cx, "close-tab");
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.active_overlay.is_none() && d.rename_input.is_none());
                assert!(d.test_tab_requests.iter().any(|req| matches!(req,
                    TestTabRequest::CloseCascade { host, parent, peek: false, .. }
                        if host == "local" && parent.tab_id == record.tabs[1].id
                )));
            });
        }

        #[gpui::test]
        fn tab_rename_routes_real_keys_and_ime_only_to_the_modal(cx: &mut TestAppContext) {
            use crate::{ControlMode};
            use gpui::{ClipboardItem, EntityInputHandler};
            let (view, cx) = desktop(cx);
            let packets = cx.update(|window, app| view.update(app, |d, cx| {
                connected_terminals(d);
                d.focus_ctl.window_active = true;
                d.focus.focus(window);
                d.room_mut().unwrap().focused_tab_mut().unwrap().mode = ControlMode::Control;
                cx.notify();
                observe_input(d)
            }));
            cx.run_until_parked();
            cx.update(|_, app| assert!(view.read(app).terminal_input.is_some()));
            cx.simulate_keystrokes("secondary-shift-r");
            cx.run_until_parked();
            let input = cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.focus.is_focused(window));
                assert!(d.terminal_input.is_none());
                d.rename_input.clone().unwrap()
            });
            cx.simulate_keystrokes("a");
            cx.update(|window, app| {
                assert_eq!(input.read(app).value(), "a", "inserted once via canvas input handler");
                input.update(app, |input, cx| {
                    for preedit in ["ㅎ", "하", "한"] {
                        input.replace_and_mark_text_in_range(None, preedit, None, window, cx);
                        assert_eq!(input.marked, preedit);
                    }
                });
            });
            // A platform composing keydown does not insert the test helper's synthetic newline.
            for key in ["enter", "backspace", "escape"] {
                cx.simulate_event(gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse(key).unwrap(),
                    is_held: false,
                });
            }
            cx.update(|window, app| {
                assert!(view.read(app).active_overlay.is_some());
                input.update(app, |input, cx| {
                    assert_eq!(input.marked_text_range(window, cx), Some(1..2));
                    input.replace_text_in_range(Some(1..2), "한\u{202e}\n", window, cx);
                    assert_eq!(input.value(), "a한");
                    assert!(!input.has_marked());
                });
                app.write_to_clipboard(ClipboardItem::new_string("🙂\t\u{2066}Z".into()));
            });
            cx.simulate_keystrokes("secondary-v backspace");
            cx.update(|window, app| {
                assert_eq!(input.read(app).value(), "a한🙂");
                input.update(app, |input, cx| {
                    input.replace_and_mark_text_in_range(None, "글", None, window, cx);
                    input.unmark_text(window, cx);
                    assert_eq!(input.value(), "a한🙂글");
                    assert!(!input.has_marked());

                    input.replace_and_mark_text_in_range(None, "취", None, window, cx);
                    input.replace_and_mark_text_in_range(None, "", None, window, cx);
                    assert_eq!(input.value(), "a한🙂글");
                    assert!(!input.has_marked());

                    let paste = "가".repeat(100);
                    input.replace_and_mark_text_in_range(None, &paste, None, window, cx);
                    assert_eq!(input.marked.chars().count(), 76);
                    input.unmark_text(window, cx);
                    assert_eq!(input.value(), format!("a한🙂글{}", "가".repeat(76)));
                    assert!(!input.has_marked());
                });
            });
            assert!(packets.borrow().is_empty());
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.rename_input.is_none() && d.active_overlay.is_none());
                assert!(d.focus.is_focused(window));
                assert!(d.terminal_input.is_some());
            });
            cx.simulate_keystrokes("x");
            assert_eq!(*packets.borrow(), [b"x".to_vec()]);
        }

        #[gpui::test]
        fn tab_rename_accepts_untruncated_process_evidence_and_preserves_non_backups(cx: &mut TestAppContext) {
            use crate::TabActivity;
            use ddg_agents_proto::terminal::{AgentState, AgentStatus, ForegroundHint};

            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                let d = view.read(app);
                let machine = d.active_machine().unwrap();
                let mut tab = TabView::from_record(&split_room_rec().tabs[0], (80, 24));
                let status = |app: &str| AgentStatus {
                    state: AgentState::Idle, kind: None, progress: None, app: Some(app.into()),
                    title: None, msg: None, records: Vec::new(), status_ms: 0,
                };
                let activity = |foreground, agent_status| TabActivity {
                    tab_id: split_room_rec().tabs[0].id.clone(), run_generation: 1,
                    agent_status, foreground, activity_seq: 0, seen_seq: 0,
                };
                let hint = |comm: &str, script: Option<&str>| ForegroundHint {
                    pid: 5, comm: comm.into(), script_hint: script.map(str::to_owned),
                };
                const BACKUP: &str = "agy.1795852973143363000.old";
                for (argv0, foreground, app) in [
                    (None, Some(hint(BACKUP, None)), None),
                    (None, Some(hint("node", Some(BACKUP))), None),
                    (Some(BACKUP), None, None),
                    (None, None, Some(status(BACKUP))),
                ] {
                    tab.argv0 = argv0.map(str::to_owned);
                    tab.activity = Some(activity(foreground, app));
                    let identity = d.resolve_tab_identity(machine, &tab);
                    assert_eq!(identity.name.as_ref(), "agy");
                    assert_eq!(identity.icon.key, "antigravity");
                }
                for raw in ["python3.11", "app.old", "app.2024.old"] {
                    tab.activity = Some(activity(Some(hint(raw, None)), None));
                    assert_eq!(d.resolve_tab_identity(machine, &tab).name.as_ref(), raw);
                }
                let long = "a".repeat(55);
                let raw = format!("{long}.1795852973143363000.old");
                tab.activity = Some(activity(None, Some(status(&raw))));
                assert_eq!(d.resolve_tab_identity(machine, &tab).name.as_ref(), long);
            });
        }

        #[gpui::test]
        fn tab_rename_waits_for_host_and_updates_current_surface_labels(cx: &mut TestAppContext) {
            use crate::{
                ActiveOverlay, AgentState, BridgeMessage, PeekState, TabActivity,
                host_bridge::TestRename,
            };
            use ddg_agents_proto::terminal::{AgentStatus, ForegroundHint};
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let record = split_room_rec().tabs[1].clone();
            let original = "agy.1795852973143363000.old";
            cx.update(|_, app| view.update(app, |d, cx| {
                connected_terminals(d);
                d.bridge.test_rename = Some(TestRename { generation: 7, ..TestRename::default() });
                d.scale.ui_prefs.pinned_agents.push(format!("local:{}", record.id));
                let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                tab.title = original.into();
                tab.activity = Some(TabActivity {
                    tab_id: record.id.clone(),
                    run_generation: tab.run_generation,
                    agent_status: Some(AgentStatus {
                        state: AgentState::Working, kind: None, progress: None, app: None,
                        title: Some("Task title".into()), msg: None, records: Vec::new(), status_ms: 10,
                    }),
                    foreground: Some(ForegroundHint { pid: 10, comm: original.into(), script_hint: None }),
                    activity_seq: 2, seen_seq: 1,
                });
                d.agent_ui.invalidate();
                cx.notify();
            }));

            let request = |cx: &mut VisualTestContext| cx.update(|_, app| {
                let d = view.read(app);
                let test = d.bridge.test_rename.as_ref().unwrap();
                let reqs = std::mem::take(&mut *test.requests.borrow_mut());
                assert_eq!(reqs.len(), 1);
                assert_eq!(reqs[0].1.tab_id, record.id);
                (reqs[0].0, reqs[0].1.name.clone(), test.generation, test.connection())
            });
            let flush = |cx: &mut VisualTestContext| {
                cx.run_until_parked();
                timer.advance_clock(std::time::Duration::from_millis(32));
                cx.run_until_parked();
            };
            let assert_labels = |cx: &mut VisualTestContext, alias: Option<&str>| {
                cx.update(|_, app| {
                    let d = view.read(app);
                    let machine = d.active_machine().unwrap();
                    let tab = &machine.rooms[0].tabs[1];
                    let top = d.top_tab_label(machine, tab);
                    assert_eq!(top.name.as_ref(), alias.unwrap_or("agy"));
                    assert_eq!(top.icon.key, "antigravity");
                    assert_eq!(tab.display_title(80), alias.unwrap_or("agy"));
                    let rows = d.agent_rows();
                    let row = rows.iter().find(|r| r.entry.tab == record.id).unwrap();
                    assert_eq!(row.entry.title, alias.unwrap_or("Task title"));
                    assert_eq!(row.entry.sidebar_label(), alias.unwrap_or("룸 1"));
                    assert_eq!(row.entry.key, format!("local:{}", record.id));
                    assert!(row.pinned && row.entry.unread);
                    assert_eq!(row.entry.state, AgentState::Working);
                    assert_eq!(row.entry.icon_key, "antigravity");
                    if let Some(peek) = &d.peek {
                        assert_eq!(peek.tab.display_title(80), alias.unwrap_or("agy"));
                    }
                });
            };
            assert_labels(cx, None);
            cx.simulate_keystrokes("secondary-shift-r");
            cx.simulate_input("Alias");
            click_settings_control(cx, "rename-save");
            cx.simulate_keystrokes("enter");
            click_settings_control(cx, "rename-save");
            let (req_id, name, generation, connection) = request(cx);
            assert_eq!(name.as_deref(), Some("Alias"));
            assert_labels(cx, None);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(s)) if s.saving));
                for (g, request) in [(generation + 1, req_id), (generation, req_id + 1)] {
                    d.bridge.enqueue_test(BridgeMessage::TabRenameFailed {
                        host_id: "local".into(), generation: g, connection: connection.clone(),
                        req_id: request, message: "stale failure".into(),
                    });
                }
                let mut stale = record.clone();
                stale.name = Some("stale success".into());
                d.bridge.enqueue_test(BridgeMessage::TabRenamed {
                    host_id: "local".into(), generation: generation + 1,
                    connection: connection.clone(), req_id, tab: Box::new(stale),
                });
            });
            flush(cx);
            assert_labels(cx, None);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(s)) if s.saving && s.error.is_none()));
                d.bridge.enqueue_test(BridgeMessage::TabRenameFailed {
                    host_id: "local".into(), generation, connection, req_id,
                    message: "Failed to rename tab: Method not found".into(),
                });
            });
            flush(cx);
            assert!(cx.debug_bounds("rename-error").is_some());
            assert_labels(cx, None);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(s)) if !s.saving && s.pending_req_id.is_none()));
                assert_eq!(d.rename_input.as_ref().unwrap().read(app).value(), "Alias");
            });
            cx.simulate_keystrokes("enter");
            let (req_id, name, generation, connection) = request(cx);
            assert_eq!(name.as_deref(), Some("Alias"));
            let mut named = record.clone();
            named.name = Some(" \u{202e}Alias\u{7}  ".into());
            cx.update(|_, app| view.update(app, |d, cx| {
                let room = d.room().unwrap();
                d.peek = Some(PeekState {
                    host: "local".into(), room: room.id.clone(),
                    tab: room.focused_tab().unwrap().metadata_copy(), claim: None,
                });
                d.bridge.enqueue_test(BridgeMessage::TabRenamed {
                    host_id: "local".into(), generation, connection, req_id, tab: Box::new(named),
                });
                cx.notify();
            }));
            flush(cx);
            assert_labels(cx, Some("Alias"));
            assert!(cx.debug_bounds("agent-row-text:local:ses_00000000000000000000000002:Alias").is_some());
            cx.update(|window, app| view.update(app, |d, cx| {
                assert!(d.active_overlay.is_none() && d.rename_input.is_none());
                assert!(d.focus.is_focused(window));
                d.close_peek(false);
                cx.notify();
            }));

            cx.simulate_keystrokes("secondary-shift-r backspace backspace backspace backspace backspace enter");
            let (req_id, name, generation, connection) = request(cx);
            assert_eq!(name, None);
            assert_labels(cx, Some("Alias"));
            cx.update(|_, app| view.update(app, |d, cx| {
                let room = d.room().unwrap();
                d.peek = Some(PeekState {
                    host: "local".into(), room: room.id.clone(),
                    tab: room.focused_tab().unwrap().metadata_copy(), claim: None,
                });
                d.bridge.enqueue_test(BridgeMessage::TabRenamed {
                    host_id: "local".into(), generation, connection, req_id, tab: Box::new(record.clone()),
                });
                cx.notify();
            }));
            flush(cx);
            assert_labels(cx, None);
            assert!(cx.debug_bounds("agent-row-text:local:ses_00000000000000000000000002:룸 1").is_some());
        }

        #[gpui::test]
        fn tab_rename_ignores_cancelled_replies_until_the_catalog_updates(cx: &mut TestAppContext) {
            use crate::{ActiveOverlay, BridgeEvent, BridgeMessage, Catalog, host_bridge::TestRename};

            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let mut room = split_room_rec();
            let target = &mut room.tabs[1];
            let mut reply = target.clone();
            reply.name = Some("First draft".into());

            cx.update(|_, app| view.update(app, |d, cx| {
                connected_terminals(d);
                d.bridge.test_rename = Some(TestRename { generation: 7, ..TestRename::default() });
                cx.notify();
            }));
            cx.simulate_keystrokes("secondary-shift-r");
            cx.simulate_input("First draft");
            click_settings_control(cx, "rename-save");
            click_settings_control(cx, "rename-cancel");
            cx.simulate_keystrokes("secondary-shift-r");
            cx.simulate_input("Second draft");
            click_settings_control(cx, "rename-save");

            let current_req = cx.update(|_, app| {
                let d = view.read(app);
                let bridge = &d.bridge;
                let test = bridge.test_rename.as_ref().unwrap();
                let requests = test.requests.borrow();
                let [(cancelled, first), (current, second)] = requests.as_slice() else {
                    panic!("expected two rename requests");
                };
                assert_ne!(cancelled, current);
                assert_eq!(first.tab_id, reply.id);
                assert_eq!(second.tab_id, reply.id);
                assert_eq!(first.name, reply.name);
                assert_eq!(second.name.as_deref(), Some("Second draft"));

                let late = BridgeMessage::TabRenamed {
                    host_id: "local".into(),
                    generation: test.generation,
                    connection: test.connection(),
                    req_id: *cancelled,
                    tab: Box::new(reply.clone()),
                };
                assert!(bridge.is_current(&late), "only the request ID is stale");
                bridge.enqueue_test(late);

                let prior = TestRename { generation: test.generation - 1, ..TestRename::default() };
                for (generation, connection) in [
                    (prior.generation, test.connection()),
                    (test.generation, prior.connection()),
                ] {
                    let success = BridgeMessage::TabRenamed {
                        host_id: "local".into(),
                        generation,
                        connection: connection.clone(),
                        req_id: *current,
                        tab: Box::new(reply.clone()),
                    };
                    let failure = BridgeMessage::TabRenameFailed {
                        host_id: "local".into(),
                        generation,
                        connection,
                        req_id: *current,
                        message: "stale failure".into(),
                    };
                    assert!(!bridge.is_current(&success));
                    assert!(!bridge.is_current(&failure));
                    bridge.enqueue_test(success);
                    bridge.enqueue_test(failure);
                }
                *current
            });

            let flush = |cx: &mut VisualTestContext| {
                cx.run_until_parked();
                timer.advance_clock(std::time::Duration::from_millis(32));
                cx.run_until_parked();
            };
            let assert_state = |cx: &mut VisualTestContext, alias: Option<&str>| {
                cx.update(|window, app| {
                    let d = view.read(app);
                    assert!(d.focus.is_focused(window));
                    assert!(matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(s))
                        if s.pending_req_id == Some(current_req) && s.saving && s.error.is_none()));
                    assert_eq!(d.rename_input.as_ref().unwrap().read(app).value(), "Second draft");
                    assert_eq!(d.room().unwrap().focused_tab().unwrap().name.as_deref(), alias);
                });
            };
            flush(cx);
            assert_state(cx, None);

            target.name = reply.name;
            let mut catalog = Catalog::empty("local");
            catalog.rooms.push(room);
            cx.update(|_, app| view.read(app).bridge.enqueue_test(BridgeMessage::Host(
                "local".into(),
                None,
                BridgeEvent::CatalogUpdated { conn_id: 1, seq: 1, catalog },
            )));
            flush(cx);
            assert_state(cx, Some("First draft"));
        }

        #[gpui::test]
        fn tab_rename_dismisses_on_disconnect_closing_or_catalog_removal(cx: &mut TestAppContext) {
            use crate::{ActiveOverlay, BridgeEvent, BridgeMessage, Catalog, ConnectionState};
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let mut catalog = Catalog::empty("local");
            let mut room = split_room_rec();
            let id = room.tabs[1].id.clone();
            room.tabs[1].name = Some("From catalog".into());
            catalog.rooms.push(room);
            let catalog_event = |seq, catalog| BridgeMessage::Host(
                "local".into(), None, BridgeEvent::CatalogUpdated { conn_id: 1, seq, catalog },
            );
            let flush = |cx: &mut VisualTestContext| {
                cx.run_until_parked();
                timer.advance_clock(std::time::Duration::from_millis(32));
                cx.run_until_parked();
            };
            cx.update(|_, app| view.update(app, |d, cx| {
                connected_terminals(d);
                d.bridge.enqueue_test(catalog_event(1, catalog.clone()));
                cx.notify();
            }));
            flush(cx);
            cx.simulate_keystrokes("secondary-shift-r enter");
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(matches!(&d.active_overlay, Some(ActiveOverlay::RenameModal(s))
                    if !s.saving && s.error.as_deref() == Some("Cannot rename tab while disconnected.")));
                assert_eq!(d.rename_input.as_ref().unwrap().read(app).value(), "From catalog");
                assert_eq!(d.room().unwrap().focused_tab().unwrap().name.as_deref(), Some("From catalog"));
            });
            cx.simulate_keystrokes("escape");

            for cause in ["disconnect", "closing", "catalog removal"] {
                cx.update(|window, app| view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.open_tab_rename(window, cx);
                    let Some(ActiveOverlay::RenameModal(state)) = &mut d.active_overlay else {
                        panic!("expected rename");
                    };
                    state.saving = true;
                    state.pending_req_id = Some(77);
                    match cause {
                        "disconnect" => d.bridge.enqueue_test(BridgeMessage::Host(
                            "local".into(), None, BridgeEvent::StateChanged(
                                ConnectionState::Disconnected("test disconnected".into()),
                            ),
                        )),
                        "closing" => d.close_focused_tab(window, cx),
                        _ => {
                            let mut removed = catalog.clone();
                            removed.rooms[0].tabs.retain(|t| t.id != id);
                            removed.rooms[0].layout = None;
                            d.bridge.enqueue_test(catalog_event(2, removed));
                        }
                    }
                    cx.notify();
                }));
                flush(cx);
                cx.update(|window, app| {
                    let d = view.read(app);
                    assert!(d.active_overlay.is_none() && d.rename_input.is_none(), "{cause}");
                    assert!(d.focus.is_focused(window));
                    assert!(d.notice.as_deref().is_some_and(|text| text.contains("rename")));
                });
                if cause == "closing" {
                    cx.update(|_, app| view.update(app, |d, _| {
                        let room = d.room_mut().unwrap();
                        room.tabs.iter_mut().find(|tab| tab.id == id).unwrap().closing = false;
                        assert!(room.select_tab_by_id(&id));
                    }));
                }
            }
        }

        pub(crate) fn click_settings_control(cx: &mut VisualTestContext, id: &'static str) {
            let bounds = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        }

        fn offline_settings_desktop(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext) {
            use ddg_agents_update::{UpdateError, UpdateErrorCode};
            let (view, cx) = desktop(cx);
            cx.update(|_, app| view.update(app, |d, _| {
                d.update.controller.paths = Err(UpdateError::new(UpdateErrorCode::InstallDirNotWritable, "offline test fixture"));
            }));
            (view, cx)
        }

        #[gpui::test]
        fn settings_modal_routes_footer_and_preserves_background_selection(cx: &mut TestAppContext) {
            use crate::{ActiveOverlay, update::UpdatePhase};

            let dir = tempfile::tempdir().unwrap();
            let (view, cx) = offline_settings_desktop(cx);
            let selection = cx.update(|_, app| view.update(app, |d, _| {
                d.test_agents_path = Some(dir.path().join("agents.json"));
                (d.active_host_id.clone(), d.active_room_id.clone())
            }));
            cx.run_until_parked();
            assert!(cx.debug_bounds("update-version").is_none());
            assert!(cx.debug_bounds("settings-button-update-dot").is_none());
            assert!(cx.debug_bounds("settings-version-update-dot").is_none());
            click_settings_control(cx, "settings-btn");
            assert!(cx.debug_bounds("settings-modal-panel").is_some());
            assert!(cx.debug_bounds("settings-agent-body").is_some());
            assert!(cx.debug_bounds("agent-overlay-panel").is_none());
            click_settings_control(cx, "settings-tab-machines");
            assert!(cx.debug_bounds("settings-machine-list").is_some());
            cx.update(|_, app| assert!(view.read(app).active_agent_modal().is_none()));
            click_settings_control(cx, "settings-tab-version");
            assert!(cx.debug_bounds("settings-version-body").is_some());
            assert!(cx.debug_bounds("update-modal-panel").is_none());
            cx.update(|_, app| view.update(app, |d, cx| {
                assert_eq!((&d.active_host_id, &d.active_room_id), (&selection.0, &selection.1));
                assert!(matches!(d.update.controller.phase, UpdatePhase::Idle));
                assert!(d.update.controller.active_req_id.is_none());
                d.update.controller.phase = UpdatePhase::Applying("fixture".into());
                assert_eq!(d.update_badge_status(), Some(("Applying", 0xe5c07b)));
                cx.notify();
            }));
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-version-update-dot").is_some());
            click_settings_control(cx, "settings-close");
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.active_overlay.is_none());
                assert!(d.focus.is_focused(window));
            });
            assert!(cx.debug_bounds("settings-button-update-dot").is_some());
            click_settings_control(cx, "add-machine-btn");
            assert!(cx.debug_bounds("machine-modal-panel").is_some());
            cx.update(|_, app| assert!(matches!(view.read(app).active_overlay, Some(ActiveOverlay::MachineModal(_)))));
        }

        #[gpui::test]
        fn settings_modal_draft_lazy_load_save_and_hidden_key_routing(cx: &mut TestAppContext) {
            use crate::{BridgeMessage, PresetDetectionState, agent_modal::{Confirm, Field}, update::UpdatePhase};

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("agents.json");
            let (view, cx) = offline_settings_desktop(cx);
            let (mut inbox, packets) = cx.update(|window, app| view.update(app, |d, cx| {
                d.test_agents_path = Some(path.clone());
                let mut bridge = HostBridge::new(&[]);
                let inbox = bridge.take_inbox();
                d.bridge = bridge;
                let packets = observe_input(d);
                assert!(d.open_update_modal(false, window, cx));
                assert!(d.any_agent_modal().is_none());
                assert!(matches!(d.update.controller.phase, UpdatePhase::Idle));
                assert!(d.update.controller.active_req_id.is_none());
                (inbox, packets)
            }));
            assert!(inbox.try_recv().is_none());
            assert!(!path.exists());
            cx.run_until_parked();
            click_settings_control(cx, "settings-tab-agents");
            let detection = inbox.try_recv().unwrap().message;
            cx.update(|_, app| view.update(app, |d, _| {
                let agent = d.active_agent_modal_mut().unwrap();
                assert!(matches!(agent.detection, PresetDetectionState::Loading));
                agent.add();
                agent.command = "fixture-command".into();
                agent.confirm = Some(Confirm::Delete);
                d.preset_control = Some(crate::PresetControl::Refresh);
            }));
            click_settings_control(cx, "settings-tab-machines");
            cx.update(|_, app| view.update(app, |d, cx| {
                assert!(d.active_agent_modal().is_none());
                assert!(d.any_agent_modal().unwrap().confirm.is_none());
                assert!(d.preset_control.is_none());
                d.apply_bridge_message(detection, &mut inbox, cx);
                assert!(matches!(d.any_agent_modal().unwrap().detection, PresetDetectionState::Unavailable(_)));
            }));
            cx.simulate_keystrokes("tab enter x");
            click_settings_control(cx, "settings-tab-version");
            cx.simulate_keystrokes("tab enter y");
            assert!(!path.exists(), "hidden key events must not save the draft");
            assert!(packets.borrow().is_empty(), "hidden key events must not reach PTY");
            cx.update(|_, app| view.update(app, |d, cx| {
                assert!(d.preset_control.is_none());
                let mut external = d.any_agent_modal().unwrap().config.clone();
                external.agents[0].label = "External edit".into();
                external.agents[0].argv = vec!["external-command".into()];
                external.save(&path, &Default::default()).unwrap();
                d.apply_bridge_message(BridgeMessage::AgentsReloaded(Ok(external)), &mut inbox, cx);
                assert!(d.any_agent_modal().unwrap().conflict);
            }));
            click_settings_control(cx, "settings-tab-agents");
            cx.update(|_, app| view.update(app, |d, _| {
                let agent = d.active_agent_modal().unwrap();
                assert_eq!(agent.command, "fixture-command");
                assert!(agent.conflict);
            }));
            let external = std::fs::read(&path).unwrap();
            cx.simulate_keystrokes("enter");
            assert_eq!(std::fs::read(&path).unwrap(), external);
            cx.update(|_, app| view.update(app, |d, cx| {
                d.save_agent_settings(true);
                cx.notify();
            }));
            cx.run_until_parked();
            assert!(path.exists());
            assert!(cx.debug_bounds("settings-agent-saved").is_some());
            cx.update(|_, app| view.update(app, |d, _| {
                let agent = d.active_agent_modal_mut().unwrap();
                assert!(!agent.conflict);
                agent.field = Field::Command;
            }));
            cx.simulate_keystrokes("x");
            cx.run_until_parked();
            cx.update(|_, app| {
                let draft = view.read(app).active_agent_modal().unwrap();
                assert!(!draft.saved_hint);
                assert!(draft.command.ends_with('x'));
            });
        }

        #[gpui::test]
        fn missing_host_and_both_machine_forms_show_bars_only_for_byte_totals(
            cx: &mut TestAppContext,
        ) {
            use crate::{
                BridgeMessage, ConnectionState, DialErrorKind, HostProfile, HostTransport,
                MachineModal, MachineView, TestState,
            };
            use ddg_agents_transport::{InstallProgressDetail, InstallStep, TransferItem};
            let (view, cx) = offline_settings_desktop(cx);
            let upload = InstallProgress {
                step: InstallStep::Uploading,
                step_index: 4,
                total_steps: Some(5),
                platform: Some("linux-x86_64"),
                detail: InstallProgressDetail::Bytes {
                    item: TransferItem::TerminalServer,
                    item_index: Some((1, 2)),
                    transferred: 7,
                    total: Some(10),
                    finalizing: false,
                },
            };
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut profile = HostProfile::local_default();
                    profile.id = "remote-fixture".into();
                    profile.transport = HostTransport::Ssh {
                        target: "fixture.invalid".into(),
                        port: None,
                        known_hosts_file: None,
                        identity_file: None,
                    };
                    let mut machine = MachineView::new(profile);
                    machine.install_req_id = Some(10);
                    machine.installing_progress = Some(InstallProgress::preparing());
                    machine.conn_state = ConnectionState::HostNotInstalled("fixture".into());
                    d.machines.push(machine);
                    d.active_host_id = "remote-fixture".into();
                    cx.notify();
                })
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("missing-host-install-progress").is_some());
            assert!(cx.debug_bounds("missing-host-install-bar").is_none());
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.machine_mut("remote-fixture").unwrap().installing_progress =
                        Some(upload.clone());
                    cx.notify();
                })
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("missing-host-install-bar").is_some());
            for (inline, status, bar) in [
                (false, "overlay-install-progress", "overlay-install-bar"),
                (true, "inline-install-progress", "inline-install-bar"),
            ] {
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        if inline {
                            assert!(d.open_settings_modal(SettingsTab::Machines, window, cx));
                        }
                        let mut modal = MachineModal::new_add();
                        modal.test_state = TestState::Installing {
                            req_id: 11,
                            progress: InstallProgress::preparing(),
                        };
                        d.open_machine_form(modal, inline, window);
                        cx.notify();
                    })
                });
                cx.run_until_parked();
                assert!(cx.debug_bounds(status).is_some());
                assert!(cx.debug_bounds(bar).is_none());
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let mut inbox = HostBridge::new(&[]).take_inbox();
                        d.apply_bridge_message(
                            BridgeMessage::InstallProgress {
                                req_id: 11,
                                machine_id: None,
                                progress: upload.clone(),
                            },
                            &mut inbox,
                            cx,
                        );
                        cx.notify();
                    })
                });
                cx.run_until_parked();
                assert!(cx.debug_bounds(bar).is_some());
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let mut inbox = HostBridge::new(&[]).take_inbox();
                        d.apply_bridge_message(
                            BridgeMessage::InstallResult {
                                req_id: 11,
                                machine_id: None,
                                result: Err((DialErrorKind::Unavailable, "fixture".into())),
                            },
                            &mut inbox,
                            cx,
                        );
                        assert!(matches!(
                            d.active_machine_modal().unwrap().test_state,
                            TestState::Failed { .. }
                        ));
                        d.dismiss_machine_modal(cx);
                    })
                });
            }
        }

        #[gpui::test]
        fn settings_modal_machine_list_inline_form_and_install_guards(cx: &mut TestAppContext) {
            use crate::{BridgeMessage, HostProfile, HostTransport, MachineView, TestState, update::UpdatePhase};

            let (view, cx) = offline_settings_desktop(cx);
            cx.update(|window, app| view.update(app, |d, cx| {
                assert!(d.open_settings_modal(SettingsTab::Machines, window, cx));
                d.open_machine_editor("local", true, window);
                assert!(d.any_machine_modal().is_none());
                assert!(d.any_agent_modal().is_none());
            }));
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-machine-local").is_some());
            assert!(cx.debug_bounds("settings-edit-machine-local").is_none());
            cx.update(|_, app| view.update(app, |d, cx| {
                let mut remote = HostProfile::local_default();
                remote.id = "fixture-remote".into();
                remote.transport = HostTransport::Ssh {
                    target: "user@fixture.invalid".into(), port: None,
                    known_hosts_file: None, identity_file: None,
                };
                d.machines.push(MachineView::new(remote));
                cx.notify();
            }));
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-machine-local").unwrap().center().y
                < cx.debug_bounds("settings-machine-fixture-remote").unwrap().center().y);
            click_settings_control(cx, "settings-add-machine");
            assert!(cx.debug_bounds("settings-machine-back").is_some());
            assert!(cx.debug_bounds("machine-modal-panel").is_none());
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(cx.debug_bounds("settings-machine-list").is_some());
            click_settings_control(cx, "settings-edit-machine-fixture-remote");
            cx.update(|_, app| assert_eq!(view.read(app).active_machine_modal().unwrap().editing_id.as_deref(), Some("fixture-remote")));
            click_settings_control(cx, "m-cancel");
            assert!(cx.debug_bounds("settings-machine-list").is_some());
            click_settings_control(cx, "settings-edit-machine-fixture-remote");
            cx.update(|window, app| view.update(app, |d, cx| {
                let mut inbox = HostBridge::new(&[]).take_inbox();
                d.active_machine_modal_mut().unwrap().test_state = TestState::Running { req_id: 41 };
                assert!(d.open_update_modal(false, window, cx));
                assert!(d.active_machine_modal().is_none());
                d.apply_bridge_message(BridgeMessage::DiscoveredCandidates {
                    ssh_hosts: vec!["fixture".into()], docker_containers: vec![],
                }, &mut inbox, cx);
                assert_eq!(d.any_machine_modal().unwrap().ssh_candidates, ["fixture"]);
                d.apply_bridge_message(BridgeMessage::TestConnectionResult { req_id: 40, result: Ok("stale".into()) }, &mut inbox, cx);
                assert!(matches!(d.any_machine_modal().unwrap().test_state, TestState::Running { req_id: 41 }));
                d.apply_bridge_message(BridgeMessage::TestConnectionResult { req_id: 41, result: Ok("fixture".into()) }, &mut inbox, cx);
                d.switch_settings_tab(SettingsTab::Machines);
                assert!(matches!(d.active_machine_modal().unwrap().test_state, TestState::Success { .. }));
                d.active_machine_modal_mut().unwrap().test_state = TestState::Installing { req_id: 42, progress: InstallProgress::preparing() };
                d.dismiss_machine_modal(cx);
                d.close_settings_modal(window, cx);
                d.switch_settings_tab(SettingsTab::Agents);
                if d.open_update_modal(false, window, cx) {
                    panic!("menu path must not open Version or start a check");
                }
                d.check_updates(false);
                assert!(matches!(d.update.controller.phase, UpdatePhase::Idle));
                assert!(d.update.controller.active_req_id.is_none());
                assert_eq!(d.settings_modal().unwrap().tab, SettingsTab::Machines);
                assert!(d.active_machine_modal().unwrap().is_installing());
                cx.notify();
            }));
            cx.run_until_parked();
            // Hit the old button positions: GPUI retains debug bounds across frames.
            click_settings_control(cx, "settings-machine-back");
            click_settings_control(cx, "settings-tab-version");
            cx.simulate_keystrokes("escape enter");
            cx.update(|_, app| view.update(app, |d, cx| {
                assert!(d.active_machine_modal().unwrap().is_installing());
                let mut inbox = HostBridge::new(&[]).take_inbox();
                let progress = InstallProgress { step_index: 1, step: ddg_agents_transport::InstallStep::VerifyingIdentity, ..InstallProgress::preparing() };
                d.apply_bridge_message(BridgeMessage::InstallProgress {
                    req_id: 41, machine_id: None, progress: progress.clone(),
                }, &mut inbox, cx);
                assert_eq!(d.any_machine_modal().unwrap().test_state, TestState::Installing { req_id: 42, progress: InstallProgress::preparing() });
                d.apply_bridge_message(BridgeMessage::InstallProgress {
                    req_id: 42, machine_id: None, progress: progress.clone(),
                }, &mut inbox, cx);
                assert_eq!(d.any_machine_modal().unwrap().test_state, TestState::Installing { req_id: 42, progress });
                d.apply_bridge_message(BridgeMessage::InstallResult {
                    req_id: 42, machine_id: None, result: Ok("fixture".into()),
                }, &mut inbox, cx);
                assert!(matches!(d.active_machine_modal().unwrap().test_state, TestState::Success { .. }));
                cx.notify();
            }));
            click_settings_control(cx, "settings-machine-back");
            assert!(cx.debug_bounds("settings-machine-list").is_some());
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.update(|_, app| assert!(view.read(app).active_overlay.is_none()));
        }

        #[gpui::test]
        fn settings_modal_rejects_saving_removed_or_now_local_machine(cx: &mut TestAppContext) {
            use crate::{HostProfile, HostTransport, MachineView};

            let (view, cx) = offline_settings_desktop(cx);
            cx.update(|window, app| view.update(app, |d, cx| {
                let mut profile = HostProfile::local_default();
                profile.id = "fixture-remote".into();
                profile.transport = HostTransport::Ssh {
                    target: "fixture.invalid".into(),
                    port: None,
                    known_hosts_file: None,
                    identity_file: None,
                };
                d.machines.push(MachineView::new(profile.clone()));
                assert!(d.open_settings_modal(SettingsTab::Machines, window, cx));
                d.open_machine_editor(&profile.id, true, window);
                d.switch_settings_tab(SettingsTab::Version);

                let removed = d.machines.pop().unwrap();
                assert_eq!(removed.profile.id, profile.id);
                d.switch_settings_tab(SettingsTab::Machines);
                d.save_machine_modal(cx);
                assert!(d.machine(&profile.id).is_none());
                assert!(d.active_machine_modal().unwrap().error.is_some());

                profile.transport = HostTransport::Local { sock_path: Some("/fixture.sock".into()) };
                d.machines.push(MachineView::new(profile.clone()));
                d.active_machine_modal_mut().unwrap().error = None;
                d.save_machine_modal(cx);
                assert_eq!(d.machine(&profile.id).unwrap().profile, profile);
                assert!(d.active_machine_modal().unwrap().error.is_some());
            }));
        }

        #[gpui::test]
        fn settings_modal_version_confirmation_is_click_only(cx: &mut TestAppContext) {
            use crate::update::UpdatePhase;

            let (view, cx) = offline_settings_desktop(cx);
            cx.update(|window, app| view.update(app, |d, cx| {
                d.update.controller.rollback_version = Some("0.0.1".into());
                assert!(d.open_update_modal(false, window, cx));
                assert_eq!(d.update.controller.current_version, env!("CARGO_PKG_VERSION"));
            }));
            cx.run_until_parked();
            click_settings_control(cx, "settings-update-rollback");
            assert!(cx.debug_bounds("settings-update-confirmation").is_some());
            cx.simulate_keystrokes("enter");
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.active_update_modal().unwrap().has_confirmation());
                assert!(d.update.controller.active_req_id.is_none());
                assert!(matches!(d.update.controller.phase, UpdatePhase::Idle));
            });
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.update(|_, app| assert!(!view.read(app).active_update_modal().unwrap().has_confirmation()));
            assert!(cx.debug_bounds("settings-modal-panel").is_some());
            click_settings_control(cx, "settings-update-rollback");
            click_settings_control(cx, "settings-tab-machines");
            click_settings_control(cx, "settings-tab-version");
            cx.update(|_, app| assert!(!view.read(app).active_update_modal().unwrap().has_confirmation()));
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.update(|_, app| assert!(view.read(app).active_overlay.is_none()));
        }

        #[gpui::test]
        fn preset_keyboard_switch_refresh_and_reopen_reject_stale_answers(cx: &mut TestAppContext) {
            use super::super::{
                ActiveOverlay, AgentSettingsModal, MachineView, PresetControl, PresetDetectionState,
            };
            use crate::{HostProfile, agent_modal::Field};
            use gpui::{Keystroke, Modifiers};

            let dir = tempfile::tempdir().unwrap();
            let (view, cx) = desktop(cx);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    let mut bridge = HostBridge::new(&[]);
                    let mut inbox = bridge.take_inbox();
                    d.bridge = bridge;
                    let mut remote = HostProfile::local_default();
                    remote.id = "remote".into();
                    d.machines.push(MachineView::new(remote));
                    let path = dir.path().join("agents.json");
                    let open = |d: &mut Desktop| {
                        let mut settings = SettingsModal::new(SettingsTab::Agents);
                        settings.agent = Some(AgentSettingsModal::load(path.clone()));
                        d.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(settings)));
                    };
                    let key = |key: &str| Keystroke {
                        key: key.into(),
                        key_char: None,
                        modifiers: Modifiers::default(),
                    };
                    open(d);
                    d.active_agent_modal_mut().unwrap().host = Some("override".into());
                    d.request_preset_detection("local".into());
                    let old_host = inbox.try_recv().unwrap().message;
                    assert!(d.handle_preset_key(&key("tab"), window));
                    assert_eq!(d.preset_control, Some(PresetControl::Machine));
                    assert!(d.handle_preset_key(&key("right"), window));
                    let before_refresh = inbox.try_recv().unwrap().message;
                    assert_eq!(d.active_agent_modal().unwrap().detect_host, "remote");
                    assert_eq!(d.active_agent_modal().unwrap().host.as_deref(), Some("override"));
                    assert!(d.handle_preset_key(&key("tab"), window));
                    assert_eq!(d.preset_control, Some(PresetControl::Refresh));
                    assert!(d.handle_preset_key(&key("enter"), window));
                    let before_close = inbox.try_recv().unwrap().message;
                    d.close_settings_modal(window, cx);
                    open(d);
                    d.request_preset_detection("remote".into());
                    let current = inbox.try_recv().unwrap().message;
                    for stale in [old_host, before_refresh, before_close] {
                        assert!(d.bridge.is_current(&stale), "request guard must reject it");
                        d.apply_bridge_message(stale, &mut inbox, cx);
                        assert_eq!(d.active_agent_modal().unwrap().detection, PresetDetectionState::Loading);
                    }
                    d.apply_bridge_message(current, &mut inbox, cx);
                    let modal = d.active_agent_modal().unwrap();
                    assert!(matches!(modal.detection, PresetDetectionState::Unavailable(_)));
                    assert!(modal.field == Field::Id);
                    assert!(!path.exists(), "navigation and detection must not save the draft");
                });
            });
        }

        fn test_tab<'a>(d: &'a Desktop, id: &str) -> &'a TabView {
            d.room()
                .unwrap()
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .unwrap()
        }

        pub(crate) fn connected_terminals(d: &mut Desktop) {
            use super::super::{ConnectionState, ControlMode, Vt};
            d.machines[0].conn_state = ConnectionState::Connected {
                host_id: "local".into(),
                conn_id: 1,
                features: vec![],
            };
            d.machines[0].catalog_seq.get_or_insert(0);
            for (i, tab) in d.room_mut().unwrap().tabs.iter_mut().enumerate() {
                tab.channel = Some(10 + i as u32);
                tab.mode = ControlMode::Readonly;
                tab.vt = Some(Vt::new(80, 24).unwrap());
            }
        }

        pub(crate) fn observe_input(d: &mut Desktop) -> std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>> {
            let bytes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let sink = bytes.clone();
            d.test_input_sink = Some(Box::new(move |host, channel, packet| {
                assert_eq!((host, channel), ("local", 11));
                sink.borrow_mut().push(packet.to_vec());
            }));
            bytes
        }


        mod tab_add_menu {
            use super::{connected_terminals, desktop, observe_input};
            use crate::tests::{room_rec, tab_rec};
            use crate::{
                ActiveOverlay, BridgeMessage, ConnectionState, ControlMode, Desktop, ExecutorSpec,
                ExternalInputIndicator, HostProfile, HostTransport,
                LaunchTarget, MachineView, PaneNode, PeekState, RoomView, SettingsTab,
                TabAddMenuItemId, TabView, TestLaunchRequest, UiScale,
            };
            use ddg_agents_transport::agent::{AgentHostOverride, AgentProfile, AgentsConfig};
            use gpui::{
                Bounds, Entity, EntityInputHandler, KeyDownEvent, Keystroke, Modifiers,
                MouseButton, Pixels, TestAppContext, VisualTestContext, point, px, size,
            };
            use std::time::{Duration, Instant};

            const PRIMARY: &str = if cfg!(target_os = "macos") {
                "cmd"
            } else {
                "ctrl"
            };
            const SETTINGS: &str = if cfg!(target_os = "macos") {
                "cmd-,"
            } else {
                "ctrl-shift-,"
            };

            fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
                cx.debug_bounds(selector)
                    .unwrap_or_else(|| panic!("missing {selector}"))
            }

            fn click(cx: &mut VisualTestContext, selector: &'static str) {
                let position = bounds(cx, selector).center();
                cx.simulate_click(position, Modifiers::none());
                cx.run_until_parked();
            }

            fn event(key: &str, is_held: bool) -> KeyDownEvent {
                KeyDownEvent {
                    keystroke: Keystroke::parse(key).unwrap(),
                    is_held,
                }
            }

            fn primary(cx: &mut VisualTestContext, key: &str) {
                cx.simulate_keystrokes(&format!("{PRIMARY}-{key}"));
            }

            fn profiles(ids: &[&str]) -> AgentsConfig {
                AgentsConfig {
                    default_agent_id: ids.first().map(|id| (*id).into()),
                    agents: ids
                        .iter()
                        .map(|&id| AgentProfile {
                            id: id.into(),
                            label: format!("Agent {id}"),
                            argv: vec![format!("run-{id}")],
                            default_cwd: None,
                            env: Default::default(),
                            icon: None,
                            host_overrides: Default::default(),
                        })
                        .collect(),
                    ..Default::default()
                }
            }

            fn fixture(cx: &mut TestAppContext) -> (Entity<Desktop>, &mut VisualTestContext) {
                let (view, cx) = desktop(cx);
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        connected_terminals(d);
                        d.room_mut().unwrap().focused_tab_mut().unwrap().mode =
                            ControlMode::Control;
                        d.focus_ctl.window_active = true;
                        d.focus.focus(window);
                        d.agents = profiles(&["alpha", "beta"]);
                        cx.notify();
                    })
                });
                cx.run_until_parked();
                (view, cx)
            }

            #[track_caller]
            fn assert_closed(cx: &mut VisualTestContext, view: &Entity<Desktop>) {
                // GPUI 0.2.2 retains old debug bounds when an element disappears.
                cx.update(|window, app| {
                    let d = view.read(app);
                    assert!(d.active_overlay.is_none());
                    assert!(d.terminal_has_keyboard());
                    assert!(d.focus.is_focused(window));
                });
            }

            fn add_remote(d: &mut Desktop) {
                let mut remote = MachineView::new(HostProfile {
                    id: "remote".into(),
                    label: "Test remote".into(),
                    transport: HostTransport::Ssh {
                        target: "ssh.invalid".into(),
                        port: None,
                        known_hosts_file: None,
                        identity_file: None,
                    },
                    expected_host_id: None,
                });
                remote.conn_state = ConnectionState::Connected {
                    host_id: "remote-runtime".into(),
                    conn_id: 1,
                    features: vec![],
                };
                remote.catalog_seq = Some(0);
                let record = room_rec(9, vec![tab_rec(92, true)]);
                remote.rooms.push(RoomView::from_record(
                    &record,
                    vec![TabView::from_record(&record.tabs[0], (80, 24))],
                ));
                d.machines.push(remote);
            }

            fn extend_room(d: &mut Desktop, len: usize) {
                let room = d.room_mut().unwrap();
                for i in room.tabs.len()..len {
                    let mut record = tab_rec(100 + i as u32, true);
                    record.title = "A long terminal title to force tab scrolling".into();
                    room.layout.groups.push(PaneNode::Leaf {
                        tab_id: record.id.clone(),
                    });
                    room.tabs.push(TabView::from_record(&record, (80, 24)));
                }
                room.server_layout = room.layout.clone();
            }

            #[gpui::test]
            fn hl_menu_01_trigger_and_dismissal(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                let before = cx.update(|_, app| {
                    let d = view.read(app);
                    d.room().unwrap().focused_tab_id().unwrap().to_owned()
                });
                let packets = cx.update(|_, app| {
                    view.update(app, |d, _| {
                        observe_input(d)
                    })
                });
                assert!(cx.debug_bounds("tab-agent-launch").is_none());
                let add = bounds(cx, "add");
                click(cx, "add");
                assert!(cx.debug_bounds("tab-add-menu-panel").is_some());
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(d.test_launch_requests.is_empty());
                    assert!(!d.terminal_has_keyboard());
                    assert_eq!(d.tab_add_anchor.get(), Some(add));
                });
                let agent = bounds(cx, "tab-add-agent:beta").center();
                cx.simulate_mouse_move(agent, None, Modifiers::none());
                cx.update(|_, app| {
                    let Some(ActiveOverlay::TabAddMenu(menu)) = &view.read(app).active_overlay else { panic!() };
                    assert_eq!(menu.selected, Some(TabAddMenuItemId::Agent("beta".into())));
                });
                // A click inside the panel but outside a row must not dismiss the menu.
                let panel = bounds(cx, "tab-add-menu-panel");
                cx.simulate_click(
                    point(panel.left() + px(2.), panel.center().y),
                    Modifiers::none(),
                );
                cx.update(|_, app| assert!(matches!(view.read(app).active_overlay, Some(ActiveOverlay::TabAddMenu(_)))));
                click(cx, "add");
                assert_closed(cx, &view);
                click(cx, "add");
                cx.simulate_keystrokes("escape");
                assert_closed(cx, &view);
                click(cx, "add");
                let outside = bounds(cx, super::RIGHT).center();
                cx.simulate_mouse_down(outside, MouseButton::Left, Modifiers::none());
                cx.run_until_parked();
                assert_closed(cx, &view);
                cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
                assert_closed(cx, &view);
                assert!(packets.borrow().is_empty());
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(before.as_str()));
                    assert!(d.test_launch_requests.is_empty());
                });
            }

            #[gpui::test]
            fn hl_menu_02_shell_equivalence(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        d.agents = AgentsConfig::default();
                        cx.notify();
                    })
                });
                click(cx, "add");
                click(cx, "tab-add-terminal");
                assert_closed(cx, &view);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        d.agent_error = Some("invalid fixture".into());
                        cx.notify();
                    })
                });
                click(cx, "add");
                cx.simulate_keystrokes("enter");
                assert_closed(cx, &view);
                click(cx, "add");
                let shortcut = format!("{PRIMARY}-t");
                cx.simulate_event(event(&shortcut, true));
                assert!(cx.debug_bounds("tab-add-menu-panel").is_some());
                primary(cx, "t");
                assert_closed(cx, &view);
                cx.simulate_event(event(&shortcut, true));
                primary(cx, "t");
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let expected = TestLaunchRequest::ShellTab(
                            "local".into(),
                            d.active_room_id.clone().unwrap(),
                            Some(tab_rec(2, true).id),
                            d.layout.viewport_grid,
                        );
                        assert_eq!(d.test_launch_requests.len(), 4);
                        assert!(
                            d.test_launch_requests
                                .iter()
                                .all(|request| *request == expected)
                        );
                        d.active_room_id = None;
                        d.test_launch_requests.clear();
                        cx.notify();
                    })
                });
                primary(cx, "t");
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert_eq!(
                        d.test_launch_requests,
                        [TestLaunchRequest::ShellRoom(
                            "local".into(),
                            d.layout.viewport_grid
                        )]
                    );
                });
            }

            #[gpui::test]
            fn new_tab_tracks_split_focus_and_closing_fallback(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let record = crate::tests::split_room_rec();
                        let room_id = record.id.clone();
                        let left = record.tabs[1].id.clone();
                        let right = record.tabs[2].id.clone();
                        let mut catalog = crate::Catalog::empty("local");
                        catalog.rooms.push(record);
                        d.apply_catalog("local", 1, 1, catalog, cx);
                        d.layout.viewport_grid = (80, 24);
                        for id in [left, right] {
                            assert!(d.room_mut().unwrap().select_tab_by_id(&id));
                            d.add_tab();
                            assert_eq!(
                                d.test_launch_requests.pop(),
                                Some(TestLaunchRequest::ShellTab(
                                    "local".into(), room_id.clone(), Some(id), (80, 24),
                                ))
                            );
                        }

                        for tab in &mut d.room_mut().unwrap().tabs {
                            tab.closing = true;
                        }
                        d.add_tab();
                        assert_eq!(d.test_launch_requests.pop(), Some(TestLaunchRequest::ShellRoom(
                            "local".into(), (80, 24),
                        )));
                    })
                });
            }

            #[gpui::test]
            fn hl_menu_03_launch_target_and_overrides(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        add_remote(d);
                        for (host, command, cwd) in [
                            ("local", "local-command", "/local-cwd"),
                            ("remote", "remote-command", "/remote-cwd"),
                        ] {
                            d.agents.agents[0].host_overrides.insert(
                                host.into(),
                                AgentHostOverride {
                                    argv: Some(vec![command.into(), "--once".into()]),
                                    cwd: Some(cwd.into()),
                                    env: Default::default(),
                                },
                            );
                        }
                        cx.notify();
                    })
                });

                for (host, command, cwd, mouse) in [
                    ("local", "local-command", Some("/local-cwd"), true),
                    ("remote", "remote-command", Some("/remote-cwd"), false),
                    ("remote", "remote-command", None, true),
                ] {
                    let room = cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            let room = d.machine(host).unwrap().rooms[0].id.clone();
                            d.active_host_id = host.into();
                            d.active_room_id = Some(room.clone());
                            if cwd.is_none() {
                                d.agents.agents[0].host_overrides.get_mut(host).unwrap().cwd = None;
                            }
                            d.test_launch_requests.clear();
                            cx.notify();
                            room
                        })
                    });
                    click(cx, "add");
                    if mouse {
                        click(cx, "tab-add-agent:alpha");
                    } else {
                        cx.simulate_keystrokes("1");
                    }
                    assert_closed(cx, &view);
                    cx.update(|_, app| {
                        let d = view.read(app);
                        let [TestLaunchRequest::Agent(target_host, target, id, resolved)] =
                            d.test_launch_requests.as_slice()
                        else {
                            panic!("expected one agent dispatch: {:?}", d.test_launch_requests);
                        };
                        assert_eq!((target_host.as_str(), id.as_str()), (host, "alpha"));
                        assert_eq!(target, &LaunchTarget::Tab(room));
                        assert_eq!(resolved.cwd.as_deref(), cwd);
                        assert_eq!(
                            resolved.executor,
                            ExecutorSpec::Command {
                                argv: vec![command.into(), "--once".into()],
                                env: Default::default(),
                            }
                        );
                    });
                }
            }

            #[gpui::test]
            fn hl_menu_04_capacity_offline_and_picker(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        add_remote(d);
                        extend_room(d, 15);
                        cx.notify();
                    })
                });
                click(cx, "add");
                assert!(cx.debug_bounds("tab-add-hint:1").is_some());
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        extend_room(d, 16);
                        let room = d.room().unwrap();
                        assert_eq!(
                            room.projected_groups().len(),
                            15,
                            "one header contains a split"
                        );
                        cx.notify();
                    })
                });
                cx.run_until_parked();

                {
                    assert!(cx.debug_bounds("tab-add-hint:Full (16/16)").is_some());
                    cx.update(|_, app| {
                        let Some(ActiveOverlay::TabAddMenu(menu)) = &view.read(app).active_overlay else { panic!() };
                        assert!(menu.presented_rows.iter().all(|row| row.digit.is_none()));
                    });
                    click(cx, "tab-add-terminal");
                    click(cx, "tab-add-agent:alpha");
                    cx.simulate_keystrokes("1");
                    cx.update(|_, app| {
                        let d = view.read(app);
                        assert!(d.test_launch_requests.is_empty());
                        assert!(matches!(
                            d.active_overlay,
                            Some(ActiveOverlay::TabAddMenu(_))
                        ));
                    });
                    primary(cx, "t");
                    assert_closed(cx, &view);
                    click(cx, "add");
                    click(cx, "tab-add-more");
                    assert!(cx.debug_bounds("agent-overlay-panel").is_some());
                    for (location, target) in
                        [(2, LaunchTarget::Room), (3, LaunchTarget::Background)]
                    {
                        let selection = cx.update(|_, app| {
                            view.update(app, |d, cx| {
                                assert_eq!(
                                    d.launch_target("remote", location),
                                    Some(target.clone())
                                );
                                let Some(ActiveOverlay::AgentLauncher(launcher)) =
                                    &mut d.active_overlay
                                else {
                                    panic!("expected picker")
                                };
                                launcher.host = "remote".into();
                                launcher.target = location;
                                cx.notify();
                                (d.active_host_id.clone(), d.active_room_id.clone())
                            })
                        });
                        cx.simulate_keystrokes("enter");
                        cx.update(|_, app| {
                            view.update(app, |d, _| {
                                assert_eq!(
                                    (d.active_host_id.clone(), d.active_room_id.clone()),
                                    selection
                                );
                                let [TestLaunchRequest::Agent(host, actual, id, _)] =
                                    d.test_launch_requests.as_slice()
                                else {
                                    panic!("expected one launch")
                                };
                                assert_eq!(
                                    (host.as_str(), actual, id.as_str()),
                                    ("remote", &target, "alpha")
                                );
                                d.test_launch_requests.clear();
                            })
                        });
                        if location == 2 {
                            primary(cx, "shift-p");
                        }
                    }
                    cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            d.machines[0].conn_state = ConnectionState::Disconnected("test".into());
                            cx.notify();
                        })
                    });
                    cx.update(|window, app| {
                        window.refresh();
                        window.draw(app).clear();
                    });
                    assert_closed(cx, &view);
                    cx.update(|_, app| assert!(!view.read(app).show_tab_controls()));
                    assert!(cx.debug_bounds("offline-machine-placeholder").is_some());
                }
            }

            #[gpui::test]
            fn hl_menu_05_stale_state_never_retargets(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                let dir = tempfile::tempdir().unwrap();
                let agents_path = dir.path().join("agents.json");
                let ui_path = dir.path().join("ui.json");
                let before = cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        d.agents.save(&agents_path, &Default::default()).unwrap();
                        d.test_agents_path = Some(agents_path.clone());
                        d.scale.ui_prefs_path = Some(ui_path.clone());
                        add_remote(d);
                        cx.notify();
                        std::fs::read(&agents_path).unwrap()
                    })
                });

                click(cx, "add");
                cx.simulate_keystrokes("down");
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        let mut bridge = crate::HostBridge::new(&[]);
                        let mut inbox = bridge.take_inbox();
                        d.bridge = bridge;
                        // Keep reload and input in the same frame, before the stored presentation changes.
                        d.apply_bridge_message(
                            BridgeMessage::AgentsReloaded(Ok(profiles(&["beta", "alpha"]))),
                            &mut inbox,
                            cx,
                        );
                        d.key(&event("1", false), window, cx);
                        assert!(
                            d.test_launch_requests.is_empty(),
                            "stale 1 must not select the new default"
                        );
                        let Some(ActiveOverlay::TabAddMenu(menu)) = &d.active_overlay else {
                            panic!()
                        };
                        assert_eq!(menu.selected, Some(TabAddMenuItemId::Agent("alpha".into())));
                        d.apply_bridge_message(
                            BridgeMessage::AgentsReloaded(Ok(profiles(&["beta"]))),
                            &mut inbox,
                            cx,
                        );
                        d.key(&event("enter", false), window, cx);
                        assert!(
                            d.test_launch_requests.is_empty(),
                            "stale Enter must not select Terminal"
                        );
                        d.activate_tab_add_item(
                            TabAddMenuItemId::Agent("alpha".into()),
                            window,
                            cx,
                        );
                        assert!(
                            d.test_launch_requests.is_empty(),
                            "stale click must not launch a deleted profile"
                        );
                    })
                });

                for invalid in ["offline", "host", "room", "closing"] {
                    click(cx, "add");
                    cx.update(|window, app| {
                        view.update(app, |d, cx| {
                            let local_room = d.active_room_id.clone();
                            let connected = d.machines[0].conn_state.clone();
                            match invalid {
                                "offline" => {
                                    d.machines[0].conn_state =
                                        ConnectionState::Disconnected("test".into());
                                    d.key(&event("1", false), window, cx);
                                    assert!(d.active_overlay.is_none());
                                }
                                "host" => {
                                    d.active_host_id = "remote".into();
                                    d.active_room_id = Some(d.machines[1].rooms[0].id.clone());
                                }
                                "room" => d.active_room_id = None,
                                "closing" => d
                                    .room_mut()
                                    .unwrap()
                                    .tabs
                                    .iter_mut()
                                    .for_each(|tab| tab.closing = true),
                                _ => unreachable!(),
                            }
                            d.key(&event(&format!("{PRIMARY}-t"), false), window, cx);
                            assert!(
                                d.test_launch_requests.is_empty(),
                                "invalid {invalid} must not fall back"
                            );
                            assert!(d.active_overlay.is_none());
                            d.active_host_id = "local".into();
                            d.active_room_id = local_room;
                            d.machines[0].conn_state = connected;
                            d.room_mut()
                                .unwrap()
                                .tabs
                                .iter_mut()
                                .for_each(|tab| tab.closing = false);
                            cx.notify();
                        })
                    });
                    assert_closed(cx, &view);
                }
                assert_eq!(std::fs::read(&agents_path).unwrap(), before);
                assert!(!ui_path.exists());
            }

            #[gpui::test]
            fn hl_menu_06_input_ownership_and_legacy_keys(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                let dir = tempfile::tempdir().unwrap();
                let (packets, stale_ime) = cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        d.test_agents_path = Some(dir.path().join("agents.json"));
                        (
                            observe_input(d),
                            d.prepare_terminal_input(window, cx).unwrap(),
                        )
                    })
                });
                click(cx, "add");
                cx.update(|window, app| {
                    stale_ime.update(app, |ime, cx| {
                        ime.replace_text_in_range(None, "stale", window, cx)
                    });
                    view.update(app, |d, cx| {
                        assert!(d.control_target().is_none());
                        assert!(d.file_drop_blocked());
                        assert!(d.terminal_input.is_none());
                        let id = d.room().unwrap().focused_tab_id().unwrap().to_owned();
                        d.handle_file_drop(&id, &["/tmp/file".into()], window, cx);
                    });
                });
                cx.simulate_keystrokes("x tab 0 9");
                for key in ["=", "-", "0", "v", "1", "n", "shift-t", "shift-n"] {
                    primary(cx, key);
                }
                cx.simulate_input("99");
                for key in [
                    "enter",
                    "1",
                    "escape",
                    SETTINGS,
                    &format!("{PRIMARY}-shift-p"),
                ] {
                    cx.simulate_event(event(key, true));
                }
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(matches!(
                        d.active_overlay,
                        Some(ActiveOverlay::TabAddMenu(_))
                    ));
                    assert!(d.test_launch_requests.is_empty());
                    assert_eq!(d.scale.current.percent(), 100);
                });
                assert!(packets.borrow().is_empty());

                primary(cx, "shift-p");
                assert!(cx.debug_bounds("agent-overlay-panel").is_some());
                cx.simulate_event(event(&format!("{PRIMARY}-shift-p"), true));
                assert!(cx.debug_bounds("agent-overlay-panel").is_some());
                cx.simulate_keystrokes("7");
                cx.update(|_, app| {
                    let Some(ActiveOverlay::AgentLauncher(picker)) = &view.read(app).active_overlay
                    else {
                        panic!()
                    };
                    assert_eq!(picker.filter, "7");
                });
                cx.simulate_keystrokes("backspace");
                primary(cx, "1");
                assert_closed(cx, &view);
                cx.simulate_event(event("9", true));
                cx.simulate_keystrokes("7");
                assert_eq!(*packets.borrow(), [b"7".to_vec()]);

                click(cx, "add");
                cx.simulate_keystrokes(SETTINGS);
                cx.simulate_event(event(SETTINGS, true));
                cx.update(|_, app| {
                    assert_eq!(
                        view.read(app).settings_modal().unwrap().tab,
                        SettingsTab::Agents
                    )
                });
                cx.simulate_keystrokes("escape");
                assert_closed(cx, &view);

                primary(cx, "1");
                cx.update(|_, app| assert_eq!(view.read(app).room().unwrap().selected_group, 0));
                primary(cx, "2");
                cx.update(|_, app| assert_eq!(view.read(app).room().unwrap().selected_group, 1));
                for key in ["t", "n", "shift-t", "shift-n"] {
                    primary(cx, key);
                }
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(matches!(
                        d.test_launch_requests.as_slice(),
                        [
                            TestLaunchRequest::Agent(_, LaunchTarget::Tab(_), _, _),
                            TestLaunchRequest::ShellTab(..),
                            TestLaunchRequest::ShellRoom(..),
                            TestLaunchRequest::Agent(_, LaunchTarget::Tab(_), _, _),
                            TestLaunchRequest::Agent(_, LaunchTarget::Room, _, _),
                        ]
                    ));
                });
                let divider = bounds(cx, "pane-divider-0").center();
                cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
                cx.simulate_mouse_move(
                    point(divider.x + px(20.), divider.y),
                    MouseButton::Left,
                    Modifiers::none(),
                );
                cx.simulate_mouse_up(
                    point(divider.x + px(20.), divider.y),
                    MouseButton::Left,
                    Modifiers::none(),
                );
                let moved = bounds(cx, "pane-divider-0").center();
                assert!(moved.x > divider.x);
                primary(cx, "shift-enter");
                cx.update(|_, app| assert!(view.read(app).room().unwrap().zoomed_tab_id.is_some()));
                primary(cx, "shift-enter");
                cx.update(|_, app| assert!(view.read(app).room().unwrap().zoomed_tab_id.is_none()));
                primary(cx, "=");
                cx.update(|_, app| assert_eq!(view.read(app).scale.current.percent(), 110));
            }

            #[gpui::test]
            fn hl_menu_07_layout_and_hidden_contexts(cx: &mut TestAppContext) {
                let (view, cx) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        extend_room(d, 15);
                        d.agents = profiles(&[]);
                        d.agents.agents = (0..128)
                            .map(|i| profiles(&[&format!("a{i:03}")]).agents.remove(0))
                            .collect();
                        d.agents.default_agent_id = Some("a000".into());
                        let (host, tab, run_generation) = d.active_tab_key().unwrap();
                        d.external_input_indicator = Some(ExternalInputIndicator {
                            host_id: host.into(),
                            tab_id: tab.into(),
                            run_generation,
                            label: "External input from a long-named test client".into(),
                            expires_at: Instant::now() + Duration::from_secs(60),
                        });
                        cx.notify();
                    })
                });

                for (percent, width, height) in [
                    (50, 435., 340.),
                    (100, 620., 420.),
                    (200, 800., 560.),
                    (200, 350., 198.), // The fixed sections cannot fit without panel scrolling.
                ] {
                    cx.simulate_resize(size(px(width), px(height)));
                    cx.update(|window, app| {
                        view.update(app, |d, cx| {
                            d.apply_ui_scale(UiScale::from_percent(percent), window, cx);
                            cx.notify();
                        })
                    });
                    cx.run_until_parked();
                    let grid = cx.update(|_, app| {
                        let d = view.read(app);
                        (d.layout.canvas, d.layout.viewport_grid)
                    });
                    let controls = bounds(cx, "tab-bar-controls");
                    let external = bounds(cx, "tab-bar-external-input");
                    let zoom = bounds(cx, "global-ui-zoom-reset");
                    let add = bounds(cx, "add");
                    assert!(controls.right() <= external.left());
                    assert!(external.right() <= zoom.left());
                    assert!(zoom.right() <= add.left());
                    assert!(add.right() <= px(width), "{percent}% at {width}: add {add:?}");
                    click(cx, "add");
                    let panel = bounds(cx, "tab-add-menu-panel");
                    assert!(panel.left() >= px(0.) && panel.right() <= px(width));
                    assert!(panel.top() >= px(0.) && panel.bottom() <= px(height));
                    cx.update(|_, app| {
                        let d = view.read(app);
                        assert_eq!((d.layout.canvas, d.layout.viewport_grid), grid);
                    });
                    cx.simulate_keystrokes("end up up up");
                    let last = bounds(cx, "tab-add-agent:a127");
                    let list = bounds(cx, "tab-add-menu-agents");
                    assert!(
                        last.top() >= list.top() && last.bottom() <= list.bottom(),
                        "zoom {percent}: {last:?} outside {list:?}"
                    );
                    assert!(last.top() >= panel.top() && last.bottom() <= panel.bottom());
                    cx.simulate_keystrokes("end");
                    let footer = bounds(cx, "tab-add-settings");
                    let panel = bounds(cx, "tab-add-menu-panel");
                    assert!(footer.top() >= panel.top() && footer.bottom() <= panel.bottom());
                    // Resize with the menu open; both measured anchor and panel must stay in-window.
                    cx.simulate_resize(size(px(width - 24.), px(height - 36.)));
                    cx.run_until_parked();
                    assert!(bounds(cx, "add").right() <= px(width - 24.));
                    assert!(bounds(cx, "tab-add-menu-panel").bottom() <= px(height - 36.));
                    cx.simulate_keystrokes("escape");
                    assert_closed(cx, &view);
                }

                for context in ["peek", "blocked", "closing", "zoom-only", "no-room"] {
                    click(cx, "add");
                    cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            match context {
                                "peek" => {
                                    d.peek = Some(PeekState {
                                        host: "local".into(),
                                        room: "peek-fixture".into(),
                                        tab: d
                                            .room()
                                            .unwrap()
                                            .focused_tab()
                                            .unwrap()
                                            .metadata_copy(),
                                        claim: None,
                                    })
                                }
                                "blocked" => {
                                    d.machines[0].conn_state =
                                        ConnectionState::AuthRequired("fixture".into())
                                }
                                "closing" => d
                                    .room_mut()
                                    .unwrap()
                                    .tabs
                                    .iter_mut()
                                    .for_each(|tab| tab.closing = true),
                                "zoom-only" => d.active_room_id = None,
                                "no-room" => {
                                    d.active_room_id = None;
                                    d.scale.current = UiScale::default();
                                    d.scale.zoom_indicator = None;
                                }
                                _ => unreachable!(),
                            }
                            cx.notify();
                        })
                    });
                    cx.run_until_parked();
                    cx.update(|_, app| assert!(view.read(app).tab_add_anchor.get().is_none(), "visible in {context}"));
                    assert_closed(cx, &view);
                    cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            d.peek = None;
                            d.active_room_id = Some(d.machines[0].rooms[0].id.clone());
                            d.room_mut()
                                .unwrap()
                                .tabs
                                .iter_mut()
                                .for_each(|tab| tab.closing = false);
                            connected_terminals(d);
                            cx.notify();
                        })
                    });
                    cx.run_until_parked();
                }
            }

            #[gpui::test]
            fn trailing_add_stays_pinned_without_repo_controls(cx: &mut TestAppContext) {
                let (view, cx) = desktop(cx);
                cx.simulate_resize(size(px(435.), px(340.)));
                for len in [0, 1, 15] {
                    cx.update(|_, app| {
                        view.update(app, |d, cx| {
                            let record = room_rec(1, vec![]);
                            d.machines[0].rooms = vec![RoomView::from_record(&record, vec![])];
                            d.active_room_id = Some(record.id);
                            extend_room(d, len);
                            connected_terminals(d);
                            d.room_mut().unwrap().ensure_selectable_focus();
                            d.bridge.test_worktrees = Some(crate::host_bridge::TestWorktrees {
                                generation: 1,
                                ..Default::default()
                            });
                            cx.notify();
                        })
                    });
                    cx.run_until_parked();
                    let bar = bounds(cx, "tab-bar");
                    let controls = bounds(cx, "tab-bar-controls");
                    let add = bounds(cx, "add");
                    assert!(cx.debug_bounds("attach-repo").is_none());
                    assert!(controls.right() <= add.left());
                    let inset = bar.right() - add.right();
                    let rem = UiScale::default().rem_px();
                    assert!(inset > px(0.) && (f32::from(inset) - rem / 4.).abs() <= 1.);
                    cx.update(|_, app| assert_eq!(view.read(app).tab_add_anchor.get(), Some(add)));
                }
            }

            #[gpui::test]
            fn trailing_add_absent_on_zoom_only_bar(cx: &mut TestAppContext) {
                let (view, cx) = desktop(cx);
                let scale = UiScale::from_percent(150);
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        d.active_room_id = None;
                        d.apply_ui_scale(scale, window, cx);
                        cx.notify();
                    })
                });
                cx.run_until_parked();
                // Start on a zoom-only bar to avoid GPUI's retained selector bounds.
                assert!(cx.debug_bounds("add").is_none());
                cx.update(|_, app| assert_eq!(view.read(app).tab_add_anchor.get(), None));
                let inset = bounds(cx, "tab-bar").right() - bounds(cx, "global-ui-zoom-reset").right();
                assert!(inset > px(0.) && (f32::from(inset) - scale.rem_px() / 4.).abs() <= 1.);
            }
        }

        mod pending_close {
            use super::{TestAppContext, VisualTestContext, desktop};
            use crate::tests::{room_rec, split_room_rec, tab_rec};
            use crate::{
                BridgeEvent, BridgeInbox, Catalog, CloseTargetRef, ConnectionState, ControlMode, Desktop,
                HostBridge, HostProfile, MachineView, NavDir, RoomLayout, RoomRecord, RoomView,
                SplitAxis, TestLaunchRequest, TestTabRequest, Vt, first_leaf,
            };
            use crate::host_bridge::{TabCloseCascadeError, TabCloseCascadeOutcome};
            use gpui::{Context, Entity, KeyDownEvent, Keystroke, Modifiers, MouseButton};

            fn fixture<'a>(
                cx: &'a mut TestAppContext,
                rooms: &[RoomRecord],
                active: usize,
                focused: usize,
            ) -> (Entity<Desktop>, &'a mut VisualTestContext, BridgeInbox) {
                let (view, cx) = desktop(cx);
                let mut bridge = HostBridge::new(&[]);
                let inbox = bridge.take_inbox();
                // No client, and no inbox consumer: only events explicitly injected by tests apply.
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        d.bridge = bridge;
                        d.machines[0].rooms = rooms.iter().map(room_view).collect();
                        d.machines[0].conn_state = ConnectionState::Connected {
                            host_id: "local".into(),
                            conn_id: 1,
                            features: vec![],
                        };
                        d.machines[0].catalog_seq = Some(1);
                        d.active_room_id = Some(rooms[active].id.clone());
                        assert!(d.room_mut().unwrap().select_tab_by_id(&rooms[active].tabs[focused].id));
                        window.activate_window();
                        d.focus_ctl.window_active = true;
                        d.focus.focus(window);
                        cx.notify();
                    });
                });
                frame(cx);
                (view, cx, inbox)
            }

            fn room_view(record: &RoomRecord) -> RoomView {
                RoomView::from_record(
                    record,
                    record.tabs.iter().map(|tab| crate::TabView::from_record(tab, (80, 24))).collect(),
                )
            }

            fn standalone() -> RoomRecord {
                room_rec(1, (1..=3).map(|id| tab_rec(id, true)).collect())
            }

            fn chord(key: &str) -> Keystroke {
                Keystroke {
                    key: key.into(),
                    key_char: None,
                    modifiers: Modifiers {
                        platform: cfg!(target_os = "macos"),
                        control: !cfg!(target_os = "macos"),
                        ..Modifiers::default()
                    },
                }
            }

            fn frame(cx: &mut VisualTestContext) {
                cx.update(|window, app| {
                    // Cached GPUI views don't replay debug selectors on a cache hit.
                    window.refresh();
                    window.draw(app).clear();
                });
            }

            fn press(cx: &mut VisualTestContext, key: &str) {
                assert!(cx.update(|window, app| window.dispatch_keystroke(chord(key), app)));
                frame(cx);
            }

            fn inject(
                d: &mut Desktop,
                cx: &mut Context<Desktop>,
                inbox: &mut BridgeInbox,
                event: BridgeEvent,
            ) {
                d.handle_host_event("local", None, event, inbox, cx);
                cx.notify();
            }

            fn catalog(seq: u64, rooms: Vec<RoomRecord>) -> BridgeEvent {
                let mut catalog = Catalog::empty("local");
                catalog.rooms = rooms;
                BridgeEvent::CatalogUpdated { conn_id: 1, seq, catalog }
            }

            fn failed(d: &Desktop, tab_id: &str) -> BridgeEvent {
                let (id, _) = d.pending_closes.iter().find(|(_, close)| close.tab_id == tab_id).unwrap();
                BridgeEvent::TabCloseCascadeFinished {
                    request_id: id.clone(), parent_tab_id: tab_id.into(), peek: false,
                    outcome: TabCloseCascadeOutcome::Failed(TabCloseCascadeError {
                        message: "Close failed".into(), uncertain: false,
                    }),
                }
            }

            fn close(tab_id: &str) -> TestTabRequest {
                TestTabRequest::CloseCascade {
                    host: "local".into(), identity: "local".into(), peek: false,
                    parent: CloseTargetRef { tab_id: tab_id.into(), run_generation: 1 },
                }
            }

            fn attach(room: &RoomRecord, index: usize) -> TestTabRequest {
                TestTabRequest::Attach("local".into(), room.id.clone(), room.tabs[index].id.clone())
            }

            fn projected(d: &Desktop) -> Vec<(usize, String)> {
                d.room().unwrap().projected_groups().iter()
                    .map(|(index, node)| (*index, first_leaf(node).into()))
                    .collect()
            }

            #[gpui::test]
            fn first_middle_and_last_close_use_visible_neighbor_before_reply(cx: &mut TestAppContext) {
                let record = standalone();
                for (target, survivor) in [(0, 1), (1, 2), (2, 1)] {
                    let (view, cx, _inbox) = fixture(cx, std::slice::from_ref(&record), 0, target);
                    let id = |i: usize| record.tabs[i].id.as_str();
                    press(cx, "w");
                    cx.update(|_, app| view.update(app, |d, _| {
                        let room = d.room().unwrap();
                        assert!(room.tabs[target].closing);
                        assert_eq!(room.tabs[target].status, "Closing");
                        assert_eq!(room.tabs.len(), 3);
                        assert_eq!(room.layout, RoomLayout::default_for_tabs(&record.tabs));
                        assert_eq!(room.layout, room.server_layout);
                        assert_eq!(room.focused_tab_id(), Some(id(survivor)));
                        assert_eq!(projected(d), (0..3).filter(|i| *i != target)
                            .map(|i| (i, id(i).to_owned())).collect::<Vec<_>>());
                        assert_eq!(d.pane_geometry().0, [(id(survivor).to_owned(), d.canvas_bounds())]);
                        assert_eq!(d.test_tab_requests, [close(id(target)), attach(&record, survivor)]);
                    }));
                    if target == 1 {
                        cx.update(|_, app| view.update(app, |d, _| {
                            let tab = &mut d.room_mut().unwrap().tabs[2];
                            tab.channel = Some(12);
                            tab.mode = ControlMode::Control;
                            tab.vt = Some(Vt::new(80, 24).unwrap());
                            tab.reset_attach();
                            assert!(d.control_target().is_some());
                            d.test_input_sink = Some(Box::new(|_, _, _| {
                                panic!("held close must not send terminal input");
                            }));
                        }));
                        cx.simulate_event(KeyDownEvent { keystroke: chord("w"), is_held: true });
                        cx.update(|_, app| view.update(app, |d, _| {
                            assert_eq!(d.room().unwrap().focused_tab_id(), Some(id(2)));
                            assert_eq!(d.test_tab_requests.len(), 2);
                        }));
                        press(cx, "w");
                        cx.update(|_, app| view.update(app, |d, _| {
                            assert!(d.room().unwrap().tabs[2].closing);
                            assert_eq!(d.room().unwrap().focused_tab_id(), Some(id(0)));
                            assert_eq!(d.pane_geometry().0, [(id(0).to_owned(), d.canvas_bounds())]);
                            assert_eq!(d.test_tab_requests, [
                                close(id(1)), attach(&record, 2), close(id(2)), attach(&record, 0),
                            ]);
                        }));
                    }
                }
            }

            #[gpui::test]
            fn active_cross_collapses_zoomed_split_to_full_canvas(cx: &mut TestAppContext) {
                let record = split_room_rec();
                let (view, cx, _inbox) = fixture(cx, std::slice::from_ref(&record), 0, 2);
                cx.update(|_, app| view.update(app, |d, cx| {
                    d.toggle_zoom();
                    cx.notify();
                }));
                frame(cx);
                assert_eq!(cx.debug_bounds(super::RIGHT), cx.debug_bounds("terminal"));
                let cross = cx.debug_bounds("close-tab").unwrap();
                cx.simulate_click(cross.center(), Modifiers::none());
                frame(cx);
                assert_eq!(cx.debug_bounds(super::LEFT), cx.debug_bounds("terminal"));
                cx.update(|_, app| view.update(app, |d, _| {
                    let room = d.room().unwrap();
                    assert_eq!(room.focused_tab_id(), Some(record.tabs[1].id.as_str()));
                    assert_eq!(room.zoomed_tab_id, None);
                    assert!(!room.is_active_group_split());
                    let layout = room.layout.clone();
                    d.unsplit_focused();
                    assert_eq!(d.room().unwrap().layout, layout);
                    assert_eq!(d.test_tab_requests, [close(&record.tabs[2].id), attach(&record, 1)]);
                }));
            }

            #[gpui::test]
            fn nested_close_suppresses_divider_until_failure_or_authoritative_removal(cx: &mut TestAppContext) {
                let mut record = split_room_rec();
                record.tabs.push(tab_rec(4, true));
                let target = record.tabs[2].id.clone();
                let layout = record.layout.as_mut().unwrap();
                assert!(layout.split_leaf(&target, SplitAxis::Vertical, record.tabs[3].id.clone(), 5000).unwrap());
                let (view, cx, mut inbox) = fixture(cx, std::slice::from_ref(&record), 0, 2);
                let prior = cx.debug_bounds("pane-divider-0").unwrap();
                assert!(cx.debug_bounds("pane-divider-1").is_some());
                press(cx, "w");
                cx.simulate_mouse_down(prior.center(), MouseButton::Left, Modifiers::none());
                cx.update(|_, app| view.update(app, |d, _| {
                    assert!(d.layout.pane_drag.is_none());
                    assert_eq!(d.pane_geometry().0.len(), 2, "a split still survives");
                    assert!(d.pane_geometry().1.is_empty());
                    assert_eq!(d.room().unwrap().layout, *record.layout.as_ref().unwrap());
                }));
                cx.simulate_mouse_up(prior.center(), MouseButton::Left, Modifiers::none());
                cx.update(|_, app| view.update(app, |d, cx| {
                    d.focus_direction(NavDir::Left);
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(record.tabs[1].id.as_str()));
                    inject(d, cx, &mut inbox, failed(d, &target));
                    assert_eq!(d.pane_geometry().1.len(), 2);
                }));
                frame(cx);
                let restored = cx.debug_bounds("pane-divider-1").unwrap().center();
                cx.simulate_mouse_down(restored, MouseButton::Left, Modifiers::none());
                cx.update(|_, app| view.update(app, |d, _| assert!(d.layout.pane_drag.is_some())));
                cx.simulate_mouse_up(restored, MouseButton::Left, Modifiers::none());
                cx.update(|_, app| view.update(app, |d, _| {
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(record.tabs[1].id.as_str()));
                    assert!(d.room_mut().unwrap().select_tab_by_id(&target));
                }));
                press(cx, "w");
                let mut removed = record.clone();
                removed.tabs.remove(2);
                cx.update(|_, app| view.update(app, |d, cx| {
                    inject(d, cx, &mut inbox, catalog(2, vec![removed]));
                    assert_eq!(d.pane_geometry().1.len(), 1);
                }));
                frame(cx);
                let divider = cx.debug_bounds("pane-divider-0").unwrap().center();
                cx.simulate_mouse_down(divider, MouseButton::Left, Modifiers::none());
                cx.update(|_, app| view.update(app, |d, _| assert!(d.layout.pane_drag.is_some())));
                cx.simulate_mouse_up(divider, MouseButton::Left, Modifiers::none());
            }

            #[gpui::test]
            fn last_tab_switches_only_to_selectable_sibling_room(cx: &mut TestAppContext) {
                let first = room_rec(1, vec![tab_rec(1, true)]);
                let second = room_rec(2, vec![tab_rec(2, true)]);
                let (view, cx, mut inbox) = fixture(cx, &[first.clone(), second.clone()], 1, 0);
                press(cx, "w");
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert_eq!(d.active_host_id, "local");
                    assert_eq!(d.active_room_id.as_ref(), Some(&first.id));
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(first.tabs[0].id.as_str()));
                    assert_eq!(d.navigable_rooms().len(), 1);
                    assert_eq!(d.navigable_rooms()[0].room_id, first.id);
                    assert_eq!(d.machines[0].rooms.len(), 2);
                    assert_eq!(d.test_tab_requests, [close(&second.tabs[0].id), attach(&first, 0)]);
                    inject(d, cx, &mut inbox, failed(d, &second.tabs[0].id));
                    assert_eq!(d.active_room_id.as_ref(), Some(&first.id));
                    assert_eq!(d.navigable_rooms().len(), 2);
                }));
            }

            #[gpui::test]
            fn last_tab_placeholder_gates_input_and_rolls_back_or_becomes_empty(cx: &mut TestAppContext) {
                let record = room_rec(1, vec![tab_rec(2, true)]);
                let id = &record.tabs[0].id;
                let (view, cx, mut inbox) = fixture(cx, std::slice::from_ref(&record), 0, 0);
                let writes = std::rc::Rc::new(std::cell::Cell::new(0));
                cx.update(|_, app| view.update(app, |d, _| {
                    let tab = &mut d.room_mut().unwrap().tabs[0];
                    tab.channel = Some(10);
                    tab.mode = ControlMode::Control;
                    tab.vt = Some(Vt::new(80, 24).unwrap());
                    let mut profile = HostProfile::local_default();
                    profile.id = "remote".into();
                    let mut remote = MachineView::new(profile);
                    remote.rooms.push(room_view(&room_rec(2, vec![tab_rec(3, true)])));
                    remote.conn_state = d.machines[0].conn_state.clone();
                    remote.catalog_seq = Some(1);
                    d.machines.push(remote);
                    let writes = writes.clone();
                    d.test_input_sink = Some(Box::new(move |_, _, _| writes.set(writes.get() + 1)));
                }));
                assert!(cx.debug_bounds(super::LEFT).is_some());
                press(cx, "w");
                assert!(cx.debug_bounds("closing-room-placeholder").is_some());
                assert!(cx.debug_bounds("empty-room-placeholder").is_none());
                cx.simulate_keystrokes("x");
                press(cx, "w");
                assert_eq!(writes.get(), 0);
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert_eq!(d.active_host_id, "local");
                    assert_eq!(d.active_room_id.as_ref(), Some(&record.id));
                    assert!(!d.has_selectable_active_room());
                    assert!(d.is_closing_last_room());
                    assert!(d.launch_target("local", 0).is_none());
                    assert!(d.pane_geometry().0.is_empty());
                    assert!(d.control_target().is_none());
                    assert_eq!(d.test_tab_requests, [close(id)]);
                    d.room_mut().unwrap().tabs[0].channel = None;
                    inject(d, cx, &mut inbox, failed(d, id));
                    assert!(!d.room().unwrap().tabs[0].closing);
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(id.as_str()));
                    assert_eq!(d.notice.as_deref(), Some("Close failed"));
                    assert_eq!(d.test_tab_requests, [close(id), attach(&record, 0)]);
                }));
                frame(cx);
                assert!(cx.debug_bounds(super::LEFT).is_some());
                press(cx, "w");
                cx.update(|_, app| view.update(app, |d, cx| {
                    inject(d, cx, &mut inbox, catalog(2, vec![]));
                    assert_eq!(d.active_host_id, "local");
                    assert!(d.room().is_none());
                    assert!(!d.is_closing_last_room());
                    assert_eq!(d.test_tab_requests, [close(id), attach(&record, 0), close(id)]);
                }));
                frame(cx);
                assert!(cx.debug_bounds("empty-room-placeholder").is_some());
            }

            #[gpui::test]
            fn retained_empty_room_is_selectable_and_starts_tabs_without_a_source(cx: &mut TestAppContext) {
                let sibling = room_rec(1, vec![tab_rec(1, true)]);
                let mut retained = room_rec(2, vec![tab_rec(2, true)]);
                retained.name = Some("Keep this room".into());
                let (view, cx, mut inbox) = fixture(cx, &[sibling.clone(), retained.clone()], 1, 0);
                const ROOM_ROW: &str = "room-row:local:rm_00000000000000000000000002";

                press(cx, "w");
                cx.update(|_, app| {
                    assert!(view.read(app).navigable_rooms().iter().all(|key| key.room_id != retained.id));
                });
                retained.tabs.clear();
                cx.update(|_, app| view.update(app, |d, cx| {
                    inject(d, cx, &mut inbox, catalog(2, vec![sibling.clone(), retained.clone()]));
                    assert_eq!(d.active_room_id.as_ref(), Some(&sibling.id));
                }));
                frame(cx);
                let room_row = cx.debug_bounds(ROOM_ROW).unwrap();
                cx.simulate_click(room_row.center(), Modifiers::none());
                frame(cx);
                assert!(cx.debug_bounds("empty-room-tabs").is_some());
                assert!(cx.debug_bounds("empty-room-placeholder").is_none());
                assert!(cx.debug_bounds("add").is_some());

                let navigate = |cx: &mut VisualTestContext, key| {
                    let mut stroke = chord(key);
                    stroke.modifiers.shift = true;
                    assert!(cx.update(|window, app| window.dispatch_keystroke(stroke, app)));
                    frame(cx);
                };
                navigate(cx, "left");
                cx.update(|_, app| assert_eq!(view.read(app).active_room_id.as_ref(), Some(&sibling.id)));
                navigate(cx, "right");
                cx.update(|_, app| assert_eq!(view.read(app).active_room_id.as_ref(), Some(&retained.id)));

                cx.update(|_, app| view.update(app, |d, cx| {
                    let offline = ConnectionState::Disconnected("offline".into());
                    let reconnected = ConnectionState::Connected {
                        host_id: "local".into(),
                        conn_id: 2,
                        features: vec![],
                    };
                    inject(d, cx, &mut inbox, BridgeEvent::StateChanged(offline));
                    inject(d, cx, &mut inbox, BridgeEvent::StateChanged(reconnected));
                    let mut snapshot = Catalog::empty("local");
                    snapshot.rooms = vec![sibling, retained.clone()];
                    inject(d, cx, &mut inbox, BridgeEvent::CatalogUpdated { conn_id: 2, seq: 1, catalog: snapshot });
                    assert_eq!(d.active_room_id.as_ref(), Some(&retained.id));
                    assert!(d.room().unwrap().focused_tab_id().is_none());
                    assert!(!d.can_split());
                    d.test_tab_requests.clear();
                }));
                frame(cx);
                press(cx, "w");
                let button = cx.debug_bounds("scope-empty-terminal").unwrap();
                cx.simulate_click(button.center(), Modifiers::none());
                press(cx, "t");
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(d.test_tab_requests.is_empty());
                    let expected = TestLaunchRequest::ShellTab(
                        "local".into(), retained.id.clone(), None, d.layout.viewport_grid,
                    );
                    assert_eq!(d.test_launch_requests.len(), 2);
                    assert!(d.test_launch_requests.iter().all(|request| request == &expected));
                });
            }

            #[gpui::test]
            fn catalog_keeps_survivor_and_detaches_only_once(cx: &mut TestAppContext) {
                let record = standalone();
                let b = &record.tabs[1].id;
                let c = &record.tabs[2].id;
                let (view, cx, mut inbox) = fixture(cx, std::slice::from_ref(&record), 0, 1);
                cx.update(|_, app| view.update(app, |d, _| {
                    d.room_mut().unwrap().tabs[1].channel = Some(11);
                }));
                press(cx, "w");
                cx.update(|_, app| view.update(app, |d, cx| {
                    inject(d, cx, &mut inbox, catalog(2, vec![record.clone()]));
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(c.as_str()));
                    assert!(d.room().unwrap().is_tab_closing(b));
                    assert_eq!(d.room().unwrap().tabs[1].channel, Some(11));
                    assert_eq!(d.test_tab_requests, [close(b), attach(&record, 2)]);
                    let mut removed = record.clone();
                    removed.tabs.remove(1);
                    inject(d, cx, &mut inbox, catalog(3, vec![removed.clone()]));
                    inject(d, cx, &mut inbox, catalog(2, vec![record.clone()]));
                    inject(d, cx, &mut inbox, catalog(4, vec![removed]));
                    inject(d, cx, &mut inbox, failed(d, b));
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(c.as_str()));
                    assert_eq!(d.room().unwrap().tabs.len(), 2);
                    assert_eq!(d.notice.as_deref(), Some("Close failed"));
                    assert_eq!(d.test_tab_requests, [
                        close(b), attach(&record, 2), TestTabRequest::Detach("local".into(), 11),
                    ]);
                }));
            }

            #[gpui::test]
            fn failed_close_does_not_steal_focus_and_disconnect_restores_pending_tab(cx: &mut TestAppContext) {
                let record = standalone();
                let b = &record.tabs[1].id;
                let c = &record.tabs[2].id;
                let (view, cx, mut inbox) = fixture(cx, std::slice::from_ref(&record), 0, 1);
                press(cx, "w");
                // Numbered navigation addresses the visible order, not the raw group index.
                press(cx, "1");
                press(cx, "2");
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(c.as_str()));
                    inject(d, cx, &mut inbox, BridgeEvent::SelectRoomAndTab {
                        room_id: record.id.clone(), tab_id: b.clone(),
                    });
                    assert!(d.pending_select.is_none());
                    inject(d, cx, &mut inbox, failed(d, b));
                    assert_eq!(d.notice.as_deref(), Some("Close failed"));
                    assert!(!d.room().unwrap().is_tab_closing(b));
                    assert_eq!(projected(d).len(), 3);
                    inject(d, cx, &mut inbox, catalog(2, vec![record.clone()]));
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(c.as_str()));
                }));
                press(cx, "2");
                press(cx, "w");
                cx.update(|_, app| view.update(app, |d, cx| {
                    assert!(d.room().unwrap().is_tab_closing(b));
                    inject(d, cx, &mut inbox, BridgeEvent::StateChanged(
                        ConnectionState::Disconnected("offline".into()),
                    ));
                    assert!(!d.room().unwrap().is_tab_closing(b));
                    assert_eq!(projected(d).len(), 3);
                    assert_eq!(d.room().unwrap().focused_tab_id(), Some(c.as_str()));
                }));
            }
        }

        mod room_navigation {
            use super::{TestAppContext, VisualTestContext, desktop};
            use crate::tests::{room_rec, tab_rec};
            use crate::{
                ActiveOverlay, AgentLauncher, AgentSettingsModal, BridgeEvent, Catalog, SettingsModal, SettingsTab,
                ConnectionState, ControlMode, Desktop, HostBridge, HostProfile,
                MachineModal, MachineView, PaneDrag, PeekState, ResetNotice, RoomKey, RoomLayout,
                RoomNavDir, RoomView, SplitAxis, TabAction, TabView, UiPrefs, Vt,
                agent_nav_action, room_nav_action, tab_action,
            };
            use gpui::{Entity, KeyDownEvent, Keystroke, Modifiers};
            use std::{cell::RefCell, rc::Rc};

            type InputPackets = Rc<RefCell<Vec<(String, u32, Vec<u8>)>>>;

            fn connected(host: &str) -> ConnectionState {
                ConnectionState::Connected {
                    host_id: host.into(),
                    conn_id: 1,
                    features: vec![],
                }
            }

            fn room_id(id: u32) -> String {
                format!("rm_{id:026}")
            }

            fn fixture_room(id: u32, group: usize, channel: u32) -> RoomView {
                let mut record = room_rec(
                    id,
                    (channel..channel + 4).map(|id| tab_rec(id, true)).collect(),
                );
                let mut layout = RoomLayout::default_for_tabs(&record.tabs[..2]);
                for i in 0..2 {
                    assert!(
                        layout
                            .split_leaf(
                                &record.tabs[i].id,
                                SplitAxis::Horizontal,
                                record.tabs[i + 2].id.clone(),
                                5000,
                            )
                            .unwrap()
                    );
                }
                record.layout = Some(layout);
                let mut tabs = Vec::new();
                for (i, rec) in record.tabs.iter().enumerate() {
                    let mut tab = TabView::from_record(rec, (80, 24));
                    tab.mode = ControlMode::Control;
                    tab.channel = Some(channel + i as u32);
                    tab.vt = Some(Vt::new(80, 24).unwrap());
                    tabs.push(tab);
                }
                let mut room = RoomView::from_record(&record, tabs);
                let focused = record.tabs[3 * group].id.clone();
                assert!(room.select_tab_by_id(&focused));
                room.zoomed_tab_id = Some(focused);
                room
            }

            fn fixture(
                cx: &mut TestAppContext,
            ) -> (Entity<Desktop>, &mut VisualTestContext, InputPackets) {
                let (view, cx) = desktop(cx);
                let packets = InputPackets::default();
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        window.activate_window();
                        d.focus_ctl.window_active = true;
                        d.focus.focus(window);
                        d.scale.ui_prefs_path = None;
                        d.scale.ui_prefs.collapsed_sections.insert("section:rooms".into());
                        for (host, base) in [("local", 10), ("remote", 30)] {
                            let mut profile = HostProfile::local_default();
                            profile.id = host.into();
                            let mut machine = MachineView::new(profile);
                            machine.conn_state = connected(host);
                            machine.catalog_seq = Some(1);
                            machine.rooms =
                                vec![fixture_room(1, 0, base), fixture_room(2, 1, base + 4)];
                            machine.collapsed = true;
                            if host == "local" {
                                d.machines[0] = machine;
                            } else {
                                d.machines.push(machine);
                            }
                        }
                        d.active_room_id = Some(room_id(2));
                        let sink = packets.clone();
                        d.test_input_sink = Some(Box::new(move |host, channel, bytes| {
                            sink.borrow_mut()
                                .push((host.into(), channel, bytes.to_vec()));
                        }));
                        cx.notify();
                    });
                });
                cx.run_until_parked();
                (view, cx, packets)
            }

            fn modifiers(mac: bool) -> Modifiers {
                Modifiers {
                    platform: mac,
                    control: !mac,
                    shift: true,
                    ..Modifiers::default()
                }
            }

            fn chord(key: &str) -> Keystroke {
                Keystroke {
                    key: key.into(),
                    modifiers: modifiers(cfg!(target_os = "macos")),
                    key_char: None,
                }
            }

            fn nav(cx: &mut VisualTestContext, key: &str) -> bool {
                // Modified keys have no simulated IME text, so true means propagation stopped.
                cx.update(|window, app| window.dispatch_keystroke(chord(key), app))
            }

            fn active(d: &Desktop, host: &str, id: u32) {
                assert_eq!(d.active_host_id, host);
                assert_eq!(d.active_room_id.as_deref(), Some(room_id(id).as_str()));
            }

            #[test]
            fn room_and_agent_nav_match_only_exact_platform_arrows() {
                use RoomNavDir::{Next, Previous};
                for mac in [true, false] {
                    let shift = modifiers(mac);
                    let plain = Modifiers { shift: false, ..shift };
                    let alt = Modifiers { alt: true, ..plain };
                    for (action, previous, next) in [
                        (room_nav_action as fn(_, _, _) -> _, "left", "right"),
                        (agent_nav_action, "up", "down"),
                    ] {
                        for (key, expected) in [(previous, Previous), (next, Next)] {
                            assert_eq!(action(key, shift, mac), Some(expected));
                            for wrong in [
                                modifiers(!mac),
                                Modifiers { platform: true, control: true, ..shift },
                                Modifiers { platform: false, control: false, ..shift },
                                plain,
                                alt,
                                Modifiers { alt: true, ..shift },
                                Modifiers { function: true, ..shift },
                            ] {
                                assert_eq!(action(key, wrong, mac), None, "{mac}: {wrong:?}");
                            }
                        }
                        for key in ["left", "right", "up", "down", "[", "]", "{", "}", "ArrowUp"] {
                            if key != previous && key != next {
                                assert_eq!(action(key, shift, mac), None, "{mac}: {key}");
                            }
                            assert_eq!(action(key, alt, mac), None, "{mac}: {key}");
                        }
                    }
                    for (key, tab) in [
                        ("[", TabAction::Previous),
                        ("{", TabAction::Previous),
                        ("]", TabAction::Next),
                        ("}", TabAction::Next),
                    ] {
                        assert_eq!(tab_action(key, shift, mac), Some(tab));
                        assert_eq!(tab_action(key, alt, mac), None);
                    }
                    let ctrl = Modifiers { control: true, ..Modifiers::default() };
                    assert_eq!(tab_action("tab", ctrl, mac), Some(TabAction::Next));
                    assert_eq!(
                        tab_action("tab", Modifiers { shift: true, ..ctrl }, mac),
                        Some(TabAction::Previous)
                    );
                    assert_eq!(tab_action("[", plain, mac), None);
                    for key in ["left", "right", "up", "down"] {
                        assert!(matches!(tab_action(key, alt, mac), Some(TabAction::FocusDir(_))));
                        assert_eq!(tab_action(key, shift, mac), None);
                    }
                }
            }

            #[gpui::test]
            fn room_nav_computes_ordered_catalog_qualified_targets(cx: &mut TestAppContext) {
                use RoomNavDir::{Next, Previous};
                let (view, cx, _) = fixture(cx);
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        let key = |host: &str, id| RoomKey {
                            host_id: host.into(),
                            room_id: room_id(id),
                        };
                        let select = |d: &mut Desktop, host: &str, id: Option<u32>| {
                            d.active_host_id = host.into();
                            d.active_room_id = id.map(room_id);
                        };
                        let check = |d: &Desktop, next, previous| {
                            assert_eq!(d.next_room_target(Next), next);
                            assert_eq!(d.next_room_target(Previous), previous);
                        };
                        let remote = d.machines.pop().unwrap();
                        d.machines[0].rooms.push(fixture_room(3, 0, 20));
                        let [a, b, c] = [1, 2, 3].map(|id| key("local", id));
                        for (from, next, prev) in [(1, &b, &c), (2, &c, &a), (3, &a, &b)] {
                            select(d, "local", Some(from));
                            check(d, Some(next.clone()), Some(prev.clone()));
                        }
                        d.machines[0].rooms.pop();
                        for (host, state, seq, id) in [
                            ("empty", connected("empty"), Some(1), None),
                            ("stale", connected("stale"), None, Some(10)),
                            (
                                "offline",
                                ConnectionState::Disconnected("offline".into()),
                                Some(1),
                                Some(11),
                            ),
                            (
                                "blocked",
                                ConnectionState::HostKeyMismatch("blocked".into()),
                                Some(1),
                                Some(12),
                            ),
                            (
                                "auth",
                                ConnectionState::AuthRequired("auth".into()),
                                Some(1),
                                Some(13),
                            ),
                            (
                                "missing",
                                ConnectionState::HostNotInstalled("missing".into()),
                                Some(1),
                                Some(14),
                            ),
                        ] {
                            let mut profile = HostProfile::local_default();
                            profile.id = host.into();
                            let mut machine = MachineView::new(profile);
                            machine.conn_state = state;
                            machine.catalog_seq = seq;
                            if let Some(id) = id {
                                machine.rooms.push(fixture_room(id, 0, 50));
                            }
                            d.machines.push(machine);
                        }
                        d.machines.push(remote);
                        d.machines[0].background.push((
                            room_id(100),
                            TabView::from_record(&tab_rec(100, true), (80, 24)),
                        ));
                        let [c, end] = [1, 2].map(|id| key("remote", id));
                        assert_eq!(
                            d.navigable_rooms(),
                            [a.clone(), b.clone(), c.clone(), end.clone()]
                        );
                        for (host, id, dir, target) in [
                            ("local", 2, Next, &c),
                            ("remote", 1, Previous, &b),
                            ("remote", 2, Next, &a),
                            ("local", 1, Previous, &end),
                        ] {
                            select(d, host, Some(id));
                            assert_eq!(d.next_room_target(dir).as_ref(), Some(target));
                        }
                        for (host, id) in [
                            ("offline", Some(11)),
                            ("empty", None),
                            ("blocked", Some(12)),
                            ("stale", Some(10)),
                        ] {
                            select(d, host, id);
                            check(d, Some(c.clone()), Some(b.clone()));
                        }
                        select(d, "remote", Some(999));
                        check(d, Some(a.clone()), Some(b.clone()));
                        select(d, "unknown", None);
                        check(d, Some(a.clone()), Some(end));
                        d.machines.last_mut().unwrap().rooms.clear();
                        d.machines[0].rooms.truncate(1);
                        check(d, Some(a.clone()), Some(a));
                        select(d, "local", Some(1));
                        check(d, None, None);
                        d.machines[0].rooms.clear();
                        check(d, None, None);
                    })
                });
            }

            #[gpui::test]
            fn room_nav_switches_without_forwarding_to_either_terminal(cx: &mut TestAppContext) {
                use gpui::EntityInputHandler;
                let (view, cx, packets) = fixture(cx);
                let enter = Keystroke::parse("enter").unwrap();
                let (old_input, before) = cx.update(|window, app| {
                    assert!(window.dispatch_keystroke(enter.clone(), app));
                    view.update(app, |d, cx| {
                        let before: Vec<_> = d
                            .machines
                            .iter()
                            .flat_map(|m| &m.rooms)
                            .map(|room| {
                                (
                                    room.selected_group,
                                    room.focused_tab_id.clone(),
                                    room.zoomed_tab_id.clone(),
                                )
                            })
                            .collect();
                        (d.prepare_terminal_input(window, cx).unwrap(), before)
                    })
                });
                assert_eq!(
                    std::mem::take(&mut *packets.borrow_mut()),
                    [("local".into(), 17, b"\r".to_vec()),]
                );
                cx.update(|window, app| {
                    let consumed = window.dispatch_keystroke(chord("right"), app);
                    let d = view.read(app);
                    active(d, "remote", 1);
                    assert!(consumed, "room chord must stop propagation");
                    assert!(d.focus.is_focused(window));
                    assert!(d.section_collapsed("section:rooms"));
                    assert!(d.machines[0].collapsed && !d.machines[1].collapsed);
                    // Check invalidation before painting a fresh input handler for the new pane.
                    assert!(d.terminal_input.is_none());
                });
                assert!(packets.borrow().is_empty());
                cx.update(|window, app| {
                    old_input.update(app, |input, cx| {
                        input.replace_text_in_range(None, "stale", window, cx);
                    });
                    assert!(packets.borrow().is_empty());
                    assert!(window.dispatch_keystroke(enter.clone(), app));
                });
                assert_eq!(
                    std::mem::take(&mut *packets.borrow_mut()),
                    [("remote".into(), 30, b"\r".to_vec()),]
                );

                assert!(nav(cx, "left"));
                cx.update(|_, app| active(view.read(app), "local", 2));
                cx.simulate_event(KeyDownEvent {
                    keystroke: chord("right"),
                    is_held: true,
                });
                cx.update(|_, app| active(view.read(app), "remote", 1));
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.machines[1].rooms[1].focused_tab_mut().unwrap().mode =
                            ControlMode::Readonly;
                    })
                });
                assert!(nav(cx, "right"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 2);
                    assert_eq!(
                        d.room().unwrap().focused_tab().unwrap().mode,
                        ControlMode::Readonly
                    );
                    let after: Vec<_> = d
                        .machines
                        .iter()
                        .flat_map(|m| &m.rooms)
                        .map(|room| {
                            (
                                room.selected_group,
                                room.focused_tab_id.clone(),
                                room.zoomed_tab_id.clone(),
                            )
                        })
                        .collect();
                    assert_eq!(after, before);
                });
                // Read-only is also a valid starting point.
                assert!(nav(cx, "right"));
                cx.update(|_, app| active(view.read(app), "local", 1));

                let temp = tempfile::tempdir().unwrap();
                let file = temp.path().join("ui.json");
                let prefs = cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.scale.ui_prefs_path = Some(file.clone());
                        d.machines[0].rooms.truncate(1);
                        d.machines[1].rooms.clear();
                        d.machines[0].collapsed = true;
                        d.scale.ui_prefs.collapsed_sections.insert("section:rooms".into());
                        d.scale.ui_prefs.clone()
                    })
                });
                assert!(nav(cx, "right"));
                assert!(nav(cx, "left"));
                cx.update(|window, app| {
                    let d = view.read(app);
                    active(d, "local", 1);
                    assert_eq!(d.scale.ui_prefs, prefs);
                    assert!(d.machines[0].collapsed && d.focus.is_focused(window));
                    assert!(
                        d.room()
                            .unwrap()
                            .tabs
                            .iter()
                            .all(|t| t.attach_request.is_none())
                    );
                });
                assert!(!file.exists(), "a no-op must not write preferences");
                assert!(packets.borrow().is_empty());
            }

            #[gpui::test]
            fn room_and_agent_nav_respect_other_keyboard_owners(cx: &mut TestAppContext) {
                let (view, cx, packets) = fixture(cx);
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        d.machines[1].rooms[0].tabs[2].agent_profile = Some("pi".into());
                        d.agent_ui.invalidate();
                        d.open_tab_add_menu(window, cx);
                    })
                });
                for key in ["right", "down"] {
                    assert!(nav(cx, key));
                    cx.update(|_, app| {
                        let d = view.read(app);
                        active(d, "local", 2);
                        assert!(matches!(d.active_overlay, Some(ActiveOverlay::TabAddMenu(_))));
                    });
                }
                assert!(packets.borrow().is_empty());
                let temp = tempfile::tempdir().unwrap();
                let source = RoomKey {
                    host_id: "local".into(),
                    room_id: room_id(2),
                };
                for (label, overlay) in [
                    (
                        "machine form",
                        ActiveOverlay::MachineModal(Box::new(MachineModal::new_add())),
                    ),
                    (
                        "rename form",
                        ActiveOverlay::RenameModal(crate::RenameModalState::new(
                            crate::RenameTarget::Room(source.clone()),
                        )),
                    ),
                    (
                        "launcher",
                        ActiveOverlay::AgentLauncher(AgentLauncher::new("local".into(), true)),
                    ),
                    (
                        "agent settings",
                        ActiveOverlay::SettingsModal(Box::new(SettingsModal {
                            agent: Some(AgentSettingsModal::load(temp.path().join("agents.json"))),
                            ..SettingsModal::new(SettingsTab::Agents)
                        })),
                    ),
                ] {
                    cx.update(|_, app| view.update(app, |d, _| d.active_overlay = Some(overlay)));
                    for key in ["right", "down"] {
                        assert!(nav(cx, key), "{label}: {key}");
                    }
                    cx.update(|_, app| {
                        let d = view.read(app);
                        active(d, "local", 2);
                        assert!(d.active_overlay.is_some(), "{label}");
                    });
                    assert!(packets.borrow().is_empty(), "{label}");
                }

                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.active_overlay = Some(ActiveOverlay::SettingsModal(Box::new(
                            SettingsModal::new(SettingsTab::Version),
                        )));
                    })
                });
                assert!(nav(cx, "right"));
                assert!(nav(cx, "down"));
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        active(d, "local", 2);
                        assert!(d.active_update_modal().is_some());
                        d.active_overlay = None;
                        let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                        let mut peek = tab.metadata_copy();
                        peek.channel = Some(90);
                        peek.vt = Some(Vt::new(80, 24).unwrap());
                        peek.mode = ControlMode::Readonly;
                        d.peek = Some(PeekState {
                            host: "local".into(),
                            room: "background".into(),
                            tab: peek,
                            claim: None,
                        });
                    })
                });
                nav(cx, "right");
                cx.update(|_, app| assert!(view.read(app).peek.is_some()));
                assert!(nav(cx, "down"));
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        active(d, "remote", 1);
                        assert!(d.peek.is_none());
                        // Restore both room selections before testing the remaining keyboard owners.
                        let remote = &mut d.machines[1].rooms[0];
                        assert!(remote.select_tab_by_id(&remote.tabs[0].id.clone()));
                        let source_tab = d.machines[0].rooms[1].focused_tab_id().unwrap().to_owned();
                        assert!(d.select_room_and_tab(&source, &source_tab));
                        d.machines[1].collapsed = true;
                        d.layout.pane_drag = Some(PaneDrag {
                            host_id: source.host_id.clone(),
                            room_id: source.room_id.clone(),
                            group_idx: 1,
                            path: vec![],
                            axis: SplitAxis::Horizontal,
                            parent_origin: 0.,
                            parent_extent: 100.,
                            canvas_origin: 0.,
                            grab_offset: 0.,
                            dirty: false,
                        });
                    })
                });
                let consumed = nav(cx, "right") && nav(cx, "down");
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        active(d, "local", 2);
                        assert!(consumed, "drag no-op must consume the chord");
                        assert!(d.layout.pane_drag.take().is_some());
                        assert!(d.section_collapsed("section:rooms") && d.machines[1].collapsed);
                        d.focus_ctl.window_active = false;
                    })
                });
                assert!(packets.borrow().is_empty());
                assert!(!nav(cx, "right"));
                assert!(!nav(cx, "down"));
                let other_focus = cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        active(d, "local", 2);
                        d.focus_ctl.window_active = true;
                        let other = cx.focus_handle();
                        other.focus(window);
                        assert!(!d.focus.is_focused(window));
                        // Call the root listener directly even if GPUI omits it from this focus path.
                        for key in ["right", "down"] {
                            d.key(&KeyDownEvent { keystroke: chord(key), is_held: false }, window, cx);
                            active(d, "local", 2);
                        }
                        other
                    })
                });
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        drop(other_focus);
                        d.focus.focus(window);
                        d.request_terminal_paste(window, cx, |_| Some("first\nsecond".into()));
                        assert!(d.pending_paste.is_some());
                    })
                });
                assert!(packets.borrow().is_empty());

                assert!(nav(cx, "right"));
                assert!(nav(cx, "down"));
                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        active(d, "local", 2);
                        assert_eq!(d.pending_paste.as_ref().unwrap().line_count, 2);
                        // Same tab, changed channel: the old confirmation is no longer valid.
                        d.room_mut().unwrap().focused_tab_mut().unwrap().channel = Some(99);
                    })
                });
                assert!(packets.borrow().is_empty());
                assert!(nav(cx, "right"));
                let marked = cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        active(d, "remote", 1);
                        assert!(d.pending_paste.is_none());
                        let marked = d.prepare_terminal_input(window, cx).unwrap();
                        marked.update(cx, |input, _| input.marked = "한".into());
                        marked
                    })
                });
                assert!(packets.borrow().is_empty());
                let consumed = nav(cx, "right");
                let agent_consumed = nav(cx, "down");
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 1);
                    assert_eq!(d.room().unwrap().focused_tab().unwrap().channel, Some(30));
                    assert_eq!(d.terminal_input.as_ref(), Some(&marked));
                    assert_eq!(marked.read(app).marked, "한");
                });
                assert!(!consumed && !agent_consumed, "leave navigation chords to the IME");
                assert!(packets.borrow().is_empty());
                cx.update(|_, app| view.update(app, |d, _| {
                    d.room_mut().unwrap().focused_tab_mut().unwrap().channel = Some(97);
                }));
                assert!(nav(cx, "down"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 1);
                    assert_eq!(d.room().unwrap().focused_tab().unwrap().channel, Some(32));
                    assert!(d.terminal_input.as_ref().is_none_or(|input| {
                        input != &marked && input.read(app).marked.is_empty()
                    }));
                });
                assert!(packets.borrow().is_empty());
            }

            #[gpui::test]
            fn agent_nav_uses_full_tree_order_and_focuses_the_exact_split_leaf(cx: &mut TestAppContext) {
                use crate::{AgentState, TabActivity};
                use std::{fs, time::{Duration, SystemTime}};

                let (view, cx, packets) = fixture(cx);
                let temp = tempfile::tempdir().unwrap();
                let prefs_path = temp.path().join("ui.json");
                let shell = cx.update(|_, app| view.update(app, |d, cx| {
                    let agent = |tab: &mut TabView, state| {
                        tab.activity = Some(TabActivity {
                            tab_id: tab.id.clone(),
                            run_generation: tab.run_generation,
                            agent_status: Some(super::status(state, None)),
                            foreground: None,
                            activity_seq: 1,
                            seen_seq: 1,
                        });
                        tab.id.clone()
                    };
                    let last = agent(&mut d.machines[0].rooms[0].tabs[0], AgentState::Idle);
                    let room = &mut d.machines[0].rooms[1];
                    let parent = agent(&mut room.tabs[1], AgentState::Idle);
                    agent(&mut room.tabs[3], AgentState::Blocked);
                    room.tabs[3].parent = Some((None, parent.clone()));
                    room.zoomed_tab_id = None;
                    let shell = room.tabs[0].id.clone();
                    assert!(room.select_tab_by_id(&shell));
                    d.collapsed_agent_parents.insert(format!("local:{parent}"));

                    // The pinned remote leaf deliberately shares the last local agent's ID.
                    let mut remote = fixture_room(1, 0, 10);
                    let pinned = agent(&mut remote.tabs[0], AgentState::Idle);
                    assert_eq!(pinned, last);
                    remote.tabs[0].channel = Some(30);
                    remote.tabs[0].mode = ControlMode::Readonly;
                    d.machines[1].rooms[0] = remote;
                    d.scale.ui_prefs.pinned_agents.push(format!("remote:{pinned}"));

                    let mut bg = TabView::from_record(&tab_rec(90, true), (80, 24));
                    let bg_id = agent(&mut bg, AgentState::Done);
                    let mut child = TabView::from_record(&tab_rec(91, true), (80, 24));
                    agent(&mut child, AgentState::Done);
                    child.parent = Some((None, bg_id));
                    d.machines[0].background.extend([("rm_bg_cycle".into(), bg), ("rm_bg_cycle".into(), child)]);
                    d.bridge.test_attach_requests = Some(Default::default());
                    d.bridge.test_terminal_requests = Some(Default::default());
                    for host in ["stale", "offline"] {
                        let mut profile = HostProfile::local_default();
                        profile.id = host.into();
                        let mut machine = MachineView::new(profile);
                        machine.conn_state = connected(host);
                        machine.catalog_seq = Some(1);
                        let mut room = fixture_room(3, 0, 50);
                        let id = agent(&mut room.tabs[0], AgentState::Blocked);
                        d.scale.ui_prefs.pinned_agents.push(format!("{host}:{id}"));
                        machine.rooms.push(room);
                        d.machines.push(machine);
                    }
                    let mut removed = fixture_room(3, 0, 70);
                    let missing = agent(&mut removed.tabs[0], AgentState::Blocked);
                    d.scale.ui_prefs.pinned_agents.push(format!("local:{missing}"));
                    d.machines[0].rooms.push(removed);
                    let closing = agent(&mut d.machines[0].rooms[0].tabs[3], AgentState::Blocked);
                    d.scale.ui_prefs.pinned_agents.push(format!("local:{closing}"));
                    d.scale.ui_prefs.collapsed_sections.extend(
                        ["section:agents", "section:pinned", "status:needs_attention"].map(str::to_owned),
                    );
                    d.scale.ui_prefs_path = Some(prefs_path.clone());
                    d.agent_ui.invalidate();
                    let cached = d.agent_rows();
                    assert_eq!(cached.len(), 10);
                    d.machines[2].catalog_seq = None;
                    // Ensure the walk rechecks targets even if the row cache still contains them.
                    d.machines[0].rooms.pop();
                    d.machines[0].rooms[0].tabs[3].closing = true;
                    d.machines[3].conn_state = ConnectionState::Disconnected("offline".into());
                    assert!(Rc::ptr_eq(&cached, &d.agent_rows()));
                    cx.notify();
                    shell
                }));
                let check = |cx: &mut VisualTestContext, host: &str, room: u32, channel| {
                    cx.update(|window, app| {
                        let d = view.read(app);
                        active(d, host, room);
                        let (focused_host, tab) = d.active_terminal_target().unwrap();
                        assert_eq!((focused_host, tab.channel), (host, Some(channel)));
                        assert!(d.peek.is_none() && d.focus.is_focused(window));
                    });
                };
                let enter = Keystroke::parse("enter").unwrap();
                cx.update(|window, app| assert!(window.dispatch_keystroke(enter.clone(), app)));
                assert_eq!(std::mem::take(&mut *packets.borrow_mut()), [("local".into(), 14, vec![13])]);
                assert!(nav(cx, "down")); // shell → first, a read-only pane on another host
                check(cx, "remote", 1, 30);
                let prefs = UiPrefs::load(&prefs_path).unwrap();
                assert!(!prefs.collapsed_sections.contains("section:agents"));
                assert!(!prefs.collapsed_sections.contains("section:pinned"));
                assert!(prefs.collapsed_sections.contains("status:needs_attention"));

                cx.simulate_event(KeyDownEvent { keystroke: chord("down"), is_held: true });
                check(cx, "local", 2, 15); // one step from read-only, to the parent
                let prefs = UiPrefs::load(&prefs_path).unwrap();
                assert!(!prefs.collapsed_sections.contains("status:needs_attention"));
                let sentinel = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
                fs::File::options().write(true).open(&prefs_path).unwrap().set_modified(sentinel).unwrap();
                assert!(nav(cx, "down"));
                check(cx, "local", 2, 17); // the child shares the parent's split group
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(d.collapsed_agent_parents.is_empty());
                    assert!(d.visible_agent_rows(&d.agent_rows()).any(|row| {
                        row.entry.tab == d.active_terminal_target().unwrap().1.id
                    }));
                });
                assert_eq!(fs::metadata(&prefs_path).unwrap().modified().unwrap(), sentinel);
                assert!(packets.borrow().is_empty());
                cx.update(|window, app| assert!(window.dispatch_keystroke(enter, app)));
                assert_eq!(std::mem::take(&mut *packets.borrow_mut()), [("local".into(), 17, vec![13])]);

                let step_peek = |cx: &mut VisualTestContext, key, id| {
                    assert!(nav(cx, key));
                    cx.update(|_, app| {
                        let d = view.read(app);
                        let peek = d.peek.as_ref().unwrap();
                        assert_eq!(peek.tab.id, tab_rec(id, true).id);
                        assert_eq!(peek.tab.mode, ControlMode::Readonly);
                        assert!(peek.claim.is_none());
                    });
                };
                step_peek(cx, "down", 90);
                cx.update(|_, app| view.update(app, |d, _| {
                    d.bridge.test_terminal_requests.as_ref().unwrap().take();
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.mode = ControlMode::Readonly;
                    tab.control.conn_id = Some(1);
                }));
                step_peek(cx, "down", 91);
                cx.update(|_, app| {
                    use crate::host_bridge::TestTerminalRequest::Claim;
                    assert!(!view.read(app).bridge.test_terminal_requests.as_ref().unwrap().take()
                        .iter().any(|request| matches!(request, Claim(..))));
                });
                cx.update(|_, app| view.update(app, |d, _| {
                    let peek = d.peek.as_mut().unwrap();
                    peek.tab.channel = Some(91);
                    peek.claim = d.bridge.claim_peek(&peek.host, peek.tab.id.clone(), 1).map(|(_, claim)| claim);
                    peek.tab.mode = ControlMode::Control;
                }));
                assert!(nav(cx, "down"));
                check(cx, "local", 1, 10);
                cx.update(|_, app| {
                    use crate::host_bridge::TestTerminalRequest::*;
                    let mut requests = view.read(app).bridge.test_terminal_requests.as_ref().unwrap().take();
                    // Controlled room panes still resize normally when a different layout becomes visible.
                    requests.retain(|r| !matches!(r, Resize(_, ch, _, _) if *ch < 90));
                    let id = tab_rec(91, true).id;
                    assert_eq!(requests, [Claim("local".into(), id.clone(), true), Release("local".into(), id)]);
                });
                assert!(nav(cx, "down")); // forward wrap
                check(cx, "remote", 1, 30);
                assert!(nav(cx, "up")); // backward wrap
                check(cx, "local", 1, 10);
                step_peek(cx, "up", 91);
                step_peek(cx, "up", 90);
                for (key, host, room, channel) in [
                    ("up", "local", 2, 17),
                    ("up", "local", 2, 15),
                    ("up", "remote", 1, 30),
                ] {
                    assert!(nav(cx, key));
                    check(cx, host, room, channel);
                }
                cx.update(|_, app| view.update(app, |d, _| {
                    assert!(d.select_room_and_tab(&RoomKey {
                        host_id: "local".into(), room_id: room_id(2),
                    }, &shell));
                }));
                assert!(nav(cx, "up")); // shell → last
                check(cx, "local", 1, 10);
                assert!(packets.borrow().is_empty());
            }

            #[gpui::test]
            fn agent_nav_consumes_empty_and_sole_active_without_side_effects(cx: &mut TestAppContext) {
                let (view, cx, packets) = fixture(cx);
                let temp = tempfile::tempdir().unwrap();
                let file = temp.path().join("ui.json");
                let prefs = cx.update(|_, app| view.update(app, |d, _| {
                    d.scale.ui_prefs_path = Some(file.clone());
                    d.scale.ui_prefs.collapsed_sections.extend(
                        ["section:agents", "status:idle"].map(str::to_owned),
                    );
                    d.scale.ui_prefs.clone()
                }));
                for sole_active in [false, true] {
                    cx.update(|_, app| view.update(app, |d, _| {
                        let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                        tab.agent_profile = sole_active.then(|| "pi".into());
                        d.agent_ui.invalidate();
                        assert_eq!(d.agent_rows().len(), usize::from(sole_active));
                    }));
                    assert!(nav(cx, "down"));
                    assert!(nav(cx, "up"));
                    cx.update(|_, app| {
                        let d = view.read(app);
                        active(d, "local", 2);
                        assert_eq!(d.room().unwrap().focused_tab().unwrap().channel, Some(17));
                        assert_eq!(d.scale.ui_prefs, prefs);
                        assert!(d.test_tab_requests.is_empty());
                        assert!(d.peek.is_none() && d.machines.iter().all(|m| m.collapsed));
                    });
                    assert!(!file.exists());
                    assert!(packets.borrow().is_empty());
                }
                cx.simulate_keystrokes("secondary-shift-l");
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "local", 2);
                    assert!(d.section_collapsed("status:idle"));
                    assert!(!d.visible_agent_rows(&d.agent_rows()).any(|_| true));
                });
                // The retired chord can send PTY input on Ctrl-based platforms.
                packets.borrow_mut().clear();
                cx.simulate_keystrokes("right");
                let input = std::mem::take(&mut *packets.borrow_mut());
                assert!(matches!(&input[..], [(host, 17, bytes)] if host == "local" && !bytes.is_empty()));
                assert!(!file.exists());
                cx.update(|_, app| view.update(app, |d, _| {
                    d.room_mut().unwrap().focused_tab_mut().unwrap().agent_profile = None;
                    let target = &mut d.machines[1].rooms[1].tabs[1];
                    target.agent_profile = Some("pi".into());
                    target.channel = None;
                    d.agent_ui.invalidate();
                }));
                assert!(nav(cx, "up"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 2);
                    let tab = d.room().unwrap().focused_tab().unwrap();
                    assert_eq!(tab.id, d.machines[1].rooms[1].tabs[1].id);
                    assert_eq!(d.test_tab_requests, [crate::TestTabRequest::Attach(
                        "remote".into(), room_id(2), tab.id.clone(),
                    )]);
                    assert!(d.peek.is_none());
                });
                let saved = UiPrefs::load(&file).unwrap();
                assert!(!saved.collapsed_sections.contains("section:agents"));
                assert!(!saved.collapsed_sections.contains("status:idle"));
                assert!(packets.borrow().is_empty());
            }

            #[gpui::test]
            fn room_nav_expands_machines_without_writing_ui_prefs(cx: &mut TestAppContext) {
                let temp = tempfile::tempdir().unwrap();
                let file = temp.path().join("ui.json");
                let (view, cx, packets) = fixture(cx);
                let expected = cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.scale.ui_prefs.collapsed_sections.insert("section:agents".into());
                        d.scale.ui_prefs_path = Some(file.clone());
                        d.scale.ui_prefs.save(&file).unwrap();
                        d.scale.ui_prefs.clone()
                    })
                });
                let sentinel =
                    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(3600);
                let on_disk = std::fs::File::options().write(true).open(&file).unwrap();
                on_disk.set_modified(sentinel).unwrap();
                assert!(nav(cx, "right"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 1);
                    assert_eq!(d.scale.ui_prefs, expected);
                    assert!(!d.machines[1].collapsed && d.notice.is_none());
                });
                assert_eq!(UiPrefs::load(&file).unwrap(), expected);
                assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), sentinel);

                cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.scale.ui_prefs_path = Some(file.join("ui.json")); // regular file, not a directory
                    })
                });
                assert!(nav(cx, "left"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "local", 2);
                    assert_eq!(d.scale.ui_prefs, expected);
                    assert!(!d.machines[0].collapsed && d.notice.is_none());
                });
                assert!(packets.borrow().is_empty());
            }

            #[gpui::test]
            fn room_nav_ignores_blocked_and_stale_catalogs_until_resubscribed(
                cx: &mut TestAppContext,
            ) {
                let (view, cx, packets) = fixture(cx);
                let mut inbox = HostBridge::new(&[]).take_inbox();
                let (prefs, notice, hovered, pending) = cx.update(|_, app| {
                    view.update(app, |d, _| {
                        d.machines[0].rooms.clear();
                        d.machines[1].rooms.truncate(1);
                        d.active_room_id = None;
                        // An otherwise attachable tab on a cached but blocked machine.
                        let remote = &mut d.machines[1];
                        remote.conn_state =
                            ConnectionState::HostKeyMismatch("fixture mismatch".into());
                        let tab = remote.rooms[0].focused_tab_mut().unwrap();
                        tab.channel = None;
                        tab.attach_request = None;
                        let notice = ResetNotice {
                            notice_id: "fixture-reset".into(),
                            backup_file: "backup.json".into(),
                        };
                        d.machines[0].reset_notice = Some(notice.clone());
                        let hovered = RoomKey {
                            host_id: "remote".into(),
                            room_id: room_id(1),
                        };
                        d.hovered_room = Some(hovered.clone());
                        let pending = (hovered.clone(), tab_rec(30, true).id);
                        d.pending_select = Some(pending.clone());
                        (d.scale.ui_prefs.clone(), notice, hovered, pending)
                    })
                });
                cx.update(|window, app| {
                    view.update(app, |d, cx| {
                        assert!(!d.switch_room(RoomNavDir::Next, window, cx));
                    })
                });
                for state in [
                    ConnectionState::HostKeyMismatch("fixture mismatch".into()),
                    ConnectionState::Reconnecting {
                        attempt: 1,
                        reason: "fixture reconnect".into(),
                    },
                    connected("remote"),
                ] {
                    // Keep the blocked fixture's seq to exercise both halves of the filter.
                    if !matches!(state, ConnectionState::HostKeyMismatch(..)) {
                        cx.update(|_, app| {
                            view.update(app, |d, cx| {
                                d.handle_host_event(
                                    "remote",
                                    None,
                                    BridgeEvent::StateChanged(state),
                                    &mut inbox,
                                    cx,
                                );
                            })
                        });
                    }
                    assert!(nav(cx, "right"));
                    cx.update(|_, app| {
                        let d = view.read(app);
                        assert_eq!(
                            (d.active_host_id.as_str(), &d.active_room_id),
                            ("local", &None)
                        );
                        assert_eq!(d.scale.ui_prefs, prefs);
                        assert!(d.machines.iter().all(|m| m.collapsed));
                        assert!(
                            d.machines[1].rooms[0]
                                .focused_tab()
                                .unwrap()
                                .attach_request
                                .is_none()
                        );
                        assert_eq!(d.machines[0].reset_notice.as_ref(), Some(&notice));
                        assert_eq!(d.hovered_room.as_ref(), Some(&hovered));
                        assert_eq!(d.pending_select.as_ref(), Some(&pending));
                    });
                }
                // Replay a new catalog with the cached room deleted and a different room present.
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        // The earlier no-op checks cover pending select; remove it so the normal
                        // catalog reconciliation in this fixture cannot select a newly created room.
                        d.pending_select = None;
                        let mut catalog = Catalog::empty("remote");
                        catalog.rooms.push(room_rec(3, vec![tab_rec(50, true)]));
                        d.handle_host_event(
                            "remote",
                            None,
                            BridgeEvent::CatalogSubscribed {
                                conn_id: 1,
                                seq: 1,
                                catalog,
                                reset_notice: None,
                                activities: vec![],
                            },
                            &mut inbox,
                            cx,
                        );
                        assert_eq!(d.machines[1].catalog_seq, Some(1));
                        assert_eq!(d.machines[1].rooms.len(), 1);
                        assert_eq!(d.machines[1].rooms[0].id, room_id(3));
                        assert_eq!(d.active_room_id, None);
                        // Preserve a fresh hover/pending selection across successful keyboard routing.
                        let key = RoomKey {
                            host_id: "remote".into(),
                            room_id: room_id(3),
                        };
                        d.hovered_room = Some(key.clone());
                        d.pending_select = Some((key, tab_rec(50, true).id));
                    })
                });
                assert!(nav(cx, "right"));
                cx.update(|_, app| {
                    let d = view.read(app);
                    active(d, "remote", 3);
                    assert!(d.section_collapsed("section:rooms"));
                    assert!(d.machines[0].collapsed && !d.machines[1].collapsed);
                    assert_eq!(d.machines[0].reset_notice.as_ref(), Some(&notice));
                    let key = RoomKey {
                        host_id: "remote".into(),
                        room_id: room_id(3),
                    };
                    assert_eq!(d.hovered_room.as_ref(), Some(&key));
                    assert_eq!(
                        d.pending_select.as_ref(),
                        Some(&(key, tab_rec(50, true).id))
                    );
                    assert!(
                        d.room()
                            .unwrap()
                            .focused_tab()
                            .unwrap()
                            .attach_request
                            .is_some()
                    );
                });
                assert!(packets.borrow().is_empty());
            }
        }

        pub(crate) fn status(
            state: super::super::AgentState,
            app: Option<&str>,
        ) -> ddg_agents_proto::terminal::AgentStatus {
            ddg_agents_proto::terminal::AgentStatus {
                state,
                app: app.map(str::to_owned),
                kind: None,
                progress: None,
                title: None,
                msg: None,
                records: vec![],
                status_ms: 0,
            }
        }

        #[gpui::test]
        fn agent_list_disclosure_click_activation_and_hidden_spinner(cx: &mut TestAppContext) {
            use crate::{AgentState, StatusGroup, TabActivity, agent_list::AgentSection};
            use gpui::Modifiers;
            use std::rc::Rc;

            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            let prefs = tempfile::tempdir().unwrap();
            let prefs_path = prefs.path().join("ui.json");
            let (root, grandchild, selected) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    window.activate_window();
                    d.focus_ctl.window_active = true;
                    connected_terminals(d);
                    let selected = d.room().unwrap().focused_tab_id().unwrap().to_owned();
                    let status_for = |tab: &TabView, state| TabActivity {
                        tab_id: tab.id.clone(),
                        run_generation: 1,
                        agent_status: Some(ddg_agents_proto::terminal::AgentStatus {
                            status_ms: Desktop::agent_now_ms(),
                            ..status(state, None)
                        }),
                        foreground: None,
                        activity_seq: 1,
                        seen_seq: 0,
                    };
                    let root = &mut d.room_mut().unwrap().tabs[0];
                    root.runtime = super::super::TabRuntimeState::Exited {
                        status: "done".into(),
                    };
                    root.activity = Some(status_for(root, AgentState::Done));
                    let root = root.id.clone();
                    let mut add = |id, parent: &str, state| {
                        let mut record = super::tab_rec(id, true);
                        record.parent_session_id = Some(parent.into());
                        let mut tab = TabView::from_record(&record, (80, 24));
                        tab.activity = Some(status_for(&tab, state));
                        let id = tab.id.clone();
                        d.machines[0].background.push(("rm_bg_tree".into(), tab));
                        id
                    };
                    let child = add(41, &root, AgentState::Working);
                    let grandchild = add(42, &child, AgentState::Blocked);
                    add(43, &root, AgentState::Idle);

                    d.scale.ui_prefs.pinned_agents.push(format!("local:{root}"));
                    d.scale.ui_prefs_path = Some(prefs_path.clone());
                    d.scale.ui_prefs.collapsed_sections.insert("section:rooms".into());
                    d.scale.ui_prefs
                        .collapsed_sections
                        .insert("group:local:legacy".into());
                    d.scale.ui_prefs.ui_scale_pct = 110;
                    d.scale.ui_prefs.seeded_preset_ids.insert("pi".into());
                    d.agent_ui.invalidate();
                    d.focus.focus(window);

                    cx.notify();
                    (root, grandchild, selected)
                })
            });
            cx.run_until_parked();
            const CHILD: &str = "agent-row:local:ses_00000000000000000000000041";
            const GRANDCHILD: &str = "agent-row:local:ses_00000000000000000000000042";
            const SIBLING: &str = "agent-row:local:ses_00000000000000000000000043";
            const TOGGLE: &str = "agent-tree-toggle:local:ses_00000000000000000000000001";
            let branch = cx
                .debug_bounds("agent-guide:local:ses_00000000000000000000000042:0")
                .unwrap();
            let bounds = cx.debug_bounds(GRANDCHILD).unwrap();
            assert!(branch.size.height > px(12.) && branch.size.height <= bounds.size.height);
            assert!(cx.debug_bounds(CHILD).unwrap().center().y < bounds.center().y);
            assert!(bounds.center().y < cx.debug_bounds(SIBLING).unwrap().center().y);
            let full_tree = cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.spinner_task.is_some() && d.agent_age_task.is_some());
                d.agent_rows()
            });
            let visible = |cx: &mut VisualTestContext, id: &str| {
                cx.update(|_, app| {
                    let d = view.read(app);
                    d.visible_agent_rows(&d.agent_rows())
                        .any(|row| row.entry.tab == id)
                })
            };
            assert_eq!(full_tree[0].entry.state, AgentState::Done);
            assert_eq!(full_tree[0].section, AgentSection::Pinned);
            assert_eq!(full_tree[0].descendant_urgent, Some(StatusGroup::NeedsAttention));
            timer.advance_clock(std::time::Duration::from_secs(60));
            cx.run_until_parked();
            assert!(cx.update(|_, app| Rc::ptr_eq(&view.read(app).agent_rows(), &full_tree)));

            let click = |cx: &mut VisualTestContext, selector: &'static str| {
                let bounds = cx.debug_bounds(selector).unwrap();
                cx.simulate_click(bounds.center(), Modifiers::none());
                cx.run_until_parked();
            };
            click(cx, TOGGLE);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(
                    d.collapsed_agent_parents.contains(&format!("local:{root}")),
                    "parent control must receive click"
                );
                assert!(d.peek.is_none() && d.spinner_task.is_none());
                assert_eq!(d.active_terminal_target().unwrap().1.id, selected);
                assert_eq!(
                    d.room().unwrap().tabs[0]
                        .activity
                        .as_ref()
                        .unwrap()
                        .seen_seq,
                    0
                );
            });
            assert!(!visible(cx, &grandchild));
            click(cx, TOGGLE);
            assert!(visible(cx, &grandchild));
            click(cx, "section:pinned");
            assert!(!visible(cx, &root));
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.peek.is_none() && d.spinner_task.is_none() && d.agent_age_task.is_none());
                assert_eq!(d.active_terminal_target().unwrap().1.id, selected);
            });

            click(cx, "section:pinned");
            click(cx, TOGGLE);
            click(cx, "section:pinned");
            assert!(!visible(cx, &root));

            cx.simulate_keystrokes(if cfg!(target_os = "macos") {
                "cmd-shift-a"
            } else {
                "ctrl-shift-a"
            });
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    assert_eq!(d.peek.as_ref().unwrap().tab.id, grandchild);
                    d.close_peek(false);
                    cx.notify();
                })
            });
            cx.run_until_parked();
            assert!(visible(cx, &grandchild));
            click(cx, GRANDCHILD);
            cx.update(|_, app| {
                let d = view.read(app);
                assert_eq!(d.peek.as_ref().unwrap().tab.id, grandchild);
            });

            let saved = super::super::UiPrefs::load(&prefs_path).unwrap();
            assert_eq!(saved.ui_scale_pct, 110);
            assert!(saved.seeded_preset_ids.contains("pi"));
            assert!(saved.collapsed_sections.contains("group:local:legacy"));
            assert!(!saved.collapsed_sections.contains("section:pinned"));
        }

        #[gpui::test]
        fn agent_list_room_labels_follow_catalog_not_filtered_rows(cx: &mut TestAppContext) {
            use crate::{AgentState, Catalog, RoomKind, RoomRecord, RoomVisibility, TabActivity};

            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.machines[0].profile.label = "Host".into();
                    let mut source = split_room_rec();
                    source.tabs[1].agent_profile = Some("pi".into());
                    d.room_mut().unwrap().tabs[1].agent_profile = Some("pi".into());
                    let mut child = super::tab_rec(41, true);
                    child.agent_profile = Some("pi".into());
                    child.name = Some("rules-sol".into());
                    child.title = "Child session".into();
                    child.parent_session_id = Some(source.tabs[0].id.clone());
                    let mut grandchild = super::tab_rec(42, true);
                    grandchild.name = Some("plain-shell".into());
                    grandchild.parent_session_id = Some(child.id.clone());
                    let mut visible = super::tab_rec(43, true);
                    visible.agent_profile = Some("pi".into());
                    visible.parent_session_id = Some(grandchild.id.clone());
                    let mut destination = super::room_rec(2, vec![visible.clone()]);
                    destination.name = Some("Destination".into());
                    let mut status_only = super::tab_rec(44, true);
                    status_only.name = Some("status-only".into());
                    let background = RoomRecord {
                        id: "rm_bg_local".into(),
                        visibility: RoomVisibility::Hidden,
                        kind: RoomKind::Background,
                        ..super::room_rec(3, vec![child.clone(), grandchild.clone(), status_only.clone()])
                    };
                    let mut catalog = Catalog::empty("local");
                    for (i, (name, label)) in [
                        (None, "룸 1"),
                        (Some("Custom"), "Custom"),
                        (None, "룸 1"),
                        (Some(""), "Terminal"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        source.name = name.map(str::to_owned);
                        catalog.rooms =
                            vec![source.clone(), destination.clone(), background.clone()];
                        d.apply_catalog("local", 1, i as u64 + 1, catalog.clone(), cx);
                        // The nearest visible ancestor need not be selectable or emitted.
                        d.machines[0].rooms[0].tabs[0].closing = true;
                        let rows = d.agent_rows();
                        assert!(!rows.iter().any(|r| r.entry.tab == source.tabs[0].id));
                        let entry = |id: &str| {
                            &rows.iter().find(|r| r.entry.tab == id).unwrap_or_else(|| panic!("missing row for {id}")).entry
                        };
                        assert_eq!(entry(&source.tabs[1].id).room_label, label);
                        assert_eq!(entry(&child.id).room_label, label);
                        assert_eq!(entry(&grandchild.id).room_label, label);
                        assert_eq!(entry(&child.id).location, "Background · Host");
                        assert_eq!(entry(&child.id).room, background.id);
                        assert_eq!(entry(&visible.id).room_label, "Destination");
                    }

                    // Collapsing Pinned hides the family without changing its catalog labels.
                    let root = &mut d.machines[0].rooms[0].tabs[0];
                    root.closing = false;
                    root.agent_profile = Some("pi".into());
                    let root = root.id.clone();
                    d.scale.ui_prefs.pinned_agents.push(format!("local:{root}"));
                    d.scale.ui_prefs
                        .collapsed_sections
                        .insert("section:pinned".into());
                    d.agent_ui.invalidate();
                    let rows = d.agent_rows();
                    let family = [&root, &child.id, &grandchild.id, &visible.id];
                    for id in family {
                        let mut matching = rows.iter().filter(|r| &r.entry.tab == id);
                        let row = matching.next().unwrap();
                        assert!(row.pinned && matching.next().is_none());
                        if id != &visible.id {
                            assert_eq!(row.entry.room_label, "Terminal");
                        }
                    }
                    assert!(
                        !d.visible_agent_rows(&rows)
                            .any(|r| family.contains(&&r.entry.tab))
                    );

                    // Promotion keeps the same tab and parent keys but uses the new physical room.
                    catalog.rooms[2].tabs.retain(|t| t.id != child.id);
                    catalog.rooms[1].tabs.push(child.clone());
                    d.apply_catalog("local", 1, 5, catalog.clone(), cx);
                    let rows = d.agent_rows();
                    let promoted = &rows.iter().find(|r| r.entry.tab == child.id).unwrap().entry;
                    assert_eq!(promoted.key, format!("local:{}", child.id));
                    assert_eq!(
                        promoted.parent.as_deref(),
                        Some(format!("local:{root}").as_str())
                    );
                    assert!(!promoted.background);
                    assert_eq!(promoted.room, destination.id);
                    assert_eq!(promoted.room_label, "Destination");
                    assert_eq!(promoted.location, "Destination · Host");
                    assert_eq!(promoted.title, "rules-sol");
                    assert_eq!(promoted.sidebar_label(), "rules-sol");
                    let machine = d.active_machine().unwrap();
                    let tab = machine.rooms[1].tabs.iter().find(|t| t.id == child.id).unwrap();
                    assert_eq!(d.top_tab_label(machine, tab).name.as_ref(), "rules-sol");
                    assert_eq!(
                        rows.iter()
                            .find(|r| r.entry.tab == grandchild.id)
                            .unwrap()
                            .entry
                            .room_label,
                        "Destination"
                    );

                    let status_tab = d.machines[0].background.iter_mut()
                        .find(|(_, tab)| tab.id == status_only.id).unwrap();
                    status_tab.1.activity = Some(TabActivity {
                        tab_id: status_only.id.clone(),
                        run_generation: status_only.run_generation,
                        agent_status: Some(status(AgentState::Working, None)),
                        foreground: None,
                        activity_seq: 1,
                        seen_seq: 0,
                    });
                    catalog.rooms[1].tabs.extend([grandchild.clone(), status_only.clone()]);
                    catalog.rooms[2].tabs.clear();
                    d.apply_catalog("local", 1, 6, catalog, cx);
                    let rows = d.agent_rows();
                    assert!(!rows.iter().any(|r| r.entry.tab == grandchild.id));
                    let moved = &rows.iter().find(|r| r.entry.tab == status_only.id).unwrap().entry;
                    assert!(!moved.background);
                    assert_eq!(moved.sidebar_label(), "status-only");
                    let machine = d.active_machine().unwrap();
                    let tab = machine.rooms[1].tabs.iter().find(|t| t.id == grandchild.id).unwrap();
                    assert_eq!(d.top_tab_label(machine, tab).name.as_ref(), "plain-shell");
                })
            });
        }

        #[gpui::test]
        fn agent_list_room_labels_handle_remote_parents_orphans_and_cycles(
            cx: &mut TestAppContext,
        ) {
            use crate::{ConnectionState, HostProfile, MachineView};

            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, _| {
                    connected_terminals(d);
                    let parent = d.room().unwrap().tabs[0].id.clone();
                    let background = |id, host: Option<&str>, parent: Option<String>| {
                        let mut record = super::tab_rec(id, true);
                        record.parent_host_id = host.map(str::to_owned);
                        record.parent_session_id = parent;
                        (
                            "rm_bg_local".into(),
                            TabView::from_record(&record, (80, 24)),
                        )
                    };
                    let (mut first, mut second) =
                        (background(41, None, None), background(42, None, None));
                    first.1.parent = Some((None, second.1.id.clone()));
                    second.1.parent = Some((None, first.1.id.clone()));
                    let explicit = background(43, Some("remote-identity"), Some(parent.clone()));
                    let explicit_id = explicit.1.id.clone();
                    d.machines[0].background.extend([
                        first,
                        second,
                        explicit,
                        background(44, None, Some("orphan".into())),
                    ]);
                    let check = |d: &Desktop, remote: bool| {
                        let rows = d.build_agent_rows();
                        assert_eq!(rows.len(), 4);
                        for row in rows {
                            let entry = row.entry;
                            if remote && entry.tab == explicit_id {
                                assert_eq!(entry.room_label, "Remote workspace");
                                assert_eq!(
                                    entry.parent.unwrap(),
                                    format!("remote-profile:{parent}")
                                );
                            } else {
                                assert_eq!(entry.room_label, "Background", "{}", entry.tab);
                                if entry.tab == explicit_id {
                                    assert!(entry.parent.is_none());
                                }
                            }
                        }
                    };
                    check(d, false); // No machine with that host identity (local tab ID collides).
                    let mut profile = HostProfile::local_default();
                    profile.id = "remote-profile".into();
                    let mut remote = MachineView::new(profile);
                    remote.connected_host_id = Some("remote-identity".into());
                    let mut record = split_room_rec();
                    record.name = Some("Remote workspace".into());
                    remote.rooms.push(RoomView::from_record(
                        &record,
                        record
                            .tabs
                            .iter()
                            .map(|t| TabView::from_record(t, (80, 24)))
                            .collect(),
                    ));
                    d.machines.push(remote);
                    check(d, false); // Stale catalog/identity on a disconnected machine.
                    d.machines[1].catalog_seq = Some(0);
                    d.machines[1].conn_state = ConnectionState::Connected {
                        host_id: "remote-identity".into(),
                        conn_id: 2,
                        features: vec![],
                    };
                    check(d, true);
                })
            });
        }

        #[gpui::test]
        fn agent_list_renders_alias_or_room_and_preserves_tooltip_and_selection(cx: &mut TestAppContext) {
            use gpui::Modifiers;
            use std::time::Duration;

            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            cx.simulate_resize(size(px(1000.), px(700.)));
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    window.activate_window();
                    d.focus_ctl.window_active = true;
                    connected_terminals(d);
                    d.machines[0].profile.label = "Host".into();
                    d.layout.sidebar_base = 220.;
                    d.bridge.test_attach_requests = Some(Default::default());
                    let room = d.room_mut().unwrap();
                    room.name = Some("Workspace".into());
                    room.tabs[0].agent_profile = Some("pi".into());
                    let parent = room.tabs[0].id.clone();
                    for (id, name) in [
                        (41, Some("Child session")),
                        (42, Some("rules-sol")),
                        (43, Some("plan-sol")),
                        (44, None),
                    ] {
                        let mut child = super::tab_rec(id, true);
                        child.parent_session_id = Some(parent.clone());
                        child.name = name.map(str::to_owned);
                        child.title = "same Pi OSC title".into();
                        d.machines[0]
                            .background
                            .push(("rm_bg_local".into(), TabView::from_record(&child, (80, 24))));
                    }
                    d.agent_ui.invalidate();
                    cx.notify();
                })
            });
            cx.run_until_parked();
            let labels = |cx: &mut VisualTestContext| {
                for selector in [
                    "agent-row-text:local:ses_00000000000000000000000001:Workspace",
                    "agent-row-text:local:ses_00000000000000000000000041:Child session",
                    "agent-row-text:local:ses_00000000000000000000000042:rules-sol",
                    "agent-row-text:local:ses_00000000000000000000000043:plan-sol",
                    "agent-row-text:local:ses_00000000000000000000000044:Workspace",
                ] {
                    assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
                }
            };
            labels(cx);
            let row = cx
                .debug_bounds("agent-row-text:local:ses_00000000000000000000000041:Child session")
                .unwrap();
            cx.simulate_mouse_move(row.center(), None, Modifiers::none());
            cx.run_until_parked();
            timer.advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            assert!(
                cx.debug_bounds("agent-tooltip:Child session · Background · Host · Idle")
                    .is_some()
            );

            cx.update(|_, app| view.update(app, |d, cx| {
                d.layout.sidebar_base = 140.;
                cx.notify();
            }));
            cx.run_until_parked();
            labels(cx);
            let compact_row = cx
                .debug_bounds("agent-row-text:local:ses_00000000000000000000000041:Child session")
                .unwrap();
            assert!(compact_row.size.width < row.size.width);

            for (selector, alias) in [
                ("agent-row:local:ses_00000000000000000000000042", "rules-sol"),
                ("agent-row:local:ses_00000000000000000000000043", "plan-sol"),
            ] {
                let tab_id = selector.trim_start_matches("agent-row:local:");
                let row = cx.debug_bounds(selector).unwrap();
                cx.simulate_click(row.center(), Modifiers::none());
                cx.run_until_parked();
                assert!(cx.debug_bounds("peek-move").is_some());
                assert!(cx.debug_bounds("peek-promote").is_some());
                cx.update(|_, app| {
                    let d = view.read(app);
                    let peek = d.peek.as_ref().unwrap();
                    assert_eq!((peek.host.as_str(), peek.room.as_str()), ("local", "rm_bg_local"));
                    assert_eq!(peek.tab.id, tab_id);
                    assert_eq!(peek.tab.title, "same Pi OSC title");
                    assert_eq!(peek.tab.name.as_deref(), Some(alias));
                    assert_eq!(d.active_terminal_target().unwrap().1.id, tab_id);
                    assert!(matches!(
                        d.bridge.test_attach_requests.as_ref().unwrap().take().as_slice(),
                        [crate::host_bridge::TestTerminalRequest::Attach(host, tab, _, false, _)]
                            if host == "local" && tab == tab_id
                    ));
                });
            }
        }

        #[gpui::test]
        fn agent_list_canonical_name_is_shared_on_catalog_creation_and_update(cx: &mut TestAppContext) {
            use crate::{Catalog, RoomKind, RoomRecord, RoomVisibility};

            let (view, cx) = desktop(cx);
            cx.update(|window, app| view.update(app, |d, cx| {
                connected_terminals(d);
                d.bridge.test_attach_requests = Some(Default::default());
                let mut source = super::room_rec(1, vec![super::tab_rec(40, true)]);
                source.name = Some("Workspace".into());
                source.tabs[0].agent_profile = Some("pi".into());
                let mut child = super::tab_rec(41, true);
                child.parent_session_id = Some(source.tabs[0].id.clone());
                let mut background = RoomRecord {
                    id: "rm_bg_local".into(),
                    visibility: RoomVisibility::Hidden,
                    kind: RoomKind::Background,
                    ..super::room_rec(3, vec![child.clone()])
                };
                let long = "가".repeat(80);
                let mut catalog = Catalog::empty("local");
                for (i, (raw, alias)) in [
                    (format!("\u{202e}\u{7}{}", "가".repeat(100)), Some(long.as_str())),
                    ("  \u{202e} tidy\u{7}  ".into(), Some("tidy")),
                    ("  \u{202e} tidy\u{7}  ".into(), Some("tidy")),
                    (" \t\u{202e}\u{7} ".into(), None),
                ]
                .into_iter()
                .enumerate()
                {
                    let osc = if i < 2 { "π - shared" } else { "π - updated" };
                    source.tabs[0].title = osc.into();
                    background.tabs[0].title = osc.into();
                    source.tabs[0].name = Some(raw.clone());
                    background.tabs[0].name = Some(raw);
                    catalog.rooms = vec![source.clone(), background.clone()];
                    d.apply_catalog("local", 1, i as u64 + 1, catalog.clone(), cx);

                    let machine = d.active_machine().unwrap();
                    let visible = &machine.rooms[0].tabs[0];
                    let bg = &machine.background[0].1;
                    let rows = d.agent_rows();
                    let entry = |id: &str| &rows.iter().find(|r| r.entry.tab == id).unwrap().entry;
                    for tab in [visible, bg] {
                        let row = entry(&tab.id);
                        assert_eq!(tab.name.as_deref(), alias);
                        assert_eq!(row.name.as_deref(), alias);
                        assert_eq!(row.title, alias.unwrap_or(osc));
                        assert_eq!(row.sidebar_label(), alias.unwrap_or("Workspace"));
                        assert_eq!(d.top_tab_label(machine, tab).name.as_ref(), alias.unwrap_or("pi"));
                    }
                    if i == 0 {
                        d.select_agent(entry(&child.id), window);
                    }
                    let peek = d.peek.as_ref().unwrap();
                    assert_eq!(peek.tab.id, child.id);
                    assert_eq!(peek.tab.run_generation, child.run_generation);
                    assert_eq!(peek.tab.name.as_deref(), alias);
                    assert_eq!(peek.tab.title, osc);
                    assert_eq!(peek.tab.display_title(80), alias.unwrap_or(osc));
                }
            }));
        }

        #[gpui::test]
        fn agent_list_preserves_exited_error_and_does_not_assume_remote_parent_is_local(
            cx: &mut TestAppContext,
        ) {
            use crate::{AgentState, StatusGroup, TabActivity, agent_list::AgentSection};
            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, _| {
                    connected_terminals(d);
                    let tabs = &mut d.room_mut().unwrap().tabs;
                    tabs[0].agent_profile = Some("pi".into());
                    tabs[1].parent = Some((Some("missing-remote".into()), tabs[0].id.clone()));
                    tabs[1].runtime = super::super::TabRuntimeState::Exited {
                        status: "error".into(),
                    };
                    tabs[1].activity = Some(TabActivity {
                        tab_id: tabs[1].id.clone(),
                        run_generation: 1,
                        agent_status: Some(status(AgentState::Error, None)),
                        foreground: None,
                        activity_seq: 1,
                        seen_seq: 1,
                    });
                    let rows = d.build_agent_rows();
                    assert_eq!(rows.len(), 2);
                    assert_eq!(rows[0].entry.state, AgentState::Error);
                    assert_eq!(
                        rows[0].section,
                        AgentSection::Status(StatusGroup::NeedsAttention)
                    );
                    assert!(rows[0].entry.parent.is_none());
                    assert!(rows.iter().all(|row| row.depth == 0));
                })
            });
        }

        #[gpui::test]
        fn agent_list_pinned_section_interactions_and_persistence(cx: &mut TestAppContext) {
            use crate::{
                AgentState, BridgeMessage, ConnectionState, ControlMode, HostProfile, MachineView,
                StatusGroup, TabActivity, UiPrefs, agent_list::AgentSection,
            };
            use gpui::Modifiers;
            use std::{fs, rc::Rc, time::SystemTime};

            let prefs_dir = tempfile::tempdir().unwrap();
            let prefs_path = prefs_dir.path().join("ui.json");
            let legacy = br#"{
                "schema_version":2,"ui_scale_pct":100,"agent_sort":"manual",
                "manual_agent_order":["local:ses_00000000000000000000000042","local:ses_00000000000000000000000041"],
                "pinned_agents":["local:ses_00000000000000000000000042","local:ses_00000000000000000000000041"],
                "collapsed_sections":["section:pinned","section:rooms","section:agents","group:local:legacy"],
                "seeded_preset_ids":["pi"],
                "notifications":{"sound_enabled":false}
            }"#;
            fs::write(&prefs_path, legacy).unwrap();
            let (view, cx) = desktop_with_prefs(cx, UiPrefs::load(&prefs_path).unwrap());
            let activity = |tab: &TabView, state| TabActivity {
                tab_id: tab.id.clone(),
                run_generation: tab.run_generation,
                agent_status: Some(ddg_agents_proto::terminal::AgentStatus {
                    status_ms: Desktop::agent_now_ms(),
                    ..status(state, None)
                }),
                foreground: None,
                activity_seq: 1,
                seen_seq: 0,
            };
            let background = |id, state| {
                let mut tab = TabView::from_record(&super::tab_rec(id, true), (80, 24));
                tab.activity = Some(activity(&tab, state));
                ("rm_bg_pins".into(), tab)
            };
            let (root, working, grandchild, done, blocked, remote, selected) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    window.activate_window();
                    d.focus_ctl.window_active = true;
                    connected_terminals(d);
                    let selected = d.room().unwrap().focused_tab_id().unwrap().to_owned();
                    let root = &mut d.room_mut().unwrap().tabs[0];
                    root.activity = Some(activity(root, AgentState::Idle));
                    let root_id = root.id.clone();
                    let mut working = background(41, AgentState::Working);
                    working.1.parent = Some((None, root_id.clone()));
                    let mut grandchild = background(46, AgentState::Idle);
                    grandchild.1.parent = Some((None, working.1.id.clone()));
                    let grandchild_key = format!("local:{}", grandchild.1.id);
                    let done = background(42, AgentState::Done);
                    let blocked = background(43, AgentState::Blocked);
                    let visible_parent = background(44, AgentState::Done);
                    let mut visible_child = background(45, AgentState::Idle);
                    visible_child.1.parent = Some((None, visible_parent.1.id.clone()));
                    let working_key = format!("local:{}", working.1.id);
                    let done_key = format!("local:{}", done.1.id);
                    let blocked_key = format!("local:{}", blocked.1.id);
                    let remote_key = format!("remote:{}", working.1.id);
                    let mut profile = HostProfile::local_default();
                    profile.id = "remote".into();
                    let mut remote = MachineView::new(profile);
                    remote.catalog_seq = Some(0);
                    remote.conn_state = ConnectionState::Connected {
                        host_id: "remote".into(),
                        conn_id: 2,
                        features: vec![],
                    };
                    remote.background.push(background(41, AgentState::Idle));
                    d.machines.push(remote);
                    d.machines[0].background.extend([
                        working,
                        grandchild,
                        done,
                        blocked,
                        visible_parent,
                        visible_child,
                    ]);
                    d.scale.ui_prefs_path = Some(prefs_path.clone());
                    d.agent_ui.invalidate();
                    d.focus.focus(window);

                    cx.notify();
                    (
                        format!("local:{root_id}"),
                        working_key,
                        grandchild_key,
                        done_key,
                        blocked_key,
                        remote_key,
                        selected,
                    )
                })
            });
            cx.run_until_parked();
            const WORK_ROW: &str = "agent-row:local:ses_00000000000000000000000041";
            const WORK_PIN: &str = "agent-pin:local:ses_00000000000000000000000041";
            const ROOT_ROW: &str = "agent-row:local:ses_00000000000000000000000001";
            const ROOT_PIN: &str = "agent-pin:local:ses_00000000000000000000000001";
            const ROOT_TOGGLE: &str = "agent-tree-toggle:local:ses_00000000000000000000000001";
            const DONE_ROW: &str = "agent-row:local:ses_00000000000000000000000042";
            let click = |cx: &mut VisualTestContext, selector: &'static str| {
                let bounds = cx
                    .debug_bounds(selector)
                    .unwrap_or_else(|| panic!("missing {selector}"));
                cx.simulate_click(bounds.center(), Modifiers::none());
                cx.run_until_parked();
            };
            let key = |cx: &mut VisualTestContext, name: &str| {
                cx.simulate_keystrokes(name);
                cx.run_until_parked();
            };
            let pinned_order = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    view.read(app)
                        .agent_rows()
                        .iter()
                        .take_while(|r| r.pinned)
                        .map(|r| r.entry.key.clone())
                        .collect::<Vec<_>>()
                })
            };
            let headers = [
                "section:pinned",
                "status:needs_attention",
                "status:working",
                "status:done",
                "status:idle",
            ];
            let header_y = headers.map(|id| cx.debug_bounds(id).unwrap().center().y);
            assert!(header_y.windows(2).all(|p| p[0] < p[1]));
            assert!(cx.debug_bounds(DONE_ROW).is_none());
            assert!(cx.debug_bounds(WORK_PIN).is_none());
            assert_eq!(pinned_order(cx), [done.as_str()]);
            assert_eq!(fs::read(&prefs_path).unwrap(), legacy);

            let hover = |cx: &mut VisualTestContext, selector: &'static str, id: &str| {
                let bounds = cx.debug_bounds(selector).unwrap();
                cx.simulate_mouse_move(bounds.center(), None, Modifiers::none());
                cx.run_until_parked();
                cx.update(|_, app| {
                    assert_eq!(view.read(app).hovered_agent.as_deref(), Some(id));
                });
            };
            assert!(cx.debug_bounds(ROOT_PIN).is_none());

            let normal = cx.update(|window, _| window.viewport_size());
            cx.simulate_resize(size(px(260.), normal.height));
            assert!(cx.debug_bounds("sidebar").unwrap().size.width <= px(crate::SIDEBAR_COMPACT_MAX));
            hover(cx, ROOT_ROW, &root);
            assert!(cx.debug_bounds(ROOT_PIN).is_none());

            cx.simulate_resize(normal);
            hover(cx, WORK_ROW, &working);
            assert!(cx.debug_bounds(WORK_PIN).is_none());
            hover(cx, ROOT_ROW, &root);
            for selector in [
                "agent-move:local:ses_00000000000000000000000001:up",
                "agent-move:local:ses_00000000000000000000000001:down",
            ] {
                assert!(cx.debug_bounds(selector).is_none(), "unexpected {selector}");
            }
            click(cx, ROOT_PIN);

            let family_pinned_order = [
                done.as_str(),
                root.as_str(),
                working.as_str(),
                grandchild.as_str(),
            ];
            assert_eq!(pinned_order(cx), family_pinned_order);
            hover(cx, WORK_ROW, &working);
            assert!(cx.debug_bounds(WORK_PIN).is_none());
            let bytes = fs::read(&prefs_path).unwrap();
            let saved: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(saved.get("agent_sort").is_none());
            assert!(saved.get("manual_agent_order").is_none());
            assert_eq!(saved["seeded_preset_ids"], serde_json::json!(["pi"]));
            assert_eq!(saved["notifications"]["sound_enabled"], false);
            assert_eq!(saved["pinned_agents"], serde_json::json!([done, working, root]));
            cx.update(|_, app| {
                view.update(app, |d, _| {
                    let rows = d.agent_rows();
                    d.toggle_agent_pin(&working); // The legacy child pin is ignored, not removed.
                    d.toggle_agent_pin(&grandchild); // An inherited pin cannot be toggled either.
                    assert!(Rc::ptr_eq(&rows, &d.agent_rows()));
                })
            });
            assert_eq!(fs::read(&prefs_path).unwrap(), bytes);

            // A raw reload with only retired fields changed leaves the cached tree intact.
            let mut legacy_reload = saved;
            legacy_reload["agent_sort"] = "grouped".into();
            legacy_reload["manual_agent_order"] = serde_json::json!([done, working]);
            let legacy_bytes = serde_json::to_vec(&legacy_reload).unwrap();
            fs::write(&prefs_path, &legacy_bytes).unwrap();
            let mut inbox = HostBridge::new(&[]).take_inbox();
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let tree = d.agent_rows();
                    assert!(!d.apply_bridge_message(
                        BridgeMessage::UiPrefsReloaded(UiPrefs::load(&prefs_path).unwrap()),
                        &mut inbox,
                        cx,
                    ));
                    assert!(Rc::ptr_eq(&tree, &d.agent_rows()));
                })
            });
            assert_eq!(fs::read(&prefs_path).unwrap(), legacy_bytes);
            assert_eq!(pinned_order(cx), family_pinned_order);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.peek.is_none() && d.spinner_task.is_some());
                assert_eq!(d.active_terminal_target().unwrap().1.id, selected);
                assert_eq!(
                    d.machines[0].background[0]
                        .1
                        .activity
                        .as_ref()
                        .unwrap()
                        .seen_seq,
                    0
                );
                assert!(!d.section_collapsed("section:pinned"));
                let rows = d.agent_rows();
                let other = rows.iter().find(|row| row.entry.key == remote).unwrap();
                let local = rows.iter().find(|row| row.entry.key == working).unwrap();
                assert_eq!(other.entry.tab, local.entry.tab);
                assert!(!other.pinned);
            });

            let late = cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut child = background(47, AgentState::Idle);
                    child.1.parent = Some((None, working.strip_prefix("local:").unwrap().into()));
                    let key = format!("local:{}", child.1.id);
                    d.machines[0].background.push(child);
                    d.agent_ui.invalidate();
                    cx.notify();
                    key
                })
            });
            cx.run_until_parked();
            assert_eq!(
                pinned_order(cx),
                [
                    done.as_str(),
                    root.as_str(),
                    working.as_str(),
                    grandchild.as_str(),
                    late.as_str(),
                ]
            );
            assert_eq!(fs::read(&prefs_path).unwrap(), legacy_bytes);

            // GPUI's debug bounds can retain selectors from earlier frames.
            let visible_descendants = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    let d = view.read(app);
                    d.visible_agent_rows(&d.agent_rows())
                        .filter(|row| [&working, &grandchild, &late].contains(&&row.entry.key))
                        .count()
                })
            };
            click(cx, ROOT_TOGGLE);
            assert_eq!(visible_descendants(cx), 0);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.collapsed_agent_parents.contains(&root));
                let rows = d.agent_rows();
                let root = rows.iter().find(|row| row.entry.key == root).unwrap();
                assert_eq!(root.descendant_urgent, Some(StatusGroup::Working));
                assert!(d.spinner_task.is_none());
            });
            click(cx, ROOT_TOGGLE);
            assert_eq!(visible_descendants(cx), 3);

            click(cx, "section:pinned");
            let assert_pinned_collapsed = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    let d = view.read(app);
                    assert!(d.section_collapsed("section:pinned"));
                    assert!(!d.visible_agent_rows(&d.agent_rows()).any(|row| row.pinned));
                    assert!(d.spinner_task.is_none());
                });
            };
            assert_pinned_collapsed(cx);
            click(cx, "section:pinned");
            click(cx, "section:pinned");
            assert_pinned_collapsed(cx);
            click(cx, "section:pinned");
            let input = cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.room_mut().unwrap().tabs[1].mode = ControlMode::Control;
                    cx.notify();
                    observe_input(d)
                })
            });
            cx.run_until_parked();

            let bytes = fs::read(&prefs_path).unwrap();
            let sentinel = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
            fs::File::options()
                .write(true)
                .open(&prefs_path)
                .unwrap()
                .set_modified(sentinel)
                .unwrap();
            let state = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    let d = view.read(app);
                    let (host, tab) = d.active_terminal_target().unwrap();
                    assert_eq!(tab.id, selected);
                    assert!(d.peek.is_none());
                    (
                        d.agent_rows().iter().map(|r| r.entry.key.clone()).collect::<Vec<_>>(),
                        host.to_owned(),
                        d.active_room_id.clone(),
                        d.scale.ui_prefs.clone(),
                    )
                })
            };
            for shortcut in ["m", "alt-down", "alt-up"] {
                let before = state(cx);
                let previous_inputs = input.borrow().len();
                key(cx, shortcut);
                assert_eq!(state(cx), before, "{shortcut}");
                assert_eq!(fs::read(&prefs_path).unwrap(), bytes, "{shortcut}");
                assert_eq!(fs::metadata(&prefs_path).unwrap().modified().unwrap(), sentinel);
                assert_eq!(input.borrow().len(), previous_inputs + 1, "{shortcut}");
            }

            let click_root_pin = |cx: &mut VisualTestContext| {
                hover(cx, ROOT_ROW, &root);
                click(cx, ROOT_PIN);
            };
            cx.update(|_, app| {
                view.update(app, |d, _| {
                    d.scale.ui_prefs.collapsed_sections.insert("status:working".into());
                })
            });
            click_root_pin(cx);
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(!d.section_collapsed("status:working"));
                let rows = d.agent_rows();
                let family = rows
                    .iter()
                    .filter(|r| r.section == AgentSection::Status(StatusGroup::Working))
                    .map(|r| (r.entry.key.as_str(), r.depth, r.pinned))
                    .collect::<Vec<_>>();
                assert_eq!(
                    family,
                    [
                        (root.as_str(), 0, false),
                        (working.as_str(), 1, false),
                        (grandchild.as_str(), 2, false),
                        (late.as_str(), 2, false),
                    ]
                );
            });
            assert_eq!(pinned_order(cx), [done.as_str()]);
            assert_eq!(
                UiPrefs::load(&prefs_path).unwrap().pinned_agents,
                [done.as_str(), working.as_str()]
            );
            click_root_pin(cx);

            // Pinned Working is ahead in display order, but unpinned Blocked wins the jump.
            let jump = |cx: &mut VisualTestContext, pin_blocked: bool| {
                if pin_blocked {
                    cx.update(|_, app| {
                        view.update(app, |d, _| {
                            d.toggle_agent_pin(&blocked);
                            d.toggle_section("section:pinned");
                        })
                    });
                }
                key(
                    cx,
                    if cfg!(target_os = "macos") { "cmd-shift-a" } else { "ctrl-shift-a" },
                );
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        let peek = d.peek.as_ref().unwrap();
                        assert_eq!(format!("{}:{}", peek.host, peek.tab.id), blocked);
                        assert!(d.section_collapsed("section:agents"));
                        assert!(!d.section_collapsed("section:pinned"));
                        d.close_peek(false);

                        cx.notify();
                    })
                });
                cx.run_until_parked();

            };
            jump(cx, false);
            jump(cx, true);

            click(cx, "status:done");
            click(cx, "section:pinned");
            let saved = UiPrefs::load(&prefs_path).unwrap();
            assert_eq!(
                saved.pinned_agents,
                [
                    done.as_str(),
                    working.as_str(),
                    root.as_str(),
                    blocked.as_str(),
                ]
            );
            assert_eq!(
                saved.collapsed_sections,
                [
                    "section:pinned",
                    "section:rooms",
                    "section:agents",
                    "status:done",
                    "group:local:legacy"
                ]
                .map(str::to_owned)
                .into()
            );
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.collapsed_agent_parents.insert(root.clone());
                    d.save_ui_prefs();
                    assert_eq!(UiPrefs::load(&prefs_path).unwrap(), saved);

                    let mut reloaded = saved.clone();
                    reloaded.pinned_agents.retain(|key| key == &working);
                    assert!(d.apply_bridge_message(
                        BridgeMessage::UiPrefsReloaded(reloaded),
                        &mut inbox,
                        cx
                    ));
                    assert!(
                        d.agent_rows()
                            .iter()
                            .all(|r| r.section != AgentSection::Pinned)
                    );
                    assert!(d.section_collapsed("section:pinned"));
                    assert!(d.apply_bridge_message(
                        BridgeMessage::UiPrefsReloaded(saved.clone()),
                        &mut inbox,
                        cx
                    ));
                    assert_eq!(d.agent_rows()[0].section, AgentSection::Pinned);
                    assert!(!d.visible_agent_rows(&d.agent_rows()).any(|r| r.pinned));

                    d.toggle_agent_pin(&remote);
                    assert!(d.section_collapsed("section:agents"));
                    assert!(d.scale.ui_prefs.pinned_agents.contains(&working));
                    assert!(d.scale.ui_prefs.pinned_agents.contains(&remote));
                    let connected = std::mem::replace(
                        &mut d.machines[1].conn_state,
                        ConnectionState::Disconnected("test".into()),
                    );
                    d.agent_ui.invalidate();
                    assert!(!d.agent_rows().iter().any(|r| r.entry.key == remote));
                    assert!(d.scale.ui_prefs.pinned_agents.contains(&remote));
                    d.machines[1].conn_state = connected;
                    d.agent_ui.invalidate();
                    assert!(d.agent_rows().iter().any(|r| r.entry.key == remote && r.pinned));

                    let mut capped = saved.clone();
                    capped
                        .pinned_agents
                        .extend((capped.pinned_agents.len()..256).map(|i| format!("missing:{i}")));
                    d.apply_bridge_message(
                        BridgeMessage::UiPrefsReloaded(capped.clone()),
                        &mut inbox,
                        cx,
                    );
                    let disk = std::fs::read(&prefs_path).unwrap();
                    d.toggle_agent_pin(&remote);
                    assert_eq!(d.scale.ui_prefs, capped);
                    assert_eq!(std::fs::read(&prefs_path).unwrap(), disk);
                })
            });
        }

        #[gpui::test]
        fn spinner_tick_repaints_only_the_sibling_layer(cx: &mut TestAppContext) {
            use super::super::{AgentState, PERF, SPINNER_INTERVAL, TEST_PERF, TabActivity};
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            TEST_PERF.set(true);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    window.activate_window();
                    d.focus_ctl.window_active = true;
                    connected_terminals(d);
                    let mut worker = TabView::from_record(&super::tab_rec(43, true), (80, 24));
                    worker.activity = Some(TabActivity {
                        tab_id: worker.id.clone(),
                        run_generation: 1,
                        agent_status: Some(status(AgentState::Working, Some("agy"))),
                        foreground: None,
                        activity_seq: 1,
                        seen_seq: 1,
                    });
                    d.machines[0]
                        .background
                        .push(("rm_bg_worker".into(), worker));
                    d.scale.ui_prefs.collapsed_sections.insert("section:rooms".into());
                    d.agent_ui.invalidate();
                    cx.notify();
                })
            });
            cx.run_until_parked();
            let (clock, slots) = cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.spinner_task.is_some());
                let slots = d.spinner_slots.borrow().clone();
                assert!(!slots.is_empty(), "real background working badge");
                (d.spinner.clone(), slots)
            });
            let startup = PERF.with_borrow_mut(std::mem::take);
            assert!(
                startup.desktop_renders > 0 && startup.panes.values().any(|pane| pane.frames > 0)
            );
            let frame = cx.update(|_, app| clock.read(app).frame);
            timer.advance_clock(SPINNER_INTERVAL);
            cx.run_until_parked();
            let tick = PERF.with_borrow_mut(std::mem::take);
            assert_eq!(tick.notifies.get("spinner"), Some(&1));
            assert!(tick.spinner_renders > 0);
            assert_eq!(tick.desktop_renders, 0);
            assert!(tick.panes.is_empty());
            cx.update(|_, app| {
                let clock = clock.read(app);
                assert_eq!(clock.frame, (frame + 1) % 8);
                assert_eq!(clock.slots.borrow().as_slice(), slots);
            });

            cx.deactivate_window();
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(!d.focus_ctl.window_active);
                assert!(d.spinner_task.is_some() && !d.spinner_slots.borrow().is_empty());
            });
            PERF.with_borrow_mut(std::mem::take);
            timer.advance_clock(SPINNER_INTERVAL);
            cx.run_until_parked();
            let inactive = PERF.with_borrow_mut(std::mem::take);
            assert_eq!(inactive.notifies.get("spinner"), Some(&1));
            assert_eq!(inactive.desktop_renders, 0);
            assert!(inactive.panes.is_empty());
            assert_eq!(cx.update(|_, app| clock.read(app).frame), (frame + 2) % 8);
            TEST_PERF.set(false);
        }

        #[gpui::test]
        fn immediate_bridge_drain_is_limited_to_isolated_active_tab_data(cx: &mut TestAppContext) {
            use super::super::{
                BRIDGE_IMMEDIATE_INTERVAL, BRIDGE_IMMEDIATE_MAX_BYTES, BridgeEvent, BridgeMessage,
                TabFrame,
            };
            use std::time::Duration;
            let (view, cx) = desktop(cx);
            cx.update(|_, app| view.update(app, |d, _| {
                connected_terminals(d);
                let (host, tab) = d.active_terminal_target().unwrap();
                let channel = tab.channel.unwrap();
                let stream = |tab_id: &str, channel, generation, frame| BridgeMessage::Host(
                    host.into(), generation, BridgeEvent::TabStream { tab_id: tab_id.into(), channel, frame },
                );
                let data = |len| TabFrame::Data(vec![b'x'; len].into());
                let active = stream(&tab.id, channel, None, data(BRIDGE_IMMEDIATE_MAX_BYTES));
                let eligible = |message: &BridgeMessage| d.should_drain_bridge_immediately(message, true, 0, None);
                assert!(eligible(&active));
                assert!(d.should_drain_bridge_immediately(&active, true, 0, Some(BRIDGE_IMMEDIATE_INTERVAL)));
                assert!(!d.should_drain_bridge_immediately(&active, false, 0, None));
                assert!(!d.should_drain_bridge_immediately(&active, true, 1, None));
                assert!(!d.should_drain_bridge_immediately(&active, true, 0, Some(Duration::ZERO)));
                assert!(!eligible(&stream(&tab.id, channel, None, data(0))));
                assert!(!eligible(&stream(&tab.id, channel, None, data(BRIDGE_IMMEDIATE_MAX_BYTES + 1))));
                let inactive = d.room().unwrap().tabs.iter().find(|other| other.id != tab.id).unwrap();
                assert!(!eligible(&stream(&inactive.id, inactive.channel.unwrap(), None, data(1))));
                assert!(!eligible(&stream(&tab.id, channel + 1, None, data(1))));
                assert!(!eligible(&stream(&tab.id, channel, Some(999), data(1))));
                assert!(!eligible(&stream(&tab.id, channel, None, TabFrame::Resize(40, 12))));
            }));
        }

        #[gpui::test]
        fn queued_stream_yields_and_retains_order_without_rebuilding_the_sidebar(
            cx: &mut TestAppContext,
        ) {
            use super::super::{BridgeEvent, BridgeMessage, PERF, TEST_PERF, TabFrame};
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            TEST_PERF.set(true);
            let (tab_id, other_slot, sidebar) = cx.update(|_, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    cx.notify();
                    let tabs = &d.room().unwrap().tabs;
                    (tabs[1].id.clone(), tabs[2].id.clone(), d.agent_rows())
                })
            });
            cx.run_until_parked();
            PERF.with_borrow_mut(std::mem::take);

            // GPUI's test platform does not emit display callbacks; exercise the
            // production queued wakeup and occluded-window fallback instead.
            timer.advance_clock(std::time::Duration::from_millis(128));
            cx.run_until_parked();
            assert_eq!(PERF.with_borrow(|p| p.drains), 0);

            cx.update(|_, app| {
                let d = view.read(app);
                let enqueue = |generation, frame| {
                    d.bridge.enqueue_test(BridgeMessage::Host(
                        "local".into(),
                        generation,
                        BridgeEvent::TabStream {
                            tab_id: tab_id.clone(),
                            channel: 11,
                            frame,
                        },
                    ))
                };
                enqueue(Some(999), TabFrame::Data(b"STALE".to_vec().into()));
                enqueue(None, TabFrame::Data(b"before".to_vec().into()));
                for _ in 0..5 {
                    enqueue(
                        None,
                        TabFrame::Data(vec![0; ddg_agents_proto::frame::DATA_CHUNK].into()),
                    );
                }
                enqueue(None, TabFrame::Resize(40, 12));
                enqueue(None, TabFrame::Data(b"-close".to_vec().into()));
                enqueue(None, TabFrame::Close(String::new()));
                enqueue(None, TabFrame::Data(b"TOO-LATE".to_vec().into()));
            });
            cx.run_until_parked();
            let wait = std::time::Duration::from_millis(32);
            timer.advance_clock(wait);
            cx.run_until_parked();
            assert_eq!(PERF.with_borrow(|p| p.drains), 1);
            cx.update(|_, app| {
                let d = view.read(app);
                assert_eq!(test_tab(d, &tab_id).channel, Some(11));
            });
            for _ in 0..12 {
                timer.advance_clock(wait);
                cx.run_until_parked();
                if PERF.with_borrow(|p| p.messages) == 11 {
                    break;
                }
            }
            cx.update(|_, app| {
                let d = view.read(app);
                let tab = test_tab(d, &tab_id);
                assert_eq!(tab.channel, None);
                assert_eq!(tab.size, (40, 12));
                let text = tab.vt.as_ref().unwrap().plain_text();
                assert!(text.contains("before-close"), "{text}");
                assert!(!text.contains("STALE") && !text.contains("TOO-LATE"));
                assert!(std::rc::Rc::ptr_eq(&sidebar, &d.agent_rows()));
                let other = test_tab(d, &other_slot);
                let other_pane = other.surface.id;
                assert_eq!(
                    PERF.with_borrow(|p| p.panes.get(&other_pane).map_or(0, |s| s.frames)),
                    0
                );
            });
            let perf = PERF.with_borrow_mut(std::mem::take);
            assert!(perf.budget_yields > 0 && perf.drains >= 2);
            assert_eq!(perf.messages, 11);
            assert_eq!(perf.empty_drains, 0);
            assert_eq!(perf.sidebar_rebuilds, 0);
            TEST_PERF.set(false);
        }

        #[gpui::test]
        fn early_stream_replay_returns_credit_once_on_apply_or_discard(cx: &mut TestAppContext) {
            use super::super::{
                BridgeEvent, BridgeMessage, ControlMode, QueuedMessage, TabFrame, TabStreamHandle,
                host_bridge::TabData,
            };
            use std::sync::{Arc, Mutex};
            let (view, cx) = desktop(cx);
            let retired = Arc::new(Mutex::new(Vec::new()));
            let credit = |label: &'static str, bytes: &[u8]| {
                let retired = retired.clone();
                TabFrame::Data(TabData::with_test_credit(bytes.to_vec(), move || {
                    retired.lock().unwrap().push(label)
                }))
            };
            let mut bridge = HostBridge::new(&[]);
            let mut inbox = bridge.take_inbox();
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.channel = None;
                    tab.vt = None;
                    assert!(tab.begin_attach());
                    tab.attach_request = Some(1);
                    let tab_id = tab.id.clone();
                    let run_generation = tab.run_generation;
                    let stream = |channel, frame| QueuedMessage {
                        message: BridgeMessage::Host(
                            "local".into(),
                            None,
                            BridgeEvent::TabStream {
                                tab_id: tab_id.clone(),
                                channel,
                                frame,
                            },
                        ),
                        queued_at: None,
                    };
                    d.drain(stream(4, credit("paint", b"first")), &mut inbox, window, cx);
                    d.drain(
                        stream(8, credit("wrong channel", b"discard")),
                        &mut inbox,
                        window,
                        cx,
                    );
                    d.drain(stream(4, credit("tail", b" paint")), &mut inbox, window, cx);
                    assert!(
                        retired.lock().unwrap().is_empty(),
                        "buffering must not return credit"
                    );

                    let handle = TabStreamHandle {
                        tab_id: tab_id.clone(),
                        channel: 4,
                        mode: ControlMode::Readonly,
                        control_epoch: 1,
                        cols: 80,
                        rows: 24,
                        run_generation,
                    };
                    d.apply_bridge_message(
                        BridgeMessage::Host(
                            "local".into(),
                            None,
                            BridgeEvent::TabAttached { request: 1, handle },
                        ),
                        &mut inbox,
                        cx,
                    );
                    assert_eq!(*retired.lock().unwrap(), ["wrong channel"]);
                    assert_eq!(inbox.len(), 2);
                    while let Some(item) = inbox.try_recv() {
                        d.drain(item, &mut inbox, window, cx);
                    }
                    assert_eq!(*retired.lock().unwrap(), ["wrong channel", "paint", "tail"]);
                    let tab = d.find_tab_mut("local", &tab_id).unwrap();
                    let text = tab.vt.as_ref().unwrap().plain_text();
                    assert!(
                        text.contains("first paint") && !text.contains("discard"),
                        "{text}"
                    );

                    tab.channel = None;
                    assert!(tab.begin_attach());
                    tab.attach_request = Some(2);
                    d.drain(
                        stream(5, credit("failed attach", b"discard")),
                        &mut inbox,
                        window,
                        cx,
                    );
                    assert_eq!(retired.lock().unwrap().len(), 3);
                    d.apply_bridge_message(
                        BridgeMessage::Host(
                            "local".into(),
                            None,
                            BridgeEvent::TabAttachFailed {
                                request: 2,
                                tab_id: tab_id.clone(),
                                run_generation,
                                message: "test failure".into(),
                            },
                        ),
                        &mut inbox,
                        cx,
                    );
                    assert_eq!(
                        *retired.lock().unwrap(),
                        ["wrong channel", "paint", "tail", "failed attach"]
                    );
                    assert_eq!(inbox.len(), 0);
                })
            });
        }

        #[gpui::test]
        fn live_and_restored_exit_status_copy(cx: &mut TestAppContext) {
            use super::super::{BridgeEvent, TabRuntimeState};

            let (view, cx) = desktop(cx);
            let mut bridge = HostBridge::new(&[]);
            let mut inbox = bridge.take_inbox();
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let room = split_room_rec();
                    for (exit_code, expected) in [
                        (Some(0), "Exited cleanly"),
                        (Some(7), "Exit code 7"),
                        (None, "Exited"),
                    ] {
                        let record = &room.tabs[1];
                        *d.find_tab_mut("local", &record.id).unwrap() =
                            TabView::from_record(record, (80, 24));
                        d.handle_host_event(
                            "local",
                            None,
                            BridgeEvent::SessionExited {
                                session_id: record.id.clone(),
                                room_id: room.id.clone(),
                                run_generation: record.run_generation,
                                exit_code,
                            },
                            &mut inbox,
                            cx,
                        );
                        let tab = test_tab(d, &record.id);
                        assert_eq!(tab.status, expected);
                        assert_eq!(
                            tab.runtime,
                            TabRuntimeState::Exited {
                                status: expected.into(),
                            }
                        );
                        assert_eq!(TabView::runtime_status(&tab.runtime), expected);
                    }
                })
            });
            let signal = TabRuntimeState::Exited {
                status: "Terminated by signal 15".into(),
            };
            assert_eq!(TabView::runtime_status(&signal), "Terminated by signal 15");
        }

        #[gpui::test]
        fn indicator_deadlines_wake_without_host_events(cx: &mut TestAppContext) {
            use super::super::{
                BridgeEvent, BridgeMessage, PERF, TEST_PERF, ui_scale::ZOOM_INDICATOR_DURATION,
            };
            use std::time::Duration;
            let timer = cx.executor();
            let (view, cx) = desktop(cx);
            TEST_PERF.set(true);
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.apply_ui_scale(UiScale::default(), window, cx);
                    let (_, tab_id, run_generation) = d.active_tab_key().unwrap();
                    d.bridge.enqueue_test(BridgeMessage::Host(
                        "local".into(),
                        None,
                        BridgeEvent::ExternalInput {
                            session_id: tab_id.to_owned(),
                            run_generation,
                            from_host_id: "local".into(),
                            is_remote: false,
                        },
                    ));
                    cx.notify();
                })
            });
            cx.run_until_parked();
            timer.advance_clock(Duration::from_millis(32));
            cx.run_until_parked();
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.scale.zoom_indicator.is_some() && d.external_input_indicator.is_some());
            });
            PERF.with_borrow_mut(std::mem::take);

            timer.advance_clock(ZOOM_INDICATOR_DURATION);
            cx.run_until_parked();
            assert!(cx.update(|_, app| view.read(app).scale.zoom_indicator.is_none()));
            assert!(cx.update(|_, app| view.read(app).external_input_indicator.is_some()));
            timer.advance_clock(Duration::from_secs(3));
            cx.run_until_parked();
            assert!(cx.update(|_, app| view.read(app).external_input_indicator.is_none()));
            let sample = PERF.with_borrow_mut(std::mem::take);
            assert_eq!(sample.drains, 0);
            assert_eq!(sample.notifies.get("zoom_expiry"), Some(&1));
            assert_eq!(sample.notifies.get("external_input_expiry"), Some(&1));
            TEST_PERF.set(false);
        }

        #[gpui::test]
        fn top_tab_name_and_icon_follow_profile_and_program_evidence(cx: &mut TestAppContext) {
            use super::super::{AgentState, HostTransport, MachineView, TabActivity};
            use ddg_agents_proto::terminal::ForegroundHint;
            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, _| {
                    d.agents
                        .agents
                        .push(ddg_agents_transport::agent::AgentProfile {
                            id: "neon".into(),
                            label: " Neon\u{202e} ".into(),
                            argv: vec!["agy".into()],
                            default_cwd: None,
                            env: Default::default(),
                            icon: Some("neon.svg".into()),
                            host_overrides: Default::default(),
                        });
                    d.agents
                        .agents
                        .push(ddg_agents_transport::agent::AgentProfile {
                            id: "wrapper".into(),
                            label: "Wrapper".into(),
                            argv: vec!["node".into(), "/work/vite.js".into()],
                            default_cwd: None,
                            env: Default::default(),
                            icon: Some("neon.svg".into()),
                            host_overrides: Default::default(),
                        });
                    d.agents.agents.push(
                        super::super::find_agent_preset("antigravity")
                            .unwrap()
                            .to_profile(),
                    );
                    for remote in [false, true] {
                        let mut machine = MachineView::new(super::HostProfile::local_default());
                        if remote {
                            machine.profile.transport = HostTransport::Ssh {
                                target: "test".into(),
                                port: None,
                                known_hosts_file: None,
                                identity_file: None,
                            };
                        }
                        let assert_identity = |tab: &TabView, name: &str, key: &str, tint: bool| {
                            let identity = d.resolve_tab_identity(&machine, tab);
                            assert_eq!(identity.name.as_ref(), name);
                            assert_eq!(identity.icon.key, key);
                            assert_eq!(identity.icon.tint, tint, "{name}");
                        };
                        let mut tab = TabView::from_record(&super::tab_rec(43, true), (80, 24));
                        tab.title = "arbitrary OSC title".into();
                        assert_identity(&tab, "Terminal", "", false);
                        tab.title = "π - legacy holder".into();
                        assert_identity(&tab, "pi", "pi", true);
                        tab.title = "still not a tab label".into();
                        tab.argv0 = Some("/bin/agy".into());
                        assert_identity(&tab, "agy", "antigravity", false);
                        tab.argv0 = Some("/token=secret/bin/agy".into());
                        assert_identity(&tab, "Terminal", "", false);
                        tab.argv0 = None;
                        tab.agent_profile = Some("agy".into());
                        assert_identity(&tab, "agy", "antigravity", false);
                        tab.agent_profile = Some("antigravity".into());
                        assert_identity(&tab, "agy", "antigravity", false);
                        tab.agent_profile = Some("neon".into());
                        let profile_icon = if remote { "antigravity" } else { "neon.svg" };
                        assert_identity(&tab, "Neon", profile_icon, false);
                        tab.agent_profile = None;
                        tab.activity = Some(TabActivity {
                            tab_id: tab.id.clone(),
                            run_generation: 1,
                            agent_status: Some(status(AgentState::Idle, Some("antigravity"))),
                            foreground: None,
                            activity_seq: 0,
                            seen_seq: 0,
                        });
                        tab.argv0 = Some("codex".into());
                        assert_identity(&tab, "agy", "antigravity", false);

                        tab.argv0 = Some("/bin/agy".into());
                        tab.agent_profile = Some("neon".into());
                        for (comm, script, name, key, tint) in [
                            ("agy", None, "agy", profile_icon, false),
                            ("node", Some("pi"), "pi", "pi", true),
                            ("node", Some("vite.JS"), "vite", "vite", true),
                            ("python3", Some("app.py"), "app.py", "program", true),
                            ("codex.exe", None, "codex", "codex", false),
                            ("opencode", None, "opencode", "opencode", true),
                            ("-zsh", None, "zsh", "zsh", true),
                            ("sh", None, "sh", "shell", true),
                            ("git", None, "git", "git", true),
                            ("htop", None, "htop", "htop", true),
                            ("my-unlisted-tool", None, "my-unlisted-tool", "", false),
                            ("node", None, "agy", "antigravity", false),
                            ("node", Some("/token=secret/bin/pi"), "node", "node", true),
                        ] {
                            tab.activity.as_mut().unwrap().foreground = Some(ForegroundHint {
                                pid: 1,
                                comm: comm.into(),
                                script_hint: script.map(str::to_owned),
                            });
                            assert_identity(&tab, name, key, tint);
                        }
                        for name in ["zsh", "htop"] {
                            tab.argv0 = Some(format!("/bin/{name}"));
                            tab.activity.as_mut().unwrap().foreground = Some(ForegroundHint {
                                pid: 1,
                                comm: name.into(),
                                script_hint: None,
                            });
                            assert_identity(&tab, name, name, true);
                        }
                        let activity = tab.activity.as_mut().unwrap();
                        activity.agent_status = None;
                        activity.foreground = Some(ForegroundHint {
                            pid: 1,
                            comm: "python3".into(),
                            script_hint: None,
                        });
                        assert_identity(&tab, "python3", "python", true);

                        tab.agent_profile = Some("wrapper".into());
                        for script in ["vite.js", "pi"] {
                            tab.activity.as_mut().unwrap().foreground = Some(ForegroundHint {
                                pid: 1,
                                comm: "node".into(),
                                script_hint: Some(script.into()),
                            });
                            match (script, remote) {
                                ("vite.js", false) => {
                                    assert_identity(&tab, "vite", "neon.svg", false)
                                }
                                ("vite.js", true) => assert_identity(&tab, "vite", "vite", true),
                                _ => assert_identity(&tab, "pi", "pi", true),
                            }
                        }
                    }
                })
            });
        }

        #[gpui::test]
        fn installer_keeps_reconnect_banner_geometry_and_routes_only_matching_requests(
            cx: &mut TestAppContext,
        ) {
            use crate::{
                BridgeMessage, ConnectionState, DialErrorKind, HostProfile, HostTransport,
                MachineView, RESET_BANNER_HEIGHT,
            };
            use ddg_agents_transport::{InstallProgressDetail, InstallStep, TransferItem};
            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut inbox = HostBridge::new(&[]).take_inbox();
                    for (id, req_id) in [("one", 21), ("two", 22)] {
                        let mut profile = HostProfile::local_default();
                        profile.id = id.into();
                        profile.transport = HostTransport::Ssh {
                            target: "fixture.invalid".into(),
                            port: None,
                            known_hosts_file: None,
                            identity_file: None,
                        };
                        let mut machine = MachineView::new(profile);
                        machine.install_req_id = Some(req_id);
                        machine.installing_progress = Some(InstallProgress::preparing());
                        d.machines.push(machine);
                    }
                    d.active_host_id = "one".into();
                    d.scale.current = UiScale::from_percent(150);
                    let viewport = size(px(320.), px(480.));
                    let with_banner = d.viewport_layout(viewport, None, false).0;
                    assert_eq!(d.old_host_banner_machine(None).unwrap().profile.id, "one");
                    assert_eq!(
                        d.old_host_banner_machine(Some("two")).unwrap().profile.id,
                        "two"
                    );

                    let upload = InstallProgress {
                        step: InstallStep::Uploading,
                        step_index: 4,
                        total_steps: Some(6),
                        platform: Some("linux-x86_64"),
                        detail: InstallProgressDetail::Bytes {
                            item: TransferItem::HostDaemon,
                            item_index: Some((2, 2)),
                            transferred: 42,
                            total: Some(100),
                            finalizing: false,
                        },
                    };
                    let report = |id: &str, req_id| BridgeMessage::InstallProgress {
                        req_id,
                        machine_id: Some(id.to_owned()),
                        progress: upload.clone(),
                    };
                    d.apply_bridge_message(report("one", 22), &mut inbox, cx);
                    d.apply_bridge_message(report("two", 22), &mut inbox, cx);
                    assert_eq!(
                        d.machine("one").unwrap().installing_progress,
                        Some(InstallProgress::preparing())
                    );
                    assert_eq!(
                        d.machine("two")
                            .unwrap()
                            .installing_progress
                            .as_ref()
                            .unwrap()
                            .format_compact(),
                        "[4/6] Uploading 2/2 · 42%"
                    );
                    d.apply_bridge_message(report("one", 21), &mut inbox, cx);
                    assert!(d.old_host_banner(cx).is_some());
                    for conn_state in [
                        ConnectionState::Connecting,
                        ConnectionState::Disconnected("restarting".into()),
                    ] {
                        d.machine_mut("one").unwrap().conn_state = conn_state;
                        assert!(d.old_host_banner(cx).is_some());
                        assert_eq!(d.viewport_layout(viewport, None, false).0.y, with_banner.y);
                    }
                    for conn_state in [
                        ConnectionState::HostNotInstalled("missing".into()),
                        ConnectionState::HostKeyMismatch("blocked".into()),
                        ConnectionState::AuthRequired("auth".into()),
                        ConnectionState::ProtocolIncompatible {
                            local_protocol: 1,
                            remote_protocol: 2,
                            remote_version: None,
                            message: "incompatible".into(),
                        },
                    ] {
                        d.machine_mut("one").unwrap().conn_state = conn_state;
                        assert!(d.old_host_banner(cx).is_none());
                        let without = d.viewport_layout(viewport, None, false).0;
                        assert_eq!(
                            with_banner.y - without.y,
                            d.scale.current.px(RESET_BANNER_HEIGHT)
                        );
                        assert!(d.old_host_banner_machine(Some("two")).is_some());
                    }
                    let fail = |req_id| BridgeMessage::InstallResult {
                        req_id,
                        machine_id: Some("two".into()),
                        result: Err((DialErrorKind::AuthRequired, "fixture".into())),
                    };
                    d.apply_bridge_message(fail(21), &mut inbox, cx);
                    assert!(d.machine("two").unwrap().installing_progress.is_some());
                    d.apply_bridge_message(fail(22), &mut inbox, cx);
                    d.apply_bridge_message(report("two", 22), &mut inbox, cx);
                    let finished = d.machine("two").unwrap();
                    assert_eq!(finished.install_req_id, None);
                    assert!(finished.installing_progress.is_none());
                    assert!(matches!(
                        finished.conn_state,
                        ConnectionState::AuthRequired(_)
                    ));
                    assert!(d.machine("one").unwrap().installing_progress.is_some());
                })
            });
        }

        #[gpui::test]
        fn installer_refusal_preserves_connection_and_does_not_offer_retry(cx: &mut TestAppContext) {
            use crate::{ConnectionState, DialErrorKind, HostTransport};
            let (view, cx) = desktop(cx);
            cx.update(|_, app| view.update(app, |d, cx| {
                connected_terminals(d);
                let machine = &mut d.machines[0];
                machine.profile.transport = HostTransport::Ssh {
                    target: "fixture.invalid".into(), port: None,
                    known_hosts_file: None, identity_file: None,
                };
                let connected = machine.conn_state.clone();
                assert!(machine.lacks_activity());
                machine.install_req_id = Some(21);
                machine.installing_progress = Some(InstallProgress::preparing());
                let guidance = "Legacy install: No binaries uploaded. Manually stop DDG, replace the binaries, then run ddg machine install.";
                d.finish_machine_install("local", 20, Err((DialErrorKind::SecurityBlocked, guidance.into())));
                assert!(d.machines[0].install_refusal.is_none());
                assert_eq!(d.machines[0].install_req_id, Some(21));
                d.finish_machine_install("local", 21, Err((DialErrorKind::SecurityBlocked, guidance.into())));
                assert_eq!(d.machines[0].conn_state, connected);
                let message = d.machines[0].install_refusal.as_deref().unwrap();
                assert!(message.contains("Manual action required") && message.contains(guidance));
                assert!(d.old_host_banner(cx).is_some());
                for _ in 0..2 {
                    d.start_machine_install("local", cx);
                }
                assert!(!d.machines[0].update_confirm);
                assert!(d.machines[0].install_req_id.is_none());
                assert!(d.machines[0].installing_progress.is_none());

                d.machines[0].install_refusal = None;
                d.machines[0].install_req_id = Some(22);
                d.finish_machine_install("local", 22, Err((DialErrorKind::HostKeyMismatch, "fixture key".into())));
                assert_eq!(d.machines[0].conn_state, ConnectionState::HostKeyMismatch("fixture key".into()));
                assert!(d.machines[0].install_refusal.is_none());
                assert!(d.old_host_banner(cx).is_none());
            }));
        }

        #[gpui::test]
        fn local_and_docker_outdated_daemons_show_banner_without_remote_install(cx: &mut TestAppContext) {
            use crate::{ConnectionState, HostTransport};
            let (view, cx) = desktop(cx);
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    assert!(d.machines[0].lacks_activity());
                    assert!(d.old_host_banner(cx).is_some());
                    d.start_machine_install("local", cx);
                    assert!(!d.machines[0].update_confirm);
                    d.machines[0].update_confirm = true;
                    d.start_machine_install("local", cx);
                    assert!(d.machines[0].install_req_id.is_none());
                    d.machines[0].profile.transport = HostTransport::DockerExec {
                        container: "fixture".into(),
                        ssh_host: None,
                        known_hosts_file: None,
                        identity_file: None,
                    };
                    assert!(d.old_host_banner(cx).is_some());
                    d.start_machine_install("local", cx);
                    assert!(d.machines[0].install_req_id.is_none());
                    let ConnectionState::Connected { features, .. } = &mut d.machines[0].conn_state
                    else {
                        panic!("expected a connected local machine");
                    };
                    features.push("agent_activity_v1".into());
                    assert!(!d.machines[0].lacks_activity());
                    assert!(d.old_host_banner(cx).is_none());
                })
            });
        }

        #[gpui::test]
        fn composing_hangul_uses_the_canvas_anchor_with_hidden_cursor(cx: &mut TestAppContext) {
            use super::super::ControlMode;
            use gpui::{EntityInputHandler, point};
            let (view, cx) = desktop(cx);
            let (tab_id, cell, sent) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    connected_terminals(d);
                    let sent = observe_input(d);
                    let (_, width, height) = d.scale.font_grid;
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.mode = ControlMode::Control;
                    tab.vt.as_mut().unwrap().write(b"\x1b[?25l\x1b[3;5H");
                    cx.notify();
                    (tab.id.clone(), size(px(width), px(height)), sent)
                })
            });
            cx.run_until_parked();
            let body = cx.debug_bounds(LEFT_BODY).unwrap();
            let mut last = None;
            for marked in ["ㅎ", "하", "한"] {
                cx.update(|window, app| {
                    let input = view.read(app).terminal_input.clone().unwrap();
                    input.update(app, |i, cx| {
                        i.replace_and_mark_text_in_range(None, marked, None, window, cx);
                        assert_eq!(i.marked, marked);
                        assert_eq!(i.marked_text_range(window, cx), Some(0..1));
                    });
                    last = Some(input);
                });
                cx.run_until_parked();
                let anchor = cx.update(|_, app| {
                    test_tab(view.read(app), &tab_id)
                        .surface
                        .ime_bounds
                        .get()
                        .unwrap()
                });
                assert_eq!(
                    anchor.origin,
                    body.origin + point(cell.width * 4., cell.height * 2.)
                );
                assert!((f32::from(anchor.size.width - cell.width)).abs() < 0.01);
                assert_eq!(anchor.size.height, cell.height);
                assert!(sent.borrow().is_empty(), "preedit must never reach the PTY");
            }
            cx.update(|window, app| {
                last.as_ref().unwrap().update(app, |i, cx| {
                    i.replace_text_in_range(None, "한", window, cx);
                });
            });
            assert_eq!(*sent.borrow(), ["한".as_bytes()]);
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.find_tab_mut("local", &tab_id).unwrap().mode = ControlMode::Readonly;
                    cx.notify();
                });
            });
            cx.run_until_parked();
            cx.update(|window, app| {
                let d = view.read(app);
                assert!(d.terminal_input.is_none());
                assert!(test_tab(d, &tab_id).surface.ime_bounds.get().is_none());
                last.unwrap().update(app, |i, cx| {
                    i.replace_text_in_range(None, "stale", window, cx)
                });
            });
            assert_eq!(*sent.borrow(), ["한".as_bytes()]);
        }

        #[gpui::test]
        fn canvas_wheel_drag_and_outside_mouse_up(cx: &mut TestAppContext) {
            use super::super::ControlMode;
            use gpui::{
                MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta,
                ScrollWheelEvent, point,
            };
            let (view, cx) = desktop(cx);
            let (tab_id, row_height) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    let row_height = d.scale.font_grid.2;
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.vt
                        .as_mut()
                        .unwrap()
                        .write("selection text\r\n".repeat(100).as_bytes());
                    cx.notify();
                    (tab.id.clone(), row_height)
                })
            });
            cx.run_until_parked();
            let body = cx.debug_bounds(LEFT_BODY).unwrap();
            let offset = |cx: &mut VisualTestContext| {
                cx.update(|_, app| {
                    test_tab(view.read(app), &tab_id)
                        .vt
                        .as_ref()
                        .unwrap()
                        .scrollbar()
                        .offset
                })
            };
            let start = offset(cx);
            assert!(start > 3);
            for i in 1..=4 {
                cx.simulate_event(ScrollWheelEvent {
                    position: body.center(),
                    delta: ScrollDelta::Pixels(point(px(0.), px(row_height / 4.))),
                    ..Default::default()
                });
                assert_eq!(offset(cx), start - u64::from(i == 4));
            }
            let press = body.origin + point(px(2.), px(row_height * 4.));
            let outside = point(press.x + px(48.), body.origin.y - px(300.));
            let down = MouseDownEvent {
                position: press,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            };
            let move_out = MouseMoveEvent {
                position: outside,
                pressed_button: Some(MouseButton::Left),
                modifiers: Default::default(),
            };
            cx.simulate_event(down.clone());
            cx.simulate_event(move_out.clone());
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.terminal_mouse.is_some());
                assert!(d.terminal_autoscroll.is_some());
                assert!(test_tab(d, &tab_id).vt.as_ref().unwrap().has_selection());
            });
            cx.simulate_event(MouseUpEvent {
                position: outside,
                button: MouseButton::Left,
                ..Default::default()
            });
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.terminal_mouse.is_none() && d.terminal_autoscroll.is_none());
            });
            cx.simulate_event(down);
            cx.simulate_event(move_out);
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    assert!(d.terminal_mouse.is_some());
                    d.find_tab_mut("local", &tab_id).unwrap().mode = ControlMode::Control;
                    cx.notify();
                })
            });
            cx.run_until_parked();
            cx.update(|_, app| {
                let d = view.read(app);
                assert!(d.terminal_mouse.is_none() && d.terminal_autoscroll.is_none());
            });
        }

        #[gpui::test]
        fn canvas_routes_tui_mouse_and_alternate_wheel_to_the_pty(cx: &mut TestAppContext) {
            use super::super::ControlMode;
            use gpui::{
                Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, ScrollDelta,
                ScrollWheelEvent, point,
            };
            let (view, cx) = desktop(cx);
            let (sent, cell_height) = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    let sent = observe_input(d);
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.mode = ControlMode::Control;
                    tab.vt.as_mut().unwrap().write(b"\x1b[?1000h\x1b[?1006h");
                    cx.notify();
                    (sent, d.scale.font_grid.2)
                })
            });
            cx.run_until_parked();
            let body = cx.debug_bounds(LEFT_BODY).unwrap();
            let position = body.origin + point(px(3.), px(cell_height * 2.));
            let wheel = ScrollWheelEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(cell_height))),
                ..Default::default()
            };
            cx.simulate_event(MouseDownEvent {
                position,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(MouseUpEvent {
                position,
                button: MouseButton::Left,
                ..Default::default()
            });
            cx.simulate_event(wheel.clone());
            assert_eq!(
                *sent.borrow(),
                [
                    b"\x1b[<0;1;3M".as_slice(),
                    b"\x1b[<0;1;3m",
                    b"\x1b[<64;1;3M"
                ]
            );
            sent.borrow_mut().clear();
            cx.simulate_event(ScrollWheelEvent {
                modifiers: Modifiers {
                    shift: true,
                    ..Default::default()
                },
                ..wheel.clone()
            });
            assert!(
                sent.borrow().is_empty(),
                "Shift routes to local scroll, not TUI"
            );
            let mode = |cx: &mut VisualTestContext, bytes: &[u8]| {
                cx.update(|_, app| {
                    view.update(app, |d, cx| {
                        d.room_mut()
                            .unwrap()
                            .focused_tab_mut()
                            .unwrap()
                            .vt
                            .as_mut()
                            .unwrap()
                            .write(bytes);
                        cx.notify();
                    })
                })
            };
            mode(cx, b"\x1b[?1000l\x1b[?1049h\x1b[?1007h");
            cx.simulate_event(wheel.clone());
            mode(cx, b"\x1b[?1007l");
            cx.simulate_event(wheel);
            cx.simulate_keystrokes("ctrl-c");
            assert_eq!(*sent.borrow(), [b"\x1b[A".as_slice(), b"\x03"]);
        }

        #[gpui::test]
        fn paste_checks_permission_before_read_and_keyboard_confirms_only_the_banner(
            cx: &mut TestAppContext,
        ) {
            use super::super::{ControlMode, PeekState, platform_clipboard::ClipboardRead};
            let (view, cx) = desktop(cx);
            let tab_id = cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    d.paste_clipboard(window, cx, || panic!("read-only paste read clipboard"));
                    let tab = d.room_mut().unwrap().focused_tab_mut().unwrap();
                    tab.mode = ControlMode::Control;
                    tab.control.conn_id = Some(1);
                    tab.control.epoch = 1;
                    let mut peek = tab.metadata_copy();
                    peek.mode = ControlMode::Control;
                    peek.channel = tab.channel;
                    peek.vt = Some(super::super::Vt::new(80, 24).unwrap());
                    let id = tab.id.clone();
                    d.peek = Some(PeekState {
                        host: "local".into(),
                        room: "test".into(),
                        tab: peek,
                        claim: None,
                    });
                    d.paste_clipboard(window, cx, || panic!("Peek paste read clipboard"));
                    d.peek = None;
                    d.test_paste_reader = Some(|| ClipboardRead::Text("secret payload\nnext line".into()));
                    cx.notify();
                    id
                })
            });
            cx.run_until_parked();
            let body = cx.debug_bounds(LEFT_BODY).unwrap();
            let paste = if cfg!(target_os = "macos") {
                "cmd-v"
            } else {
                "ctrl-shift-v"
            };
            cx.simulate_keystrokes(paste);
            assert!(cx.debug_bounds("paste-confirmation").is_some());
            assert_eq!(
                cx.debug_bounds(LEFT_BODY),
                Some(body),
                "confirmation overlays the body without moving it"
            );
            cx.update(|_, app| {
                let d = view.read(app);
                let pending = d.pending_paste.as_ref().unwrap();
                assert_eq!((pending.line_count, pending.byte_len), (2, 24));
                assert!(d.terminal_input.is_none() && d.notice.is_none());
            });
            cx.simulate_keystrokes("escape");
            assert!(cx.debug_bounds("paste-confirmation").is_none());
            assert!(cx.update(|_, app| view.read(app).notice.is_none()));

            cx.simulate_keystrokes(paste);
            cx.simulate_keystrokes("enter");
            assert!(cx.debug_bounds("paste-confirmation").is_none());
            // The fake bridge has no client: only an attempted paste produces this notice.
            assert_eq!(
                cx.update(|_, app| view.read(app).notice.clone()).as_deref(),
                Some("Failed to paste into terminal.")
            );

            cx.simulate_keystrokes(paste);
            assert!(cx.debug_bounds("paste-confirmation").is_some());
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    d.find_tab_mut("local", &tab_id)
                        .unwrap()
                        .vt
                        .as_mut()
                        .unwrap()
                        .write(b"\x1b[?2004h");
                    cx.notify();
                })
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("paste-confirmation").is_none());
        }

        #[gpui::test]
        fn clipboard_copy_works_in_readonly_and_exited_peek_only_with_selection(
            cx: &mut TestAppContext,
        ) {
            use super::super::{PeekState, TabRuntimeState, Vt};
            use ddg_agents_vt::terminal::SelectionKind;
            use gpui::ClipboardItem;
            let (view, cx) = desktop(cx);
            let copy = if cfg!(target_os = "macos") {
                "cmd-c"
            } else {
                "ctrl-shift-c"
            };
            let clipboard = |cx: &mut VisualTestContext| {
                cx.update(|_, app| app.read_from_clipboard().and_then(|item| item.text()))
            };
            cx.update(|window, app| {
                view.update(app, |d, cx| {
                    connected_terminals(d);
                    d.focus_ctl.window_active = true;
                    d.focus.focus(window);
                    cx.write_to_clipboard(ClipboardItem::new_string("unchanged".into()));
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(copy);
            assert_eq!(clipboard(cx).as_deref(), Some("unchanged"));
            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let vt = d
                        .room_mut()
                        .unwrap()
                        .focused_tab_mut()
                        .unwrap()
                        .vt
                        .as_mut()
                        .unwrap();
                    vt.write(b"readonly");
                    assert!(vt.select_start(1, 0, SelectionKind::Word));
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(copy);
            assert_eq!(clipboard(cx).as_deref(), Some("readonly"));

            cx.update(|_, app| {
                view.update(app, |d, cx| {
                    let mut tab = d.room().unwrap().focused_tab().unwrap().metadata_copy();
                    tab.runtime = TabRuntimeState::Exited {
                        status: "test".into(),
                    };
                    let mut vt = Vt::new(80, 24).unwrap();
                    vt.write(b"exited");
                    assert!(vt.select_start(1, 0, SelectionKind::Word));
                    tab.vt = Some(vt);
                    d.peek = Some(PeekState {
                        host: "local".into(),
                        room: "test".into(),
                        tab,
                        claim: None,
                    });
                    cx.notify();
                })
            });
            cx.simulate_keystrokes(copy);
            assert_eq!(clipboard(cx).as_deref(), Some("exited"));
        }

        #[test]
        fn semantic_ghost_buttons_keep_foreground_and_stable_underline_at_rest() {
            use gpui::{FontWeight, InteractiveElement, Styled, div, rgb, rgba};

            for (enabled, selected, color, underline, weight) in [
                (true, true, 0x8db7ff, 0x8db7ffff, Some(FontWeight::SEMIBOLD)),
                (true, false, 0x9a9a9a, 0, None),
                (false, true, 0x858a92, 0, None),
            ] {
                let mut button =
                    Desktop::segmented_choice(div().id("choice"), selected, enabled, 0x394354);
                let style = button.style();
                assert!(style.background.is_none());
                assert_eq!(style.border_widths.bottom, Some(px(1.).into()));
                assert_eq!(style.border_color, Some(rgba(underline).into()));
                let text = button.text_style().as_ref().unwrap();
                assert_eq!(text.color, Some(rgb(color).into()));
                assert_eq!(text.font_weight, weight);
            }

            for (mut button, color, weight) in [
                (Desktop::primary_action(div().id("save"), true), 0x8db7ff, Some(FontWeight::SEMIBOLD)),
                (Desktop::primary_action(div().id("busy"), false), 0x9a9a9a, None),
                (Desktop::warning_action(div().id("install")), 0xe5c07b, Some(FontWeight::SEMIBOLD)),
            ] {
                assert!(button.style().background.is_none());
                assert!(button.style().border_color.is_none());
                let text = button.text_style().as_ref().unwrap();
                assert_eq!(text.color, Some(rgb(color).into()));
                assert_eq!(text.font_weight, weight);
            }
        }

        #[gpui::test]
        fn ghost_button_spacing_and_disabled_hover_and_click(cx: &mut TestAppContext) {
            use gpui::{
                Context, Hsla, InteractiveElement, IntoElement, Modifiers, ParentElement, Render,
                Styled, Window, canvas, div, rems, rgb,
            };
            use std::{cell::Cell, rc::Rc};

            struct ButtonProbe {
                desktop: Entity<Desktop>,
                colors: Rc<Cell<[Hsla; 2]>>,
                clicks: Rc<Cell<usize>>,
            }

            impl Render for ButtonProbe {
                fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                    window.set_rem_size(px(14.));
                    self.desktop.update(cx, |_, cx| {
                        let mut neutral = Desktop::action_button(cx, "neutral", "", |_, _, _| {});
                        let style = neutral.style();
                        assert_eq!(style.padding.left, Some(rems(0.25).into()));
                        assert_eq!(style.padding.top, Some(rems(0.125).into()));
                        assert!(style.background.is_none());

                        div().flex().items_start().gap_2().children([true, false].into_iter().enumerate().map(
                            |(index, enabled)| {
                                let colors = self.colors.clone();
                                let clicks = self.clicks.clone();
                                let id = if enabled { "enabled-choice" } else { "disabled-choice" };
                                Desktop::action_button_with_style(
                                    cx,
                                    id,
                                    canvas(
                                        |_, _, _| {},
                                        move |_, _, window, _| {
                                            let mut drawn = colors.get();
                                            drawn[index] = window.text_style().color;
                                            colors.set(drawn);
                                        },
                                    )
                                    .size(px(12.)),
                                    enabled,
                                    |button| Desktop::segmented_choice(button, true, enabled, 0x394354),
                                    move |_, _, _| clicks.set(clicks.get() + 1),
                                )
                                .debug_selector(|| id.to_owned())
                            },
                        ))
                    })
                }
            }

            let (desktop, _) = desktop(cx);
            let colors = Rc::new(Cell::new([rgb(0).into(); 2]));
            let clicks = Rc::new(Cell::new(0));
            let (_, visual) = cx.add_window_view(|_, _| ButtonProbe {
                desktop,
                colors: colors.clone(),
                clicks: clicks.clone(),
            });
            visual.simulate_mouse_move(gpui::point(px(300.), px(300.)), None, Modifiers::none());
            visual.run_until_parked();
            let enabled = visual.debug_bounds("enabled-choice").unwrap();
            let disabled = visual.debug_bounds("disabled-choice").unwrap();
            assert_eq!(disabled.size, enabled.size);
            assert_eq!(colors.get(), [rgb(0x8db7ff).into(), rgb(0x858a92).into()]);

            visual.simulate_mouse_move(enabled.center(), None, Modifiers::none());
            visual.run_until_parked();
            assert_eq!(colors.get()[0], rgb(0xffffff).into());
            assert_eq!(visual.debug_bounds("enabled-choice"), Some(enabled));
            visual.simulate_click(enabled.center(), Modifiers::none());
            assert_eq!(clicks.get(), 1);

            visual.simulate_mouse_move(disabled.center(), None, Modifiers::none());
            visual.run_until_parked();
            assert_eq!(colors.get(), [rgb(0x8db7ff).into(), rgb(0x858a92).into()]);
            assert_eq!(visual.debug_bounds("disabled-choice"), Some(disabled));
            visual.simulate_click(disabled.center(), Modifiers::none());
            assert_eq!(clicks.get(), 1);
        }

    }

    struct HostReload {
        machines: Vec<MachineView>,
        default: String,
        active: String,
        room: Option<RoomId>,
    }

    impl HostReload {
        fn new() -> Self {
            let machines: Vec<_> = ["local", "remote"]
                .into_iter()
                .enumerate()
                .map(|(i, id)| {
                    let mut profile = HostProfile::local_default();
                    profile.id = id.into();
                    let mut machine = MachineView::new(profile);
                    let rec = room_rec(i as u32 + 1, vec![tab_rec(i as u32 + 1, true)]);
                    let mut tab = TabView::from_record(&rec.tabs[0], (80, 24));
                    tab.vt = Some(Vt::new(80, 24).unwrap());
                    tab.channel = Some(42);
                    machine.rooms.push(RoomView::from_record(&rec, vec![tab]));
                    machine.catalog_seq = Some(12);
                    machine
                })
                .collect();
            Self {
                room: Some(machines[0].rooms[0].id.clone()),
                machines,
                default: "local".into(),
                active: "local".into(),
            }
        }

        fn config(&self) -> HostsConfig {
            HostsConfig {
                default_host_id: self.default.clone(),
                hosts: self.machines.iter().map(|m| m.profile.clone()).collect(),
                ..HostsConfig::default()
            }
        }

        fn apply(&mut self, cfg: HostsConfig) -> Option<HostsConfigChanges> {
            reconcile_hosts_config(
                &mut self.machines,
                &mut self.default,
                &mut self.active,
                &mut self.room,
                cfg,
            )
        }
    }

    #[test]
    fn hosts_reload_identical_is_noop() {
        let mut state = HostReload::new();
        let before = state.machines.as_ptr();
        assert!(state.apply(state.config()).is_none());
        assert_eq!(state.machines.as_ptr(), before);
        assert_eq!(state.machines[0].rooms[0].tabs[0].channel, Some(42));
    }

    #[test]
    fn hosts_reload_add_preserves_live_rooms_tabs_and_vt() {
        let mut state = HostReload::new();
        let before = state.machines[0].rooms.as_ptr();
        let room = state.room.clone();
        let mut cfg = state.config();
        let added = HostProfile {
            id: "added".into(),
            ..HostProfile::local_default()
        };
        cfg.hosts.push(added.clone());
        let changes = state.apply(cfg).unwrap();
        assert_eq!(changes.reconnect, [added]);
        assert!(changes.removed.is_empty());
        assert!(!changes.active_host_changed);
        assert_eq!(state.machines.len(), 3);
        assert_eq!(state.machines[2].profile.id, "added");
        assert_eq!(state.machines[0].rooms.as_ptr(), before);
        assert_eq!(state.machines[0].catalog_seq, Some(12));
        let tab = &state.machines[0].rooms[0].tabs[0];
        assert_eq!(tab.channel, Some(42));
        assert!(tab.vt.is_some());
        assert_eq!(state.room, room);
    }

    #[test]
    fn hosts_reload_label_only_does_not_reconnect() {
        let mut state = HostReload::new();
        let before = state.machines[0].rooms.as_ptr();
        let mut cfg = state.config();
        cfg.hosts[0].label = "renamed".into();
        let changes = state.apply(cfg).unwrap();
        assert!(changes.reconnect.is_empty());
        assert!(changes.removed.is_empty());
        assert_eq!(state.machines[0].profile.label, "renamed");
        assert_eq!(state.machines[0].rooms.as_ptr(), before);
        assert_eq!(state.machines[0].rooms[0].tabs[0].channel, Some(42));
    }

    #[test]
    fn hosts_reload_transport_or_expected_id_change_reconnects_and_resets_view() {
        for change_transport in [true, false] {
            let mut state = HostReload::new();
            let old = &mut state.machines[0];
            old.conn_state = ConnectionState::Connected {
                host_id: "old".into(),
                conn_id: 1,
                features: vec![],
            };
            old.connected_host_id = Some("old".into());
            old.install_req_id = Some(1);
            old.installing_progress = Some(InstallProgress::preparing());
            old.collapsed = true;
            let mut cfg = state.config();
            if change_transport {
                cfg.hosts[0].transport = HostTransport::Local {
                    sock_path: Some("other.sock".into()),
                };
            } else {
                cfg.hosts[0].expected_host_id = Some("new".into());
            }
            let expected = cfg.hosts[0].clone();
            let changes = state.apply(cfg).unwrap();
            assert_eq!(changes.reconnect, std::slice::from_ref(&expected));
            assert!(changes.removed.is_empty());
            assert!(!changes.active_host_changed);
            assert_eq!(state.active, "local");
            assert!(state.room.is_none());
            let current = &state.machines[0];
            assert_eq!(current.profile, expected);
            assert!(matches!(current.conn_state, ConnectionState::Connecting));
            assert!(current.connected_host_id.is_none());
            assert!(current.catalog_seq.is_none());
            assert!(current.installing_progress.is_none());
            assert!(current.install_req_id.is_none());
            assert!(current.rooms.is_empty());
            assert!(current.collapsed);
            assert_eq!(state.machines[1].catalog_seq, Some(12));
        }
    }

    #[test]
    fn hosts_reload_reorder_moves_existing_views() {
        let mut state = HostReload::new();
        let before: Vec<_> = state.machines.iter().map(|m| m.rooms.as_ptr()).collect();
        let mut cfg = state.config();
        cfg.hosts.reverse();
        let changes = state.apply(cfg).unwrap();
        assert!(changes.reconnect.is_empty());
        assert!(changes.removed.is_empty());
        assert!(!changes.active_host_changed);
        assert_eq!(state.machines[0].profile.id, "remote");
        assert_eq!(state.machines[1].profile.id, "local");
        assert_eq!(state.machines[0].rooms.as_ptr(), before[1]);
        assert_eq!(state.machines[1].rooms.as_ptr(), before[0]);
    }

    #[test]
    fn hosts_reload_remove_active_cleans_references_and_selects_default_or_first() {
        for default_exists in [true, false] {
            let mut state = HostReload::new();
            let old_key = RoomKey {
                host_id: state.active.clone(),
                room_id: state.room.clone().unwrap(),
            };
            let fallback = state.machines[1].rooms[0].id.clone();
            let mut cfg = state.config();
            cfg.hosts.remove(0);
            let other = HostProfile {
                id: "added".into(),
                ..HostProfile::local_default()
            };
            if default_exists {
                cfg.default_host_id = "REMOTE".into();
                cfg.hosts.insert(0, other);
            } else {
                cfg.hosts.push(other);
            }

            let changes = state.apply(cfg).unwrap();
            assert_eq!(changes.removed, ["local"]);
            assert!(changes.active_host_changed);
            assert_eq!(state.active, "remote");
            assert_eq!(state.room, Some(fallback.clone()));

            let mut hovered_machine = Some(old_key.host_id.clone());
            let mut hovered_room = Some(old_key.clone());
            let mut rename = Some((old_key.clone(), String::from("pending name")));
            let mut drag = Some(PaneDrag {
                host_id: old_key.host_id.clone(),
                room_id: old_key.room_id.clone(),
                group_idx: 0,
                path: Default::default(),
                axis: SplitAxis::Horizontal,
                parent_origin: 0.,
                parent_extent: 10.,
                canvas_origin: 0.,
                grab_offset: 0.,
                dirty: true,
            });
            let mut badge = Some(ExternalInputIndicator {
                host_id: old_key.host_id.clone(),
                tab_id: "tab".into(),
                run_generation: 1,
                label: "input".into(),
                expires_at: Instant::now(),
            });
            let mut pending = Some((old_key, "tab".into()));
            let mut other_room = Some(RoomKey {
                host_id: "remote".into(),
                room_id: fallback,
            });
            changes.discard_stale(&mut hovered_machine, String::as_str);
            changes.discard_stale(&mut hovered_room, |key| &key.host_id);
            changes.discard_stale(&mut rename, |(key, _)| &key.host_id);
            changes.discard_stale(&mut drag, |drag| &drag.host_id);
            changes.discard_stale(&mut badge, |badge| &badge.host_id);
            changes.discard_stale(&mut pending, |(key, _): &(RoomKey, String)| &key.host_id);
            changes.discard_stale(&mut other_room, |key| &key.host_id);
            assert!(hovered_machine.is_none());
            assert!(hovered_room.is_none());
            assert!(rename.is_none());
            assert!(drag.is_none());
            assert!(badge.is_none());
            assert!(pending.is_none());
            assert!(other_room.is_some());
        }
    }

    #[test]
    fn hosts_reload_default_change_does_not_steal_focus() {
        let mut state = HostReload::new();
        let room = state.room.clone();
        let mut cfg = state.config();
        cfg.default_host_id = "remote".into();
        let changes = state.apply(cfg).unwrap();
        assert!(changes.reconnect.is_empty());
        assert!(changes.removed.is_empty());
        assert!(!changes.active_host_changed);
        assert_eq!(state.default, "remote");
        assert_eq!(state.active, "local");
        assert_eq!(state.room, room);
    }

    #[test]
    fn tab_shortcuts() {
        let cmd = Modifiers {
            platform: true,
            ..Default::default()
        };
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(tab_action("{", cmd, true).unwrap().target(0, 3), Some(2));
        assert_eq!(
            tab_action("]", ctrl_shift, false).unwrap().target(2, 3),
            Some(0)
        );
        assert_eq!(tab_action("n", cmd, true), Some(TabAction::NewRoom));
        let ctrl = Modifiers {
            shift: false,
            ..ctrl_shift
        };
        assert_eq!(tab_action("n", ctrl, false), Some(TabAction::NewRoom));
        assert_eq!(tab_action("n", ctrl, true), None);
        assert_eq!(tab_action("n", ctrl_shift, false), None);
        assert_eq!(tab_action("[", cmd, true), None);
        for (mac, primary) in [(true, cmd), (false, ctrl)] {
            assert_eq!(tab_action("0", primary, mac), None);
            for n in 1..=9 {
                assert_eq!(
                    tab_action(&n.to_string(), primary, mac).and_then(|a| a.target(0, 12)),
                    Some(n - 1),
                );
            }
            assert_eq!(tab_action("9", primary, mac).unwrap().target(0, 3), None);
            assert_eq!(tab_action("1", primary, mac).unwrap().target(0, 0), None);
        }
        assert_eq!(TabAction::Number(0).target(0, 12), None);
        assert_eq!(tab_action("1", Modifiers::default(), true), None);
    }

    #[test]
    fn sync_machine_rooms_preserves_selection_and_detaches_removed_tabs() {
        let mut machine = MachineView::new(HostProfile::local_default());
        let first = room_rec(1, vec![tab_rec(1, true)]);
        let second = room_rec(2, vec![tab_rec(2, true), tab_rec(3, true)]);
        let mut catalog = Catalog::empty("h1");
        catalog.rooms = vec![first.clone(), second.clone()];
        let mut host = machine.profile.id.clone();
        let mut room = Some(second.id.clone());

        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut room,
            (80, 24),
            &mut None,
        );
        machine.rooms[1].select_group(1);
        machine.rooms[1].tabs[0].channel = Some(4);
        machine.rooms[1].tabs[1].channel = Some(5);
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut room,
            (80, 24),
            &mut None,
        );
        assert_eq!(machine.rooms[1].selected_group, 1);
        assert_eq!(room.as_deref(), Some(second.id.as_str()));

        catalog.rooms[1].tabs.remove(0);
        assert_eq!(
            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut room,
                (80, 24),
                &mut None
            ),
            [4]
        );
        assert_eq!(
            machine.rooms[1].focused_tab().unwrap().id,
            second.tabs[1].id
        );

        catalog.rooms.pop();
        assert_eq!(
            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut room,
                (80, 24),
                &mut None
            ),
            [5]
        );
        assert_eq!(room, Some(first.id));
    }

    pub(crate) fn split_room_rec() -> RoomRecord {
        let mut room = room_rec(
            1,
            vec![tab_rec(1, true), tab_rec(2, true), tab_rec(3, true)],
        );
        let mut layout = RoomLayout::default_for_tabs(&room.tabs[..2]);
        assert!(
            layout
                .split_leaf(
                    &room.tabs[1].id,
                    SplitAxis::Horizontal,
                    room.tabs[2].id.clone(),
                    5000
                )
                .unwrap()
        );
        room.layout = Some(layout);
        room
    }

    #[test]
    fn catalog_reconciles_split_append_close_focus_and_zoom() {
        let mut machine = MachineView::new(HostProfile::local_default());
        let mut host = machine.profile.id.clone();
        let mut active = None;
        let mut catalog = Catalog::empty("h1");
        catalog.rooms.push(split_room_rec());
        let [standalone, left, right] = [0, 1, 2].map(|i| catalog.rooms[0].tabs[i].id.clone());
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut active,
            (80, 24),
            &mut None,
        );

        let room = &mut machine.rooms[0];
        assert!(room.select_tab_by_id(&right));
        assert_eq!(room.selected_group, 1);
        assert_eq!(room.visible_tab_ids(), [left.clone(), right.clone()]);
        room.zoomed_tab_id = Some(right.clone());
        room.tabs[1].channel = Some(4);
        room.tabs[2].channel = Some(5);

        let external = tab_rec(4, true);
        let external_id = external.id.clone();
        // Reconcile a membership update without losing the existing split.
        catalog.rooms[0].tabs.push(external);
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut active,
            (80, 24),
            &mut None,
        );
        let room = &mut machine.rooms[0];
        assert_eq!(room.layout.groups[0], PaneNode::leaf(standalone));
        assert_eq!(room.layout.groups[2], PaneNode::leaf(external_id));
        assert!(room.is_active_group_split());
        assert_eq!(room.focused_tab().unwrap().id, right);
        assert_eq!(room.visible_tab_ids(), [right]);
        assert!(room.select_tab_by_id(&left));
        assert!(room.zoomed_tab_id.is_none());
        room.zoomed_tab_id = Some(left.clone());

        catalog.rooms[0].tabs.remove(2);
        assert_eq!(
            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut active,
                (80, 24),
                &mut None
            ),
            [5]
        );
        let room = &machine.rooms[0];
        assert!(!room.is_active_group_split());
        assert!(room.zoomed_tab_id.is_none());
        assert_eq!(room.focused_tab().unwrap().id, left);
        assert_eq!(room.focused_tab().unwrap().channel, Some(4));
    }

    #[test]
    fn early_stream_frames_are_bounded_and_cleared_on_failure() {
        let mut tab = TabView::from_record(&tab_rec(1, true), (80, 24));
        assert!(tab.begin_attach());
        tab.buffer_frame(4, TabFrame::Data(b"first paint".to_vec().into()));
        tab.buffer_frame(4, TabFrame::Resize(25, 30));
        assert!(
            matches!(&tab.early_frames[..], [(4, TabFrame::Data(bytes)), (4, TabFrame::Resize(25, 30))] if &bytes[..] == b"first paint")
        );
        tab.buffer_frame(4, TabFrame::Data(vec![0; MAX_PENDING].into()));
        assert!(tab.early_frames.is_empty() && tab.early_bytes > MAX_PENDING);
        tab.attach_failed("disconnected");
        assert_eq!(tab.early_bytes, 0);
        assert!(tab.begin_attach());
    }

    #[test]
    fn agent_list_background_disappears_as_soon_as_the_run_exits() {
        let mut catalog = Catalog::empty("local");
        let mut room = room_rec(1, vec![tab_rec(1, true)]);
        room.visibility = RoomVisibility::Hidden;
        room.id = "rm_bg_local".into();
        catalog.rooms.push(room);
        assert_eq!(super::running_background_tabs(&catalog).count(), 1);
        catalog.rooms[0].tabs[0].runtime = TabRuntimeState::Exited {
            status: "done".into(),
        };
        assert_eq!(super::running_background_tabs(&catalog).count(), 0);
        catalog.rooms[0].tabs[0] = tab_rec(1, true);
        catalog.rooms[0].visibility = RoomVisibility::Visible;
        assert_eq!(super::running_background_tabs(&catalog).count(), 0);
    }

    #[test]
    fn hidden_room_is_not_stored_and_promotion_does_not_steal_focus() {
        for has_active_room in [false, true] {
            let mut machine = MachineView::new(HostProfile::local_default());
            machine.collapsed = true;
            let mut host = "other".to_owned();
            let mut room = has_active_room.then(|| "other-room".to_owned());
            let mut catalog = Catalog::empty("h1");
            let promoted = room_rec(1, vec![tab_rec(1, true)]);
            catalog.rooms.push(RoomRecord {
                id: "rm_bg_h1".into(),
                kind: RoomKind::Background,
                visibility: RoomVisibility::Hidden,
                ..promoted.clone()
            });

            assert!(
                sync_machine_rooms(
                    &mut machine,
                    &catalog,
                    &mut host,
                    &mut room,
                    (80, 24),
                    &mut None
                )
                .is_empty()
            );
            assert!(machine.rooms.is_empty());
            assert!(machine.collapsed);
            catalog.rooms.clear();
            catalog.rooms.push(promoted.clone());

            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut room,
                (80, 24),
                &mut None,
            );
            assert!(!machine.collapsed);
            assert_eq!(machine.rooms[0].id, promoted.id);
            if has_active_room {
                assert_eq!(host, "other");
                assert_eq!(room.as_deref(), Some("other-room"));
            } else {
                assert_eq!(host, machine.profile.id);
                assert_eq!(room, Some(promoted.id));
            }
        }
    }

    #[test]
    fn generation_bump_detaches_and_resets_vt() {
        let mut machine = MachineView::new(HostProfile::local_default());
        let mut catalog = Catalog::empty("h1");
        let mut host = machine.profile.id.clone();
        let mut room = None;
        catalog.rooms.push(room_rec(1, vec![tab_rec(1, true)]));
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut room,
            (80, 24),
            &mut None,
        );
        let tab = &mut machine.rooms[0].tabs[0];
        let mut vt = Vt::new(80, 24).unwrap();
        vt.write(b"old screen");
        tab.vt = Some(vt);
        tab.channel = Some(7);
        tab.mode = ControlMode::Control;

        catalog.rooms[0].tabs[0].run_generation = 2;
        assert_eq!(
            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut room,
                (80, 24),
                &mut None
            ),
            [7]
        );
        let tab = &machine.rooms[0].tabs[0];
        assert_eq!(tab.run_generation, 2);
        assert!(tab.channel.is_none() && tab.vt.is_none() && !tab.attaching);
        assert_eq!(tab.mode, ControlMode::Readonly);
        assert!(
            sync_machine_rooms(
                &mut machine,
                &catalog,
                &mut host,
                &mut room,
                (80, 24),
                &mut None
            )
            .is_empty()
        );
    }

    #[test]
    fn generation_bump_does_not_duplicate_an_in_flight_attach() {
        let mut machine = MachineView::new(HostProfile::local_default());
        let mut catalog = Catalog::empty("h1");
        catalog.rooms.push(room_rec(1, vec![tab_rec(1, true)]));
        let mut host = machine.profile.id.clone();
        let mut room = None;
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut room,
            (80, 24),
            &mut None,
        );
        assert!(machine.rooms[0].tabs[0].begin_attach());

        catalog.rooms[0].tabs[0].run_generation = 2;
        sync_machine_rooms(
            &mut machine,
            &catalog,
            &mut host,
            &mut room,
            (80, 24),
            &mut None,
        );
        let tab = &mut machine.rooms[0].tabs[0];
        assert!(!tab.begin_attach());
        let stale = TabStreamHandle {
            tab_id: tab.id.clone(),
            channel: 7,
            mode: ControlMode::Control,
            control_epoch: 1,
            cols: 80,
            rows: 24,
            run_generation: 1,
        };
        assert_eq!(accept_tab_attach(Some(tab), &stale), Some(7));
        assert!(tab.begin_attach());
        assert!(!tab.begin_attach());
    }

    #[test]
    fn rejects_stale_attach_and_clears_attaching_on_failure() {
        let mut rec = tab_rec(1, true);
        rec.run_generation = 2;
        let mut tab = TabView::from_record(&rec, (80, 24));
        tab.attaching = true;
        let stale = TabStreamHandle {
            tab_id: rec.id.clone(),
            channel: 7,
            mode: ControlMode::Control,
            control_epoch: 1,
            cols: 80,
            rows: 24,
            run_generation: 1,
        };
        assert_eq!(accept_tab_attach(Some(&mut tab), &stale), Some(7));
        assert!(tab.channel.is_none() && tab.vt.is_none() && !tab.attaching);
        assert_eq!(tab.run_generation, 2);

        tab.attaching = true;
        tab.attach_failed("failed");
        assert!(!tab.attaching);
        assert_eq!(tab.status, "failed");
        let current = TabStreamHandle {
            run_generation: 2,
            ..stale
        };
        assert_eq!(accept_tab_attach(Some(&mut tab), &current), None);
        assert_eq!(tab.channel, Some(7));
        assert!(tab.vt.is_some());
    }

    #[test]
    fn reset_notice_is_per_machine_and_lasts_until_dismissed_or_visible_room() {
        let notice = ResetNotice {
            notice_id: "reset-1".into(),
            backup_file: "/private/dir/catalog.json.v1.bak.1\u{202e}\n".into(),
        };
        let mut a = MachineView::new(HostProfile::local_default());
        let mut b = MachineView::new(HostProfile::local_default());
        a.update_reset_notice(Some(notice.clone()));
        b.update_reset_notice(Some(notice.clone()));
        assert_eq!(reset_backup_label(&notice), "catalog.json.v1.bak.1");

        a.dismiss_reset_notice("reset-1");
        a.update_reset_notice(Some(notice.clone()));
        assert!(a.reset_notice.is_none());
        assert_eq!(b.reset_notice.as_ref(), Some(&notice));

        let mut catalog = Catalog::empty("h1");
        let mut host = b.profile.id.clone();
        let mut room = None;
        let standard = room_rec(1, vec![tab_rec(1, true)]);
        catalog.rooms.push(RoomRecord {
            id: "rm_bg_h1".into(),
            kind: RoomKind::Background,
            visibility: RoomVisibility::Hidden,
            ..standard.clone()
        });
        sync_machine_rooms(&mut b, &catalog, &mut host, &mut room, (80, 24), &mut None);
        assert!(b.reset_notice.is_some());
        catalog.rooms.push(standard);
        sync_machine_rooms(&mut b, &catalog, &mut host, &mut room, (80, 24), &mut None);
        assert!(b.reset_notice.is_none());
        b.update_reset_notice(Some(notice.clone()));
        assert!(b.reset_notice.is_none());

        a.update_reset_notice(Some(ResetNotice {
            notice_id: "reset-2".into(),
            ..notice
        }));
        assert!(a.reset_notice.is_some());
        a.update_reset_notice(None);
        assert!(a.reset_notice.is_none());
    }

    #[test]
    fn external_input_badge_matches_active_generation_and_expires_exactly() {
        let now = Instant::now();
        let active_tab = tab_rec(1, true).id;
        let current = ("local", active_tab.as_str(), 2);
        let mut peer = MachineView::new(HostProfile::local_default());
        peer.profile.label = "bu\u{202e}ild\n".into();
        peer.profile.expected_host_id = Some("pinned".into());
        peer.connected_host_id = Some("peer".into());
        let machines = [peer];
        for event in [
            ("other", current.1, 2),
            ("local", "ses_other", 2),
            ("local", current.1, 1),
        ] {
            assert!(
                ExternalInputIndicator::new(now, Some(current), event, "peer", true, &machines)
                    .is_none()
            );
        }
        assert!(ExternalInputIndicator::new(now, None, current, "peer", true, &machines).is_none());
        for (host, is_remote, expected) in [
            ("peer", false, "External input"),
            ("peer", true, "Remote input · build"),
            ("pinned", true, "Remote input · build"),
            ("ses_unknown", true, "Remote input · Remote"),
        ] {
            let badge = ExternalInputIndicator::new(
                now,
                Some(current),
                current,
                host,
                is_remote,
                &machines,
            )
            .unwrap();
            assert_eq!(
                badge.label_at(now + Duration::from_millis(2999), Some(current)),
                Some(expected)
            );
            assert_eq!(
                badge.label_at(now + Duration::from_secs(3), Some(current)),
                None
            );
            assert_eq!(badge.label_at(now, Some(("local", current.1, 3))), None);
            assert!(!expected.contains("ses_"));
        }
    }

    #[test]
    fn stable_element_ids_include_part_boundaries() {
        assert_ne!(
            stable_elem_id("room", &["a", "bc"]),
            stable_elem_id("room", &["ab", "c"])
        );
        assert_eq!(
            stable_elem_id("room", &["a", "bc"]),
            stable_elem_id("room", &["a", "bc"])
        );
    }
}
