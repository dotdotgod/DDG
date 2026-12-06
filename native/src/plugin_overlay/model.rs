use crate::host_bridge::PluginConnection;
use crate::{RoomKey, TabId, TabStreamHandle, host_bridge};
use ddg_agents_proto::host::{
    PluginActionRunParams, PluginActionRunResult, PluginOverlayCloseParams,
    PluginOverlayPromoteParams, PluginOverlayPromoteResult, PluginStreamEvent, RoomId,
};
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_proto::plugin::{
    PluginActionScope, PluginActionSpec, PluginBadge, PluginInfo, PluginTuiMode,
};
use gpui::{FocusHandle, Keystroke};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::HashMap, sync::Arc};

pub(crate) enum PluginCall {
    Action {
        params: PluginActionRunParams,
        view: Arc<AtomicU64>,
        expected_view: u64,
    },
    Terminate(PluginOverlayCloseParams),
    Promote(PluginOverlayPromoteParams),
    Attach {
        tab: TabId,
        grid: (u16, u16),
    },
    Claim {
        tab: TabId,
        claim: Arc<host_bridge::PeekClaim>,
    },
    Detach {
        tab: TabId,
        channel: Option<u32>,
        release: bool,
    },
    Input(u32, Vec<u8>),
    Resize(u32, u16, u16),
}

pub(crate) enum PluginReply {
    Action(PluginActionRunResult),
    Terminated,
    Promoted(Box<PluginOverlayPromoteResult>),
    Attached(TabStreamHandle),
    Claimed(u64),
    Detached,
}

