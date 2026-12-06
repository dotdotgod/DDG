use crate::host_bridge::PresetConnection;
use crate::{RoomKey, RoomView, first_leaf};
use ddg_agents_proto::host::{
    RoomLayout, RoomRepoRecord, TabCreateParams, TabId, TabRecord, TabSplitParams, WorktreeScope,
};
use ddg_agents_proto::{
    host::{
        RepoWorktreesErrorCode, RepoWorktreesResult, RepoWorktreesStatus, WorktreeCreateParams,
        WorktreeCreateResult, WorktreeInfo, WorktreeListParams, WorktreeListResult,
        WorktreeRemoveParams, WorktreeRemoveResult,
    },
    rpc::RpcError,
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorktreeConnection(pub u64, pub PresetConnection);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorktreeTicket {
    pub key: RoomKey,
    pub connection: WorktreeConnection,
    pub(super) seq: u64,
}

#[derive(Debug)]
pub(crate) enum WorktreeCommand {
    List(WorktreeListParams),
    Create(WorktreeCreateParams),
    Remove(WorktreeRemoveParams),
    Tab(TabCreateParams),
    Split(TabSplitParams),
}

pub(crate) enum WorktreeReply {
    List(WorktreeListResult),
    Created(WorktreeCreateResult),
    Removed(WorktreeRemoveResult),
    Tab(TabId),
}

#[derive(Default)]
pub(crate) struct WorktreeState {
    pub(super) expanded_rooms: HashSet<RoomKey>,
    pub(super) inventory: HashMap<RoomKey, Inventory>,
    pub(super) context: Option<(RoomKey, Option<WorktreeScope>)>,
    pub(super) seq: u64,
    pub(super) tab_request: Option<WorktreeTicket>,
    pub(super) pending_tab: Option<(WorktreeTicket, TabId)>,
    pub(super) keyboard: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoomWorktreeControl {
    Toggle,
    CreateOnHover,
    None,
}

pub(super) struct Inventory {
    pub(super) ticket: WorktreeTicket,
    pub(super) repo_id: String,
    pub(super) result: Option<Result<Option<RepoWorktreesResult>, String>>,
}

#[derive(Clone)]
pub(super) enum WorktreeAction {
    Create(RoomRepoRecord),
    Remove(RoomRepoRecord, WorktreeInfo),
}

pub(super) const MODES: [&str; 3] = ["New Branch", "Existing Branch", "Detached"];

pub(crate) fn layout_matches_tabs(layout: &RoomLayout, tabs: &[TabRecord]) -> bool {
    let mut ids = Vec::new();
    for group in &layout.groups {
        group.leaf_ids(&mut ids);
    }
    ids.len() == tabs.len()
        && tabs.iter().all(|tab| ids.contains(&tab.id))
        && layout.groups.iter().all(|group| {
            let scope = tabs
                .iter()
                .find(|tab| tab.id == first_leaf(group))
                .map(|tab| &tab.worktree_scope);
            tabs.iter()
                .filter(|tab| group.contains(&tab.id))
                .all(|tab| Some(&tab.worktree_scope) == scope)
        })
}

pub(super) fn next_force(error: &RpcError, path: &str, previous: u8) -> Option<u8> {
    if error.data.code.as_deref() != Some("git_command_failed") {
        return None;
    }
    // shortcut: the frozen RPC returns Git stderr, not a typed refusal; offer
    // force only for recognized Git diagnostics, until the host exposes a reason.
    let message = error.message.trim_end();
    if previous < 2
        && (message
            == "fatal: cannot remove a locked working tree\nuse 'remove -f -f' to override or unlock first"
            || message
                == "fatal: cannot remove a locked working tree,\nuse 'remove -f -f' to override or unlock first")
    {
        Some(2)
    } else if previous == 0
        && message
            == format!(
                "fatal: '{path}' contains modified or untracked files, use --force to delete it"
            )
    {
        Some(1)
    } else {
        None
    }
}

// Match the private proto::host::is_absolute_host_path grammar: the remote
// host's path syntax need not match the OS running this UI.
pub(super) fn is_absolute_host_path(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    if path.starts_with('/') {
        return true;
    }
    let drive_rooted = |s: &str| matches!(s.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic());
    let unc_rooted = |s: &str| {
        let mut parts = s.split(['\\', '/']);
        matches!((parts.next(), parts.next()), (Some(server), Some(share))
            if !matches!(server, "" | "." | "?" | "..") && !matches!(share, "" | "." | ".."))
    };
    if let Some(verbatim) = path.strip_prefix(r"\\?\") {
        return drive_rooted(verbatim) || verbatim.strip_prefix(r"UNC\").is_some_and(unc_rooted);
    }
    drive_rooted(path) || path.strip_prefix(r"\\").is_some_and(unc_rooted)
}

pub(super) fn worktree_label<'a>(path: &'a str, branch: Option<&'a str>) -> &'a str {
    branch
        .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
        .or_else(|| path.rsplit(['/', '\\']).find(|s| !s.is_empty()))
        .unwrap_or(path)
}

pub(super) fn visible_worktree_rows<'a>(
    room: &'a RoomView,
    repo: &'a RoomRepoRecord,
    status: Option<&'a RepoWorktreesStatus>,
) -> impl Iterator<Item = (&'a str, Option<&'a WorktreeInfo>)> {
    let items = match status {
        Some(RepoWorktreesStatus::Ok { items }) => items.as_slice(),
        _ => &[],
    };
    // Compare against all inventory items so an excluded path cannot become a saved row.
    let saved = room
        .tabs
        .iter()
        .filter_map(|t| t.worktree_scope.as_ref())
        .filter(|scope| {
            scope.repo_id == repo.id && !items.iter().any(|item| item.path == scope.worktree_path)
        })
        .map(|s| s.worktree_path.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    items
        .iter()
        .filter(|item| !item.is_main)
        .map(|item| (item.path.as_str(), Some(item)))
        .chain(saved.into_iter().map(|path| (path, None)))
}

pub(super) fn repo_error(code: RepoWorktreesErrorCode) -> &'static str {
    match code {
        RepoWorktreesErrorCode::GitNotInstalled => "git_not_installed",
        RepoWorktreesErrorCode::NotAGitRepo => "not_a_git_repo",
        RepoWorktreesErrorCode::PathMissing => "path_missing",
        RepoWorktreesErrorCode::PermissionDenied => "permission_denied",
        RepoWorktreesErrorCode::GitCommandFailed => "git_command_failed",
    }
}

pub(super) struct ScopeChanged {
    pub changed_room: bool,
}
impl WorktreeState {
    pub(super) fn issue_ticket(
        &mut self,
        key: RoomKey,
        connection: WorktreeConnection,
    ) -> WorktreeTicket {
        self.seq += 1;
        WorktreeTicket {
            key,
            connection,
            seq: self.seq,
        }
    }
    pub(super) fn update_context(
        &mut self,
        context: Option<(RoomKey, Option<WorktreeScope>)>,
    ) -> Option<ScopeChanged> {
        if context == self.context {
            return None;
        }
        let changed_room =
            self.context.as_ref().map(|(key, _)| key) != context.as_ref().map(|(key, _)| key);
        self.context = context;
        self.tab_request = None;
        self.pending_tab = None;
        self.inventory.retain(|_, entry| entry.result.is_some());
        if changed_room {
            self.keyboard = false;
        }
        Some(ScopeChanged { changed_room })
    }
}
