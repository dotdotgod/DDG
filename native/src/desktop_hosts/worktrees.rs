use crate::{
    ActiveOverlay, Desktop, MachineView, RoomKey, RoomView,
    layout::TabDrag,
    modal_input::ModalTextInput,
    ui_scale::UiScale,
    worktrees::{
        WorktreeCommand, WorktreeConnection, WorktreeHost, WorktreeModal, WorktreeState,
        WorktreeTicket,
    },
};
use ddg_agents_proto::host::{PaneNode, RoomId, RoomLayout};
use gpui::{AnyElement, AppContext, Context, Div, Entity, FocusHandle, Stateful, Window};

impl WorktreeHost for Desktop {
    fn worktree_state(&self) -> &WorktreeState {
        &self.worktrees
    }
    fn worktree_state_mut(&mut self) -> &mut WorktreeState {
        &mut self.worktrees
    }
    fn machine(&self, host: &str) -> Option<&MachineView> {
        self.machine(host)
    }
    fn machines(&self) -> &[MachineView] {
        &self.machines
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn room(&self) -> Option<&RoomView> {
        self.room()
    }
    fn room_mut(&mut self) -> Option<&mut RoomView> {
        self.room_mut()
    }
    fn worktree_connection(&self, host: &str) -> Option<WorktreeConnection> {
        self.bridge.worktree_connection(host)
    }
    fn request_worktree(&self, ticket: WorktreeTicket, command: WorktreeCommand) {
        self.bridge.request_worktree(ticket, command);
    }
    fn has_overlay(&self) -> bool {
        self.active_overlay.is_some()
    }
    fn has_peek(&self) -> bool {
        self.peek.is_some()
    }
    fn worktree_modal(&self) -> Option<&WorktreeModal> {
        match &self.active_overlay {
            Some(ActiveOverlay::Worktree(modal)) => Some(modal),
            _ => None,
        }
    }
    fn worktree_modal_mut(&mut self) -> Option<&mut WorktreeModal> {
        match &mut self.active_overlay {
            Some(ActiveOverlay::Worktree(modal)) => Some(modal),
            _ => None,
        }
    }
    fn set_worktree_modal(&mut self, modal: WorktreeModal) {
        self.active_overlay = Some(ActiveOverlay::Worktree(Box::new(modal)));
    }
    fn clear_overlay(&mut self) {
        self.active_overlay = None;
    }
    fn dismiss_scope_overlay(&mut self, changed_room: bool) {
        if matches!(
            self.active_overlay,
            Some(ActiveOverlay::TabAddMenu(_) | ActiveOverlay::AgentLauncher(_))
        ) || changed_room && matches!(self.active_overlay, Some(ActiveOverlay::Worktree(_)))
        {
            self.active_overlay = None;
        }
    }
    fn set_worktree_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
    fn invalidate_tab_drag(&mut self) {
        self.invalidate_tab_drag();
    }
    fn is_active_connected(&self) -> bool {
        self.is_active_connected()
    }
    fn show_machine_sections(&self) -> bool {
        self.show_machine_sections()
    }
    fn record_focus_control(&mut self) {
        self.record_focus_control();
    }
    fn ensure_selected_attached(&mut self) {
        self.ensure_selected_attached();
    }
    fn prepare_scope_switch(&mut self, key: &RoomKey, window: &mut Window, cx: &mut Context<Self>) {
        self.close_find(window);
        self.active_host_id.clone_from(&key.host_id);
        self.close_peek(false);
        self.active_room_id = Some(key.room_id.clone());
        self.dismiss_rename(true, cx);
        self.active_overlay = None;
    }
    fn is_pane_dragging(&self) -> bool {
        self.layout.pane_drag.is_some()
    }
    fn schedule_room_icons(&mut self) {
        self.schedule_room_icons();
    }
    fn root_focus(&self) -> FocusHandle {
        self.focus.clone()
    }
    fn new_worktree_input(&self, cx: &mut Context<Self>) -> Entity<ModalTextInput> {
        let app = cx.weak_entity();
        cx.new(|_| ModalTextInput::worktree_field(app))
    }
    fn sync_terminal_interaction(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.sync_terminal_interaction(window, cx);
    }
    fn tab_drag_source(&self, drag: &TabDrag) -> Option<(Vec<(usize, PaneNode)>, usize)> {
        self.tab_drag_source(drag)
    }
    fn set_room_layout(&self, host: &str, room: RoomId, seq: Option<u64>, layout: RoomLayout) {
        self.bridge.set_room_layout(host, room, seq, layout);
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn render_room_row(
        &self,
        host: &str,
        room: &RoomView,
        indented: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.render_room_row(host, room, indented, compact, cx)
    }
    fn sidebar_label(&self, id: &'static str, label: &'static str) -> Div {
        self.sidebar_label(id, label)
    }
    fn overlay_panel(
        &self,
        label: &'static str,
        width: f32,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> Div {
        self.overlay_panel(label, width, content, cx)
    }
    fn add_tab(&mut self) {
        self.add_tab();
    }
    fn launch_default(&mut self, location: usize) {
        self.launch_default(location);
    }
}
