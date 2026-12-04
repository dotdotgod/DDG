//! Client-local room projection and host-authoritative Git inventory.
#[cfg(test)]
mod tests;
use super::*;
use ddg_agents_proto::{
    host::{
        RepoWorktreesErrorCode, RepoWorktreesResult, RepoWorktreesStatus, RoomAttachRepoParams,
        RoomDetachRepoParams, WorktreeBranchMode, WorktreeCreateParams, WorktreeCreateResult,
        WorktreeInfo, WorktreeListParams, WorktreeListResult, WorktreeRemoveParams,
        WorktreeRemoveResult,
    },
    rpc::RpcError,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorktreeConnection(pub u64, pub PresetConnection);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorktreeTicket {
    pub key: RoomKey,
    pub connection: WorktreeConnection,
    seq: u64,
}

#[derive(Debug)]
pub(super) enum WorktreeCommand {
    List(WorktreeListParams),
    Attach(RoomAttachRepoParams),
    Detach(RoomDetachRepoParams),
    Create(WorktreeCreateParams),
    Remove(WorktreeRemoveParams),
    Tab(TabCreateParams),
    Split(TabSplitParams),
}

pub(super) enum WorktreeReply {
    List(WorktreeListResult),
    Attached,
    Detached,
    Created(WorktreeCreateResult),
    Removed(WorktreeRemoveResult),
    Tab(TabId),
}

#[derive(Default)]
pub(super) struct WorktreeState {
    expanded_rooms: HashSet<RoomKey>,
    inventory: HashMap<RoomKey, Inventory>,
    context: Option<(RoomKey, Option<WorktreeScope>)>,
    seq: u64,
    tab_request: Option<WorktreeTicket>,
    pending_attach_notice: Option<WorktreeTicket>,
    #[cfg(test)]
    pub(super) repo_picker: Option<tokio::sync::oneshot::Sender<Option<PathBuf>>>,
    pending_tab: Option<(WorktreeTicket, TabId)>,
    keyboard: bool,
}

struct Inventory {
    ticket: WorktreeTicket,
    repos: Vec<String>,
    result: Option<Result<Vec<RepoWorktreesResult>, String>>,
}

#[derive(Clone)]
enum WorktreeAction {
    Detach(AttachedRepoRecord),
    Create(AttachedRepoRecord),
    Remove(AttachedRepoRecord, WorktreeInfo),
}

pub(super) struct WorktreeModal {
    key: RoomKey,
    connection: WorktreeConnection,
    action: WorktreeAction,
    inputs: Vec<Entity<ModalTextInput>>,
    field: usize,
    mode: usize,
    pending: Option<WorktreeTicket>,
    force: Option<u8>,
    error: Option<String>,
}

const ATTACH_SENT: &str = "Repository attach was already sent to the host; waiting for host confirmation.";
const ATTACH_LOST: &str = "Connection lost while attaching the repository. Check the room after reconnecting.";
const MODES: [&str; 3] = ["New Branch", "Existing Branch", "Detached"];

pub(super) fn layout_matches_tabs(layout: &RoomLayout, tabs: &[TabRecord]) -> bool {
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

fn next_force(error: &RpcError, path: &str, previous: u8) -> Option<u8> {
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
fn is_absolute_host_path(path: &str) -> bool {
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

fn worktree_label<'a>(path: &'a str, branch: Option<&'a str>) -> &'a str {
    branch
        .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b))
        .or_else(|| path.rsplit(['/', '\\']).find(|s| !s.is_empty()))
        .unwrap_or(path)
}

fn repo_error(code: RepoWorktreesErrorCode) -> &'static str {
    match code {
        RepoWorktreesErrorCode::GitNotInstalled => "git_not_installed",
        RepoWorktreesErrorCode::NotAGitRepo => "not_a_git_repo",
        RepoWorktreesErrorCode::PathMissing => "path_missing",
        RepoWorktreesErrorCode::PermissionDenied => "permission_denied",
        RepoWorktreesErrorCode::GitCommandFailed => "git_command_failed",
    }
}

impl Desktop {
    fn worktree_room(&self, key: &RoomKey) -> Option<&RoomView> {
        self.machine(&key.host_id).filter(|m| m.has_live_catalog())?
            .rooms
            .iter()
            .find(|room| room.id == key.room_id)
    }

    pub(super) fn worktree_status(&self, host: &str) -> Option<&'static str> {
        if !self.machine(host).is_some_and(MachineView::has_live_catalog)
            || self.bridge.worktree_connection(host).is_none()
        {
            Some("offline")
        } else if !self.bridge.supports_git_worktrees(host) {
            Some("host_update_required")
        } else {
            None
        }
    }

    pub(super) fn active_scope_available(&self) -> bool {
        self.room().is_none_or(|r| r.active_scope.is_none())
            || self.worktree_status(&self.active_host_id).is_none()
    }

    pub(super) fn sync_worktree_context(&mut self) {
        let context = self.room().filter(|_| self.is_active_connected()).map(|room| {
            (
                RoomKey {
                    host_id: self.active_host_id.clone(),
                    room_id: room.id.clone(),
                },
                room.active_scope.clone(),
            )
        });
        if self.worktrees.context != context {
            let changed_room = self.worktrees.context.as_ref().map(|(key, _)| key)
                != context.as_ref().map(|(key, _)| key);
            self.worktrees.context = context;
            self.worktrees.tab_request = None;
            self.worktrees.pending_tab = None;
            self.worktrees
                .inventory
                .retain(|_, entry| entry.result.is_some());
            if changed_room {
                self.worktrees.keyboard = false;
            }
            if matches!(
                self.active_overlay,
                Some(ActiveOverlay::TabAddMenu(_) | ActiveOverlay::AgentLauncher(_))
            ) || changed_room && matches!(self.active_overlay, Some(ActiveOverlay::Worktree(_)))
            {
                self.active_overlay = None;
            }
        }
        if let Some(ActiveOverlay::Worktree(modal)) = &self.active_overlay {
            let connected = self.worktree_status(&modal.key.host_id).is_none()
                && self.bridge.worktree_connection(&modal.key.host_id).as_ref()
                    == Some(&modal.connection);
            let target_exists =
                self.worktree_room(&modal.key)
                    .is_some_and(|room| match &modal.action {
                        WorktreeAction::Create(repo) | WorktreeAction::Remove(repo, _) => {
                            room.repos.iter().any(|r| r.id == repo.id)
                        }
                        WorktreeAction::Detach(repo) => {
                            modal.pending.is_some() || room.repos.iter().any(|r| r.id == repo.id)
                        }
                    });
            if !connected || !target_exists {
                if modal.pending.is_some() {
                    self.notice = Some("Stopped waiting for the Git action. Refresh worktrees to check the outcome before retrying.".into());
                }
                self.active_overlay = None;
            }
        }
    }

    fn ticket(&mut self, key: RoomKey) -> Option<WorktreeTicket> {
        self.worktree_room(&key)?;
        let connection = self.bridge.worktree_connection(&key.host_id)?;
        self.worktrees.seq += 1;
        Some(WorktreeTicket {
            key,
            connection,
            seq: self.worktrees.seq,
        })
    }

    pub(super) fn sync_worktree_inventory(&mut self) {
        let mut expanded = std::mem::take(&mut self.worktrees.expanded_rooms);
        expanded.retain(|key| {
            self.worktree_room(key)
                .is_some_and(|room| !room.repos.is_empty())
        });
        let mut inventory = std::mem::take(&mut self.worktrees.inventory);
        inventory.retain(|key, entry| {
            expanded.contains(key)
                && self.worktree_status(&key.host_id).is_none()
                && self.bridge.worktree_connection(&key.host_id).as_ref()
                    == Some(&entry.ticket.connection)
                && self
                    .worktree_room(key)
                    .is_some_and(|room| room.repos.iter().map(|r| &r.id).eq(entry.repos.iter()))
        });
        for key in &expanded {
            if inventory.contains_key(key)
                || self.worktree_status(&key.host_id).is_some()
                || matches!(&self.active_overlay, Some(ActiveOverlay::Worktree(modal)) if modal.key == *key && modal.pending.is_some())
                || self.room_repo_pending().is_some_and(|ticket| ticket.key == *key)
            {
                continue;
            }
            let repos = self
                .worktree_room(key)
                .unwrap()
                .repos
                .iter()
                .map(|repo| repo.id.clone())
                .collect();
            if let Some(ticket) = self.ticket(key.clone()) {
                let command = WorktreeCommand::List(WorktreeListParams {
                    room_id: key.room_id.clone(),
                    repo_id: None,
                });
                self.bridge.request_worktree(ticket.clone(), command);
                inventory.insert(
                    key.clone(),
                    Inventory {
                        ticket,
                        repos,
                        result: None,
                    },
                );
            }
        }
        self.worktrees.inventory = inventory;
        self.worktrees.expanded_rooms = expanded;
    }

    pub(super) fn start_scoped_tab(&mut self, command: WorktreeCommand) {
        self.sync_worktree_context();
        let Some((key, _)) = self.worktrees.context.clone() else {
            return;
        };
        if let Some(ticket) = self.ticket(key) {
            self.worktrees.pending_tab = None;
            self.worktrees.tab_request = Some(ticket.clone());
            self.bridge.request_worktree(ticket, command);
        } else {
            self.notice = Some("Not connected to this machine.".into());
        }
    }

    pub(super) fn finish_scoped_tab_selection(&mut self) {
        let Some((ticket, id)) = &self.worktrees.pending_tab else {
            return;
        };
        if self
            .bridge
            .worktree_connection(&ticket.key.host_id)
            .as_ref()
            != Some(&ticket.connection)
        {
            self.worktrees.pending_tab = None;
            return;
        }
        let id = id.clone();
        if self
            .room_mut()
            .is_some_and(|room| room.select_tab_in_scope(&id))
        {
            self.worktrees.pending_tab = None;
            self.ensure_selected_attached();
        }
    }

    pub(super) fn apply_worktree_reply(
        &mut self,
        ticket: WorktreeTicket,
        result: Result<WorktreeReply, RpcError>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .machine(&ticket.key.host_id)
            .is_some_and(MachineView::has_live_catalog)
            || self
                .bridge
                .worktree_connection(&ticket.key.host_id)
                .as_ref()
                != Some(&ticket.connection)
        {
            return false;
        }
        if self.room_repo_pending() == Some(&ticket) {
            // Catalog/connection events may reach the editor before this reply.
            self.dismiss_unavailable_room_rename(cx);
        }
        if self.room_repo_pending() == Some(&ticket)
            || self.worktrees.pending_attach_notice.as_ref() == Some(&ticket)
        {
            return self.apply_room_repo_reply(&ticket, result, cx);
        }
        if self.worktrees.tab_request.as_ref() == Some(&ticket) {
            self.worktrees.tab_request = None;
            match result {
                Ok(WorktreeReply::Tab(id)) => {
                    self.worktrees.pending_tab = Some((ticket, id));
                    self.finish_scoped_tab_selection();
                }
                Err(error) => self.notice = Some(error.message),
                _ => unreachable!("tab request returned a non-tab response"),
            }
            return true;
        }
        if let Some(entry) = self
            .worktrees
            .inventory
            .get(&ticket.key)
            .filter(|entry| entry.ticket == ticket && entry.result.is_none())
        {
            if !self
                .worktree_room(&ticket.key)
                .is_some_and(|room| room.repos.iter().map(|r| &r.id).eq(entry.repos.iter()))
            {
                return false;
            }
            let result = match result {
                Ok(WorktreeReply::List(result)) => Ok(result.repos),
                Err(error) => Err(error.message),
                _ => unreachable!("inventory request returned a non-list response"),
            };
            let active_room = self
                .worktrees
                .context
                .as_ref()
                .is_some_and(|(key, _)| *key == ticket.key);
            let removed_scope = active_room && self.room().is_some_and(|room| room.active_scope.as_ref().is_some_and(|scope| {
                !room.tabs.iter().any(|tab| tab.worktree_scope.as_ref() == Some(scope))
                    && result.as_ref().ok().and_then(|repos| repos.iter().find(|r| r.repo_id == scope.repo_id)).is_some_and(|repo| {
                        matches!(&repo.status, RepoWorktreesStatus::Ok { items } if !items.iter().any(|w| w.path == scope.worktree_path))
                    })
            }));
            self.worktrees
                .inventory
                .get_mut(&ticket.key)
                .unwrap()
                .result = Some(result);
            if removed_scope {
                self.room_mut().unwrap().select_scope(None);
                self.sync_worktree_context();
                self.ensure_selected_attached();
            }
            return true;
        }
        if let Some(ActiveOverlay::Worktree(modal)) = &mut self.active_overlay
            && modal.pending.as_ref() == Some(&ticket)
        {
            modal.pending = None;
            match result {
                Err(error) => {
                    if let WorktreeAction::Remove(_, item) = &modal.action {
                        modal.force = next_force(&error, &item.path, modal.force.unwrap_or(0));
                    }
                    modal.error = Some(error.message);
                }
                Ok(reply) => {
                    let status = |repo: &RepoWorktreesResult| match &repo.status {
                        RepoWorktreesStatus::Ok { .. } => String::new(),
                        RepoWorktreesStatus::Error { code, message } => format!(
                            " Inventory refresh failed ({}): {message}",
                            repo_error(*code)
                        ),
                    };
                    self.notice = Some(match reply {
                        WorktreeReply::Detached => {
                            "Repository detached. Git files and sessions were not removed.".into()
                        }
                        WorktreeReply::Created(result) => format!(
                            "Created {}.{}",
                            result.worktree.path,
                            status(&result.repo_worktrees)
                        ),
                        WorktreeReply::Removed(result) if !result.git_removed => {
                            "Git did not remove the worktree. Refresh before retrying.".into()
                        }
                        WorktreeReply::Removed(result) if !result.catalog_saved => format!(
                            "Git removed {}, but DDG could not save the catalog: {}. Refresh worktrees to reconcile; do not retry removal.",
                            result.removed_path,
                            result
                                .catalog_save_error
                                .as_deref()
                                .unwrap_or("unknown error"),
                        ),
                        WorktreeReply::Removed(result) => format!(
                            "Removed {}.{}",
                            result.removed_path,
                            status(&result.repo_worktrees)
                        ),
                        _ => unreachable!("mutation returned a non-mutation response"),
                    });
                    self.active_overlay = None;
                    self.worktrees.inventory.remove(&ticket.key);
                }
            }
            return true;
        }
        false
    }

    pub(super) fn select_sidebar_scope(
        &mut self,
        key: &RoomKey,
        scope: Option<WorktreeScope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane_drag.is_some() {
            return;
        }
        self.close_find(window);
        self.active_host_id.clone_from(&key.host_id);
        self.close_peek(false);
        self.active_room_id = Some(key.room_id.clone());
        self.dismiss_rename(true, cx);
        self.active_overlay = None;
        if let Some(room) = self.room_mut() {
            room.select_scope(scope);
        }
        self.sync_worktree_context();
        self.schedule_room_icons();
        self.ensure_selected_attached();
        self.focus.focus(window);
    }

    pub(super) fn leave_worktree_keyboard(&mut self) {
        self.worktrees.keyboard = false;
    }

    fn toggle_worktrees(&mut self, key: &RoomKey) {
        if !self.worktrees.expanded_rooms.remove(key) {
            self.worktrees.expanded_rooms.insert(key.clone());
        } else {
            self.worktrees.inventory.remove(key);
        }
    }

    pub(super) fn room_worktree_chevron(
        &self,
        key: &RoomKey,
        room: &RoomView,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if room.repos.is_empty() {
            return None;
        }
        let expanded = self.worktrees.expanded_rooms.contains(key);
        let glyph = if expanded {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };
        let key = key.clone();
        Some(
            icon_box(px(self.ui_scale.px(17.)))
                .id("room-worktrees-chevron")
                .debug_selector(|| "room-worktrees-chevron".into())
                .cursor_pointer()
                .tooltip(|_, cx| {
                    cx.new(|_| AgentTooltip("Toggle worktrees (F6, then ←/→)".into(), 252.))
                        .into()
                })
                .child(icon(glyph, self.ui_scale.px(10.), rgb(0xbcbcbc)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_worktrees(&key);
                    cx.notify();
                })),
        )
    }

    pub(super) fn render_room_tree(
        &self,
        machine: &MachineView,
        room: &RoomView,
        indented: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = &machine.profile.id;
        let key = RoomKey {
            host_id: host.clone(),
            room_id: room.id.clone(),
        };
        let row = self.render_room_row(host, room, indented, compact, cx);
        if room.repos.is_empty() || !self.worktrees.expanded_rooms.contains(&key) {
            return row.into_any_element();
        }
        let status = self.worktree_status(host);
        let inventory = self.worktrees.inventory.get(&key).and_then(|entry| {
            (self.bridge.worktree_connection(host).as_ref() == Some(&entry.ticket.connection))
                .then_some(entry.result.as_ref())
                .flatten()
        });
        let key_refresh = key.clone();
        div()
            .id(stable_elem_id("room-worktrees", &[host, &room.id]))
            .flex()
            .flex_col()
            .gap_1()
            .child(row)
            .child(
                div()
                    .pl_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .children(status.map(Self::worktree_badge))
                    .when(
                        self.worktrees.keyboard
                            && self
                                .worktrees
                                .context
                                .as_ref()
                                .is_some_and(|(active, _)| *active == key),
                        |d| d.child(Self::worktree_badge("↑/↓ Select · ← Collapse · Esc Exit")),
                    )
                    .when(status.is_none(), |d| {
                        d.child(
                            Self::action_button(
                                cx,
                                "refresh-worktrees",
                                "Refresh worktrees",
                                move |this, _, _| {
                                    this.worktrees.inventory.remove(&key_refresh);
                                },
                            )
                            .debug_selector(|| "refresh-worktrees".into()),
                        )
                    })
                    .children(
                        inventory
                            .and_then(|r| r.as_ref().err())
                            .map(|s| Self::worktree_badge(s)),
                    )
                    .children(room.repos.iter().map(|repo| {
                        let repo_status = inventory
                            .and_then(|r| r.as_ref().ok())
                            .and_then(|results| results.iter().find(|r| r.repo_id == repo.id))
                            .map(|r| &r.status);
                        self.render_repo_tree(&key, room, repo, repo_status, status.is_none(), cx)
                    })),
            )
            .into_any_element()
    }

    pub(super) fn worktree_badge(message: &str) -> Div {
        let display = sanitize_display_text(message, 1024);
        let selector = display.clone();
        div()
            .debug_selector(move || format!("worktree-status:{selector}"))
            .text_xs()
            .text_color(rgb(0xe5c07b))
            .child(display)
    }

    fn render_repo_tree(
        &self,
        key: &RoomKey,
        room: &RoomView,
        repo: &AttachedRepoRecord,
        status: Option<&RepoWorktreesStatus>,
        online: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let items = match status {
            Some(RepoWorktreesStatus::Ok { items }) => items.as_slice(),
            _ => &[],
        };
        let saved = room
            .tabs
            .iter()
            .filter_map(|t| t.worktree_scope.as_ref())
            .filter(|scope| {
                scope.repo_id == repo.id
                    && !items.iter().any(|item| item.path == scope.worktree_path)
            })
            .map(|s| s.worktree_path.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let label = sanitize_display_text(&repo.label, DISPLAY_TEXT_LIMIT);
        let common_dir = sanitize_display_text(&repo.common_dir, 1024);
        let summary = match status {
            Some(RepoWorktreesStatus::Error { code, message }) => {
                Some(format!("{}: {message}", repo_error(*code)))
            }
            Some(RepoWorktreesStatus::Ok { items }) if items.is_empty() => {
                Some("No worktrees.".into())
            }
            None if online
                && self
                    .worktrees
                    .inventory
                    .get(key)
                    .is_none_or(|entry| entry.result.is_none()) =>
            {
                Some("Loading worktrees…".into())
            }
            None if self
                .worktrees
                .inventory
                .get(key)
                .is_some_and(|entry| matches!(entry.result, Some(Ok(_)))) =>
            {
                Some("Host did not return inventory for this repository.".into())
            }
            _ => None,
        };
        let key_create = key.clone();
        let key_detach = key.clone();
        let create = repo.clone();
        let detach = repo.clone();
        div()
            .id(stable_elem_id("room-repo", &[&repo.id]))
            .flex()
            .flex_col()
            .gap_1()
            .when(room.repos.len() > 1, |d| {
                d.child(
                    div()
                        .id("repo-heading")
                        .debug_selector(|| "repo-heading".into())
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label)
                        .tooltip(move |_, cx| {
                            cx.new(|_| AgentTooltip(common_dir.clone(), 280.)).into()
                        }),
                )
            })
            .when(online, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Self::action_button(
                                cx,
                                "new-worktree",
                                "New Worktree…",
                                move |this, window, cx| {
                                    this.open_worktree_modal(
                                        key_create.clone(),
                                        WorktreeAction::Create(create.clone()),
                                        window,
                                        cx,
                                    );
                                },
                            )
                            .debug_selector(|| "new-worktree".into()),
                        )
                        .child(
                            Self::action_button(
                                cx,
                                "detach-repo",
                                "Detach Repo",
                                move |this, window, cx| {
                                    this.open_worktree_modal(
                                        key_detach.clone(),
                                        WorktreeAction::Detach(detach.clone()),
                                        window,
                                        cx,
                                    );
                                },
                            )
                            .debug_selector(|| "detach-repo".into()),
                        ),
                )
            })
            .children(summary.as_deref().map(Self::worktree_badge))
            .children(items.iter().map(|item| {
                self.render_worktree_row(key, repo, &item.path, Some(item), online, cx)
            }))
            .children(
                saved
                    .into_iter()
                    .map(|path| self.render_worktree_row(key, repo, path, None, false, cx)),
            )
    }

    fn render_worktree_row(
        &self,
        key: &RoomKey,
        repo: &AttachedRepoRecord,
        path: &str,
        item: Option<&WorktreeInfo>,
        online: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let scope = WorktreeScope {
            repo_id: repo.id.clone(),
            worktree_path: path.into(),
        };
        let active = self
            .worktrees
            .context
            .as_ref()
            .is_some_and(|(k, s)| *k == *key && s.as_ref() == Some(&scope));
        let label = worktree_label(path, item.and_then(|i| i.branch.as_deref()));
        let key_click = key.clone();
        let key_remove = key.clone();
        let repo = repo.clone();
        let display_path = sanitize_display_text(path, 1024);
        let badges: Vec<_> = match item {
            Some(item) => [
                (item.is_main, "main"),
                (item.detached, "detached"),
                (item.locked.is_some(), "locked"),
                (item.prunable.is_some(), "prunable"),
                (item.bare, "bare"),
            ]
            .into_iter()
            .filter_map(|(show, label)| show.then_some(label))
            .collect(),
            None => vec!["saved tabs"],
        };
        let selector_path = path.to_owned();
        let remove_path = path.to_owned();
        div()
            .id(stable_elem_id("worktree", &[&repo.id, path]))
            .debug_selector(move || format!("worktree-{selector_path}"))
            .pl_1()
            .rounded_sm()
            .when(active, |d| d.bg(rgb(0x373737)))
            .hover(|d| d.bg(rgb(0x303030)))
            .cursor_pointer()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(sanitize_display_text(label, DISPLAY_TEXT_LIMIT)),
                    )
                    .children(item.filter(|_| online).cloned().map(|item| {
                        Self::action_button(
                            cx,
                            "remove-worktree",
                            "Remove…",
                            move |this, window, cx| {
                                this.open_worktree_modal(
                                    key_remove.clone(),
                                    WorktreeAction::Remove(repo.clone(), item.clone()),
                                    window,
                                    cx,
                                );
                            },
                        )
                        .debug_selector(move || format!("remove-worktree-{remove_path}"))
                    })),
            )
            .when(!badges.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .children(badges.into_iter().map(Self::worktree_badge)),
                )
            })
            .tooltip(move |_, cx| cx.new(|_| AgentTooltip(display_path.clone(), 280.)).into())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.worktrees.keyboard = false;
                this.select_sidebar_scope(&key_click, Some(scope.clone()), window, cx);
                cx.notify();
            }))
    }

    pub(super) fn scoped_tab_reorder_controls(&self, cx: &mut Context<Self>) -> Option<Div> {
        let room = self.room()?;
        if room.repos.is_empty() || !self.is_active_connected() || !self.active_scope_available() {
            return None;
        }
        let groups = room.projected_groups();
        let active = groups
            .iter()
            .position(|(idx, _)| *idx == room.selected_group)?;
        (groups.len() > 1).then(|| {
            div().flex().gap_1().children(
                [
                    (active.checked_sub(1), "Move Tab Left", "←"),
                    (
                        (active + 1 < groups.len()).then_some(active + 1),
                        "Move Tab Right",
                        "→",
                    ),
                ]
                .into_iter()
                .enumerate()
                .map(|(i, (target, label, arrow))| {
                    Self::action_button_with_style(
                        cx,
                        ("reorder-tab", i),
                        arrow,
                        target.is_some(),
                        |d| d.hover(|d| d.bg(rgb(0x394354))),
                        move |this, _, _| {
                            if let Some(target) = target {
                                this.reorder_scoped_group(target);
                            }
                        },
                    )
                    .tooltip(move |_, cx| cx.new(|_| AgentTooltip(label.into(), 200.)).into())
                }),
            )
        })
    }

    fn reorder_scoped_group(&mut self, target: usize) {
        if self.pane_drag.is_some() || !self.is_active_connected() || !self.active_scope_available()
        {
            return;
        }
        let Some(room) = self.room_mut() else { return };
        let Some((target, _)) = room.projected_groups().into_iter().nth(target) else {
            return;
        };
        if target == room.selected_group {
            return;
        }
        let Some(focus) = room.focused_tab_id().map(str::to_owned) else {
            return;
        };
        // Swap only the two active slots; inactive groups keep their original indices and trees.
        room.layout.groups.swap(target, room.selected_group);
        room.select_tab_in_scope(&focus);
        let (id, layout) = (room.id.clone(), room.layout.clone());
        self.bridge.set_room_layout(
            &self.active_host_id,
            id,
            self.active_machine().and_then(|m| m.catalog_seq),
            layout,
        );
    }

    pub(super) fn empty_scope_view(&self, cx: &mut Context<Self>) -> Div {
        let available = self.is_active_connected() && self.active_scope_available();
        let room = self.room().unwrap();
        let full = room.tabs.len() >= MAX_TABS_PER_ROOM;
        let scoped = !room.repos.is_empty();
        let label = match &room.active_scope {
            Some(scope) => format!(
                "No tabs in {}.",
                sanitize_display_text(&scope.worktree_path, 256)
            ),
            None if scoped => "No tabs in Room General.".into(),
            None => "No tabs in this room.".into(),
        };
        let selector = if scoped { "empty-worktree-scope" } else { "empty-room-tabs" };
        div()
            .debug_selector(move || selector.into())
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(label)
            .when(full, |d| {
                d.child(
                    div()
                        .debug_selector(|| "scope-full".into())
                        .child(format!("Full ({MAX_TABS_PER_ROOM}/{MAX_TABS_PER_ROOM})")),
                )
            })
            .when(available && !full, |d| {
                d.child(
                    Self::action_button(
                        cx,
                        "scope-empty-terminal",
                        "New Terminal",
                        |this, _, _| this.add_tab(),
                    )
                    .debug_selector(|| "scope-empty-terminal".into()),
                )
                .child(
                    Self::action_button(
                        cx,
                        "scope-empty-agent",
                        "Start Default Agent",
                        |this, _, _| this.launch_default(0),
                    )
                    .debug_selector(|| "scope-empty-agent".into()),
                )
            })
    }

    fn room_repo_pending(&self) -> Option<&WorktreeTicket> {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return None };
        state.room_edit.as_ref()?.repo_pending.as_ref()
    }

    pub(super) fn submit_room_repo_attach(&mut self, instance: u64, cx: &mut Context<Self>) {
        let Some(ActiveOverlay::RenameModal(state)) = &self.active_overlay else { return };
        let (RenameTarget::Room(key), Some(edit)) = (&state.target, &state.room_edit) else { return };
        if edit.instance_id != instance || !self.room_repo_editable(state, key)
            || self.rename_has_marked(state, cx)
        {
            return;
        }
        let path = edit.repo_input.read(cx).value().to_owned();
        let ticket = if is_absolute_host_path(&path) { self.ticket(key.clone()) } else { None };
        let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay else { return };
        let edit = state.room_edit.as_mut().unwrap();
        edit.repo_notice = None;
        if let Some(ticket) = ticket {
            edit.repo_error = None;
            edit.repo_pending = Some(ticket.clone());
            self.worktrees.inventory.remove(&ticket.key);
            let room_id = ticket.key.room_id.clone();
            self.bridge.request_worktree(ticket, WorktreeCommand::Attach(RoomAttachRepoParams {
                room_id,
                path,
                label: None,
            }));
        } else {
            edit.repo_error = Some("Enter an absolute path on the target machine.".into());
        }
        cx.notify();
    }

    pub(super) fn note_room_repo_dismissed(&mut self, ticket: WorktreeTicket, target_lost: bool) {
        let connected = self.worktree_status(&ticket.key.host_id) != Some("offline")
            && self.bridge.worktree_connection(&ticket.key.host_id).as_ref() == Some(&ticket.connection);
        self.notice = Some(if !target_lost {
            ATTACH_SENT
        } else if !connected {
            ATTACH_LOST
        } else {
            "The room is no longer available. Repository attach was already sent to the host."
        }.into());
        if connected {
            self.worktrees.pending_attach_notice = Some(ticket);
        }
    }

    pub(super) fn reconcile_room_repo_connections(&mut self, cx: &mut Context<Self>) {
        let disconnected = |ticket: &WorktreeTicket| {
            self.worktree_status(&ticket.key.host_id) == Some("offline")
                || self.bridge.worktree_connection(&ticket.key.host_id).as_ref() != Some(&ticket.connection)
        };
        let lost_editor = self.room_repo_pending().is_some_and(disconnected);
        if self.worktrees.pending_attach_notice.as_ref().is_some_and(disconnected) {
            self.worktrees.pending_attach_notice = None;
            self.notice = Some(ATTACH_LOST.into());
        }
        if lost_editor {
            self.dismiss_rename(true, cx);
        }
    }

    fn apply_room_repo_reply(
        &mut self,
        ticket: &WorktreeTicket,
        result: Result<WorktreeReply, RpcError>,
        cx: &mut Context<Self>,
    ) -> bool {
        let error = match result {
            Ok(WorktreeReply::Attached) => None,
            Err(error) => Some(error.message),
            _ => unreachable!("repository attach returned a non-attach response"),
        };
        if error.is_none() {
            self.worktrees.inventory.remove(&ticket.key);
        }
        if let Some(ActiveOverlay::RenameModal(state)) = &mut self.active_overlay
            && let Some(edit) = &mut state.room_edit
            && edit.repo_pending.as_ref() == Some(ticket)
        {
            edit.repo_pending = None;
            edit.repo_error = error;
            if edit.repo_error.is_none() {
                edit.repo_input.update(cx, |input, _| input.set_worktree_value(""));
                edit.repo_notice = Some("Repository attached.".into());
            }
        } else {
            self.worktrees.pending_attach_notice = None;
            self.notice = Some(error.unwrap_or_else(|| "Repository attached.".into()));
        }
        true
    }

    fn open_worktree_modal(
        &mut self,
        key: RoomKey,
        action: WorktreeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_worktree_context();
        if self.active_overlay.is_some() || self.worktree_status(&key.host_id).is_some() {
            return;
        }
        let Some(connection) = self.bridge.worktree_connection(&key.host_id) else {
            return;
        };
        let count = match action {
            WorktreeAction::Create(_) => 3,
            _ => 0,
        };
        let desktop = cx.weak_entity();
        let inputs = (0..count)
            .map(|_| cx.new(|_| ModalTextInput::worktree_field(desktop.clone())))
            .collect();
        self.worktrees.keyboard = false;
        self.active_overlay = Some(ActiveOverlay::Worktree(Box::new(WorktreeModal {
            key,
            connection,
            action,
            inputs,
            field: 0,
            mode: 0,
            pending: None,
            force: None,
            error: None,
        })));
        self.focus.focus(window);
        self.sync_terminal_interaction(Some(window), cx);
    }

    fn submit_worktree(&mut self, cx: &mut Context<Self>) {
        self.sync_worktree_context();
        let Some(ActiveOverlay::Worktree(modal)) = &mut self.active_overlay else {
            return;
        };
        if modal.pending.is_some() || modal.inputs.iter().any(|i| i.read(cx).has_marked()) {
            return;
        }
        let room_id = modal.key.room_id.clone();
        let field = |i: usize| modal.inputs[i].read(cx).value().to_owned();
        let command = match &modal.action {
            WorktreeAction::Create(_)
                if !is_absolute_host_path(modal.inputs[0].read(cx).value()) =>
            {
                modal.error = Some("Enter an absolute path on the target machine.".into());
                return;
            }
            WorktreeAction::Detach(repo) => WorktreeCommand::Detach(RoomDetachRepoParams {
                room_id,
                repo_id: repo.id.clone(),
            }),
            WorktreeAction::Create(repo) => {
                let reference = field(1);
                if reference.is_empty() {
                    modal.error = Some("Enter a branch name or target ref.".into());
                    return;
                }
                let branch_mode = match modal.mode {
                    0 => {
                        let start = field(2);
                        WorktreeBranchMode::NewBranch {
                            branch: reference,
                            start_point: (!start.is_empty()).then_some(start),
                        }
                    }
                    1 => WorktreeBranchMode::ExistingBranch { branch: reference },
                    _ => WorktreeBranchMode::Detached { target: reference },
                };
                WorktreeCommand::Create(WorktreeCreateParams {
                    room_id,
                    repo_id: repo.id.clone(),
                    path: field(0),
                    branch_mode,
                })
            }
            WorktreeAction::Remove(repo, item) => WorktreeCommand::Remove(WorktreeRemoveParams {
                room_id,
                repo_id: repo.id.clone(),
                worktree_path: item.path.clone(),
                force_level: modal.force.unwrap_or(0),
            }),
        };
        self.worktrees.seq += 1;
        let ticket = WorktreeTicket {
            key: modal.key.clone(),
            connection: modal.connection.clone(),
            seq: self.worktrees.seq,
        };
        modal.pending = Some(ticket.clone());
        modal.error = None;
        self.worktrees.inventory.remove(&ticket.key);
        self.bridge.request_worktree(ticket, command);
    }

    pub(super) fn worktree_input_is_current(&self, input: EntityId) -> bool {
        matches!(&self.active_overlay, Some(ActiveOverlay::Worktree(modal)) if modal.pending.is_none()
            && modal.inputs.get(modal.field).is_some_and(|field| field.entity_id() == input))
    }

    pub(super) fn worktree_modal_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(ActiveOverlay::Worktree(modal)) = &self.active_overlay else {
            return None;
        };
        let host = self.machine(&modal.key.host_id)?;
        let room = self.worktree_room(&modal.key)?;
        let pending = modal.pending.is_some();
        let (title, detail) = match &modal.action {
            WorktreeAction::Detach(repo) => (
                "Detach Repo",
                format!(
                    "{} ({})\nOnly the room connection is removed. Its tabs move to Room General; files and sessions are kept.",
                    repo.label, repo.common_dir
                ),
            ),
            WorktreeAction::Create(repo) => (
                "New Worktree",
                format!("{} ({})", repo.label, repo.common_dir),
            ),
            WorktreeAction::Remove(repo, item) => {
                let active_sessions = host
                    .rooms
                    .iter()
                    .flat_map(|room| &room.tabs)
                    .filter(|tab| {
                        tab.is_running()
                            && tab.worktree_scope.as_ref().is_some_and(|scope| {
                                scope.repo_id == repo.id && scope.worktree_path == item.path
                            })
                    })
                    .count();
                let lock = item.locked.as_ref().map_or(String::new(), |reason| {
                    format!(
                        "\nLocked: {}",
                        if reason.is_empty() {
                            "no reason given"
                        } else {
                            reason
                        }
                    )
                });
                (
                    "Remove Worktree",
                    format!(
                        "{} ({})\n{}\n{active_sessions} active scoped session(s); sessions will not be stopped.\nDirty or untracked files may be present; Git checks them on removal.{lock}",
                        repo.label, repo.common_dir, item.path
                    ),
                )
            }
        };
        let fields: &[&str] = match &modal.action {
            WorktreeAction::Create(_) => match modal.mode {
                0 => &[
                    "Worktree absolute path",
                    "New branch name",
                    "Start ref (optional)",
                ],
                1 => &["Worktree absolute path", "Existing branch name"],
                _ => &["Worktree absolute path", "Target ref"],
            },
            _ => &[],
        };
        let submit = if pending {
            "Working…"
        } else if modal.force.is_some() {
            "Force Remove"
        } else {
            title
        };
        let content = div().id("worktree-form").debug_selector(|| "worktree-form".into()).overflow_y_scroll()
            .min_h_0().flex().flex_col().gap_2()
            .child(div().text_xs().child(format!("Machine: {} ({}) · Room: {}", host.profile.label, modal.key.host_id, room.label())))
            .children(detail.lines().map(|s| div().child(sanitize_display_text(s, 1024))))
            .when(matches!(modal.action, WorktreeAction::Create(_)), |d| d.child(div().text_xs().text_color(rgb(0xbcbcbc))
                .child("Alt+←/→ Change mode · Tab Next field"))
                .child(div().flex().flex_wrap().gap_1()
                .children(MODES.into_iter().enumerate().map(|(mode, name)| {
                    Self::action_button(cx, ("worktree-create-mode", mode), name, move |this, _, _| {
                        if let Some(ActiveOverlay::Worktree(modal)) = &mut this.active_overlay && modal.pending.is_none() {
                            modal.mode = mode;
                            modal.field = 0;
                        }
                    }).when(mode == modal.mode, |d| d.bg(rgb(0x394354)))
                }))))
            .children(fields.iter().enumerate().map(|(index, label)| {
                let input = modal.inputs[index].clone();
                let draft = input.read(cx);
                let text = draft.value().to_owned();
                let marked = draft.marked.clone();
                let focus = self.focus.clone();
                let active = !pending && index == modal.field;
                div().child(div().text_xs().child(*label)).child(
                    div().id(("worktree-input", index)).debug_selector(move || format!("worktree-input-{index}"))
                        .relative().px_1().py_1().rounded_sm().border_1()
                        .border_color(rgb(if active { 0x80a8ff } else { 0x505050 }))
                        .overflow_hidden().whitespace_nowrap().cursor_text()
                        .child(div().flex().child(text).child(div().underline().child(marked)).when(active, |d| d.child("▏")))
                        .when(active, |d| d.child(canvas(|_, _, _| (), move |bounds, _, window, cx| {
                            window.handle_input(&focus, ElementInputHandler::new(bounds, input), cx);
                        }).absolute().size_full().top_0().left_0()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(ActiveOverlay::Worktree(modal)) = &mut this.active_overlay && modal.pending.is_none() {
                                modal.field = index;
                                this.focus.focus(window);
                                cx.notify();
                            }
                        })),
                )
            }))
            .when(pending, |d| d.child(Self::worktree_badge("Dismissing this window will not cancel the host action.")))
            .children(modal.error.as_deref().map(|err| div().debug_selector(|| "worktree-error".into())
                .children(err.lines().map(Self::worktree_badge))))
            .when(modal.force.is_some(), |d| d.child(Self::worktree_badge(if cfg!(target_os = "macos") {
                "Force can discard local changes or remove a locked worktree. Confirm with Force Remove or ⌘⇧Enter."
            } else {
                "Force can discard local changes or remove a locked worktree. Confirm with Force Remove or Ctrl+Shift+Enter."
            })))
            .child(div().flex().justify_end().gap_2()
                .child(Self::action_button(cx, "cancel-worktree", if pending { "Dismiss" } else { "Cancel" }, |this, _, _| this.active_overlay = None))
                .child(Self::action_button_with_style(cx, "submit-worktree", submit, !pending,
                    |b| Self::primary_action(b, !pending), |this, _, cx| this.submit_worktree(cx))
                    .debug_selector(|| "submit-worktree".into())));
        Some(deferred(self.overlay_panel(title, 430., content, cx)))
    }

    pub(super) fn worktree_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = &event.keystroke;
        if let Some(ActiveOverlay::Worktree(modal)) = &mut self.active_overlay {
            let primary = if cfg!(target_os = "macos") {
                key.modifiers.platform
            } else {
                key.modifiers.control
            };
            if modal
                .inputs
                .get(modal.field)
                .is_some_and(|input| input.read(cx).has_marked())
            {
                return true;
            }
            match key.key.as_str() {
                "escape" => self.active_overlay = None,
                "enter"
                    if !event.is_held
                        && (modal.force.is_none() || primary && key.modifiers.shift) =>
                {
                    self.submit_worktree(cx)
                }
                "tab" if modal.pending.is_none() && !modal.inputs.is_empty() => {
                    let n = if modal.mode != 0 && modal.inputs.len() == 3 {
                        2
                    } else {
                        modal.inputs.len()
                    };
                    if !modal.inputs[modal.field].read(cx).has_marked() {
                        modal.field =
                            (modal.field + if key.modifiers.shift { n - 1 } else { 1 }) % n;
                    }
                }
                "left" | "right"
                    if key.modifiers.alt
                        && matches!(modal.action, WorktreeAction::Create(_))
                        && modal.pending.is_none() =>
                {
                    modal.mode = (modal.mode + if key.key == "left" { 2 } else { 1 }) % 3;
                    modal.field = 0;
                }
                _ => {
                    if let Some(input) = modal
                        .inputs
                        .get(modal.field)
                        .filter(|_| modal.pending.is_none())
                    {
                        let input = input.clone();
                        match key.key.as_str() {
                            "backspace" => input.update(cx, |i, _| i.pop_char()),
                            "v" if primary => {
                                if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text())
                                {
                                    input.update(cx, |i, _| i.paste(&text));
                                }
                            }
                            _ if !key.modifiers.platform && !key.modifiers.control => return true,
                            _ => {}
                        }
                    }
                }
            }
        } else if key.key == "f6"
            && self.active_overlay.is_none()
            && self.peek.is_none()
            && self.room().is_some_and(|room| !room.repos.is_empty())
        {
            self.worktrees.keyboard = !self.worktrees.keyboard;
        } else if self.worktrees.keyboard
            && self.active_overlay.is_none()
            && self.peek.is_none()
            && !key.modifiers.alt
            && !key.modifiers.shift
            && !key.modifiers.control
            && !key.modifiers.platform
        {
            let Some((target, active)) = self.worktrees.context.clone() else {
                return false;
            };
            match key.key.as_str() {
                "escape" => self.worktrees.keyboard = false,
                "left" | "right" => {
                    let expanded = self.worktrees.expanded_rooms.contains(&target);
                    if expanded != (key.key == "right") {
                        self.toggle_worktrees(&target);
                    }
                }
                "up" | "down" => {
                    let mut scopes = vec![None];
                    if self.worktrees.expanded_rooms.contains(&target) {
                        let room = self.room().unwrap();
                        let results = self
                            .worktrees
                            .inventory
                            .get(&target)
                            .and_then(|entry| entry.result.as_ref())
                            .and_then(|result| result.as_ref().ok());
                        for repo in &room.repos {
                            if let Some(RepoWorktreesStatus::Ok { items }) = results
                                .and_then(|r| r.iter().find(|r| r.repo_id == repo.id))
                                .map(|r| &r.status)
                            {
                                scopes.extend(items.iter().map(|w| {
                                    Some(WorktreeScope {
                                        repo_id: repo.id.clone(),
                                        worktree_path: w.path.clone(),
                                    })
                                }));
                            }
                            for s in room
                                .tabs
                                .iter()
                                .filter_map(|t| t.worktree_scope.as_ref())
                                .filter(|s| s.repo_id == repo.id)
                            {
                                if !scopes.contains(&Some(s.clone())) {
                                    scopes.push(Some(s.clone()));
                                }
                            }
                        }
                    }
                    let index = scopes
                        .iter()
                        .position(|scope| *scope == active)
                        .unwrap_or(0);
                    let next = if key.key == "up" {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(scopes.len() - 1)
                    };
                    self.select_sidebar_scope(&target, scopes.swap_remove(next), window, cx);
                }
                _ => return false,
            }
        } else {
            return false;
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
        true
    }
}
