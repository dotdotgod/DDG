//! Client-local room projection and host-authoritative Git inventory.
mod controller;
mod host;
mod model;
#[cfg(test)]
mod tests;
mod view;

pub(crate) use controller::{
    active_scope_available, apply_worktree_reply, finish_scoped_tab_selection, insert_tab_group,
    leave_worktree_keyboard, select_sidebar_scope, start_scoped_tab, sync_worktree_context,
    sync_worktree_inventory, worktree_input_is_current, worktree_key,
};
#[cfg(test)]
pub(crate) use controller::{
    room_worktree_control, worktree_inventory, worktree_room, worktree_status,
};
pub(crate) use host::WorktreeHost;
#[cfg(test)]
pub(crate) use model::RoomWorktreeControl;
pub(crate) use model::{
    WorktreeCommand, WorktreeConnection, WorktreeReply, WorktreeState, WorktreeTicket,
    layout_matches_tabs,
};
pub(crate) use view::WorktreeModal;
#[cfg(test)]
pub(crate) use view::repo_worktree_summary;
pub(crate) use view::{
    empty_scope_view, render_room_tree, room_worktree_action, worktree_modal_view,
};
