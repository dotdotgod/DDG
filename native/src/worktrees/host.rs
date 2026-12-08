use super::{WorktreeCommand, WorktreeConnection, WorktreeModal, WorktreeState, WorktreeTicket};
use crate::{
    MachineView, RoomKey, RoomView, layout::TabDrag, modal_input::ModalTextInput, ui_scale::UiScale,
};
use ddg_agents_proto::host::{PaneNode, RoomId, RoomLayout};
use gpui::{AnyElement, Context, Div, Entity, FocusHandle, Stateful, Window};

pub(crate) trait WorktreeHost: Sized + 'static {
    fn worktree_state(&self) -> &WorktreeState;
    fn worktree_state_mut(&mut self) -> &mut WorktreeState;
    fn machine(&self, host: &str) -> Option<&MachineView>;
    fn machines(&self) -> &[MachineView];
    fn active_host_id(&self) -> &str;
    fn room(&self) -> Option<&RoomView>;
    fn room_mut(&mut self) -> Option<&mut RoomView>;
    fn worktree_connection(&self, host: &str) -> Option<WorktreeConnection>;
    fn request_worktree(&self, ticket: WorktreeTicket, command: WorktreeCommand);
    fn has_overlay(&self) -> bool;
    fn has_peek(&self) -> bool;
    fn worktree_modal(&self) -> Option<&WorktreeModal>;
    fn worktree_modal_mut(&mut self) -> Option<&mut WorktreeModal>;
    fn set_worktree_modal(&mut self, modal: WorktreeModal);
    fn clear_overlay(&mut self);
    fn dismiss_scope_overlay(&mut self, changed_room: bool);
    fn set_worktree_notice(&mut self, notice: String);
    fn invalidate_tab_drag(&mut self);
    fn is_active_connected(&self) -> bool;
    fn show_machine_sections(&self) -> bool;
    fn record_focus_control(&mut self);
    fn ensure_selected_attached(&mut self);
    fn prepare_scope_switch(&mut self, key: &RoomKey, window: &mut Window, cx: &mut Context<Self>);
    fn is_pane_dragging(&self) -> bool;
    fn schedule_room_icons(&mut self);
    fn root_focus(&self) -> FocusHandle;
    fn new_worktree_input(&self, cx: &mut Context<Self>) -> Entity<ModalTextInput>;
    fn sync_terminal_interaction(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>);
    fn tab_drag_source(&self, drag: &TabDrag) -> Option<(Vec<(usize, PaneNode)>, usize)>;
    fn set_room_layout(&self, host: &str, room: RoomId, seq: Option<u64>, layout: RoomLayout);
    fn ui_scale(&self) -> UiScale;
    fn render_room_row(
        &self,
        host: &str,
        room: &RoomView,
        indented: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div>;
    fn sidebar_label(&self, id: &'static str, label: &'static str) -> Div;
    fn overlay_panel(
        &self,
        label: &'static str,
        width: f32,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> Div;
    fn add_tab(&mut self);
    fn launch_default(&mut self, location: usize);
}