pub(crate) struct PluginTuiOverlay {
    pub connection: PluginConnection,
    pub(super) return_focus_zone: Option<FocusHandle>,
    pub(super) action: ActionTarget,
    pub confirm_terminate: bool,
    pub pending: Option<u64>,
    pub(super) claim_req: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ViewTarget {
    pub(super) host: String,
    pub(super) room: Option<RoomId>,
    pub(super) tab: Option<(TabId, u64)>,
    pub(super) peek: Option<(String, TabId, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActionTarget {
    pub(super) context: ViewTarget,
    pub(super) connection: PluginConnection,
    pub(super) view_gen: u64,
    pub(super) plugin: String,
    pub(super) id: String,
    pub(super) scope: PluginActionScope,
    pub(super) rev: u64,
}

pub(super) struct PendingPluginTab {
    pub(super) key: RoomKey,
    pub(super) tab: TabId,
    pub(super) connection: PluginConnection,
    pub(super) detach_req: Option<u64>,
}

pub(super) struct PendingAction {
    pub(super) req_id: u64,
    pub(super) target: ActionTarget,
    pub(super) return_focus_zone: Option<FocusHandle>,
}

#[derive(Clone)]
pub(crate) struct ActionRow {
    pub(super) target: ActionTarget,
    pub(super) label: String,
    pub(super) shortcut: Shortcut,
}

#[derive(Clone)]
pub(super) enum Shortcut {
    None,
    Bound(String, Keystroke),
    Conflict,
}

pub(super) struct HostPlugins {
    pub(super) connection: PluginConnection,
    pub(super) last_rev: Option<u64>,
    pub(super) snapshot: Result<Arc<PluginStreamEvent>, String>,
}

#[derive(Default)]
pub(crate) struct PluginOverlayState {
    pub(crate) overlay: Option<PluginTuiOverlay>,
    pub(super) hosts: HashMap<String, HostPlugins>,
    pub(super) overrides: HashMap<String, Option<String>>,
    pub(super) view: ViewTarget,
    pub(super) view_generation: Arc<AtomicU64>,
    pub(super) request: Option<PendingAction>,
    pub(super) pending_tab: Option<PendingPluginTab>,
    pub(crate) releasing: HashMap<(String, TabId), u64>,
    pub(super) focus_after_termination: bool,
    pub(super) settings_host: Option<String>,
    pub(super) revoke: Option<(String, PluginConnection, PluginInfo)>,
    pub(super) admin_notice: Option<(String, String)>,
    pub return_focus: Option<Option<FocusHandle>>,
}

impl PluginOverlayState {
    pub(super) fn view_gen(&self) -> u64 {
        self.view_generation.load(Ordering::Acquire)
    }

    pub(super) fn observe(&mut self, view: ViewTarget) {
        if self.view != view {
            self.view = view;
            self.view_generation.fetch_add(1, Ordering::Release);
            self.request = None;
            self.pending_tab = None;
        }
    }

    pub fn invalidate_host(&mut self, host: &str) {
        self.hosts.remove(host);
        self.releasing.retain(|(profile, _), _| profile != host);
        if self
            .admin_notice
            .as_ref()
            .is_some_and(|(profile, _)| profile == host)
        {
            self.admin_notice = None;
        }
        if self
            .pending_tab
            .as_ref()
            .is_some_and(|pending| pending.key.host_id == host)
        {
            self.pending_tab = None;
        }
        if self
            .request
            .as_ref()
            .is_some_and(|request| request.target.context.host == host)
        {
            self.request = None;
        }
    }

    pub fn admin_result(&mut self, host: &str, result: Result<(), String>) {
        self.admin_notice = Some((
            host.into(),
            result.map_or_else(
                |error| sanitize_display_text(&error, 240),
                |()| "Plugin settings updated".into(),
            ),
        ));
    }

    pub fn snapshot(
        &mut self,
        host: &str,
        connection: PluginConnection,
        next: Arc<PluginStreamEvent>,
    ) {
        let PluginStreamEvent::Snapshot {
            plugins_rev: next_rev,
            ..
        } = *next;
        if let Some(old) = self.hosts.get(host)
            && old.connection == connection
            && let Some(rev) = old.last_rev
            && (next_rev < rev || (next_rev == rev && old.snapshot.is_ok()))
        {
            return;
        }
        self.hosts.insert(
            host.into(),
            HostPlugins {
                connection,
                last_rev: Some(next_rev),
                snapshot: Ok(next),
            },
        );
    }

    pub fn unavailable(&mut self, host: &str, connection: PluginConnection, message: String) {
        let last_rev = self
            .hosts
            .get(host)
            .filter(|old| old.connection == connection)
            .and_then(|old| old.last_rev);
        self.hosts.insert(
            host.into(),
            HostPlugins {
                connection,
                last_rev,
                snapshot: Err(sanitize_display_text(&message, 300)),
            },
        );
    }
}

pub(super) fn action_fields(
    action: &PluginActionSpec,
) -> (&str, &str, PluginActionScope, Option<&str>, &'static str) {
    match action {
        PluginActionSpec::Rpc {
            id,
            label,
            scope,
            default_shortcut,
            ..
        } => (id, label, *scope, default_shortcut.as_deref(), "RPC"),
        PluginActionSpec::Tui {
            id,
            label,
            scope,
            default_shortcut,
            mode,
            ..
        } => (
            id,
            label,
            *scope,
            default_shortcut.as_deref(),
            match mode {
                PluginTuiMode::Tab => "TUI·Tab",
                PluginTuiMode::Overlay => "TUI·Overlay",
            },
        ),
    }
}

impl ActionTarget {
    pub(super) fn params(&self, grid: (u16, u16)) -> Option<PluginActionRunParams> {
        let (room, tab) = match self.scope {
            PluginActionScope::Host => (None, None),
            PluginActionScope::Room => (Some(self.context.room.clone()?), None),
            PluginActionScope::Tab => (
                Some(self.context.room.clone()?),
                Some(self.context.tab.clone()?),
            ),
        };
        Some(PluginActionRunParams {
            plugin: self.plugin.clone(),
            action_id: self.id.clone(),
            expected_action_rev: self.rev,
            scope_room_id: room,
            scope_tab_id: tab.as_ref().map(|(id, _)| id.clone()),
            expected_tab_gen: tab.map(|(_, generation)| generation),
            cols: Some(grid.0),
            rows: Some(grid.1),
        })
    }
}

pub(super) fn badge_label(badge: &PluginBadge) -> Option<(String, String)> {
    let icon = sanitize_display_text(&badge.icon, 24);
    let label = sanitize_display_text(&badge.label, 80);
    if icon.trim().is_empty() || label.trim().is_empty() {
        return None;
    }
    let label = format!("{icon} {label}");
    let detail = badge
        .detail
        .as_ref()
        .map(|d| sanitize_display_text(d, 160))
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| label.clone(), |detail| format!("{label}: {detail}"));
    Some((label, detail))
}

#[derive(Default)]
pub(super) struct PaletteDraft {
    text: String,
    pub(super) marked: String,
}
impl PaletteDraft {
    pub(super) fn value(&self) -> &str {
        &self.text
    }
    pub(super) fn has_marked(&self) -> bool {
        !self.marked.is_empty()
    }
    pub(super) fn pop_char(&mut self) {
        self.text.pop();
    }
    pub(super) fn paste(&mut self, text: &str) {
        self.text.push_str(&sanitize_display_text(
            text,
            80usize.saturating_sub(self.text.chars().count()),
        ));
    }
}
