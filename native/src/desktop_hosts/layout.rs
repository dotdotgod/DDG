use crate::{
    Desktop, RoomId, RoomView,
    layout::{LayoutDragState, LayoutHost, TabDrag},
    ui_scale::UiScale,
};
use ddg_agents_proto::host::{RoomLayout, SplitAxis, TabSplitParams};
use gpui::{Context, MouseUpEvent, Window};

impl LayoutHost for Desktop {
    fn layout_state(&self) -> &LayoutDragState {
        &self.layout
    }
    fn layout_state_mut(&mut self) -> &mut LayoutDragState {
        &mut self.layout
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn font_grid(&self) -> (&'static str, f32, f32) {
        self.scale.font_grid
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn peek_tab_id(&self) -> Option<&str> {
        self.peek.as_ref().map(|p| p.tab.id.as_str())
    }
    fn has_blocking_overlay(&self) -> bool {
        self.active_overlay.is_some()
    }
    fn has_plugin_tui(&self) -> bool {
        self.plugins.overlay.is_some()
    }
    fn is_active_connected(&self) -> bool {
        self.is_active_connected()
    }
    fn active_scope_available(&self) -> bool {
        self.active_scope_available()
    }
    fn show_tab_controls(&self) -> bool {
        self.show_tab_controls()
    }
    fn connection_id(&self, host: &str) -> Option<u64> {
        self.connection_id(host)
    }
    fn catalog_seq(&self, host: &str) -> Option<u64> {
        self.machine(host)?.catalog_seq
    }
    fn room(&self) -> Option<&RoomView> {
        self.room()
    }
    fn room_mut(&mut self) -> Option<&mut RoomView> {
        self.room_mut()
    }
    fn layout_room(&self, host: &str, room: &RoomId) -> Option<&RoomView> {
        self.machine(host)?.rooms.iter().find(|r| &r.id == room)
    }
    fn layout_room_mut(&mut self, host: &str, room: &RoomId) -> Option<&mut RoomView> {
        self.machine_mut(host)?
            .rooms
            .iter_mut()
            .find(|r| &r.id == room)
    }
    fn cancel_terminal_mouse(&mut self) {
        self.cancel_terminal_mouse();
    }
    fn terminal_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal_mouse_up(event, window, cx);
    }
    fn observe_layout_change(&mut self) {
        self.observe_plugin_view();
    }
    fn start_scoped_tab_in_split(&mut self, params: TabSplitParams) {
        self.start_scoped_tab(crate::worktrees::WorktreeCommand::Split(params));
    }
    fn split_tab(&self, host: &str, id: String, axis: SplitAxis, cols: u16, rows: u16) {
        self.bridge.split_tab(host, id, axis, cols, rows);
    }
    fn set_room_layout(&self, host: &str, room: RoomId, seq: Option<u64>, layout: RoomLayout) {
        self.bridge.set_room_layout(host, room, seq, layout);
    }
    fn insert_tab_group(&mut self, drag: &TabDrag, before: usize) -> bool {
        self.insert_tab_group(drag, before)
    }
}
