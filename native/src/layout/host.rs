use super::{LayoutDragState, TabDrag};
use crate::{RoomId, RoomView, ui_scale::UiScale};
use ddg_agents_proto::host::{RoomLayout, SplitAxis, TabSplitParams};
use gpui::{Context, MouseUpEvent, Window};

pub(crate) trait LayoutHost: Sized + 'static {
    fn layout_state(&self) -> &LayoutDragState;
    fn layout_state_mut(&mut self) -> &mut LayoutDragState;
    fn ui_scale(&self) -> UiScale;
    fn font_grid(&self) -> (&'static str, f32, f32);
    fn active_host_id(&self) -> &str;
    fn has_peek(&self) -> bool {
        self.peek_tab_id().is_some()
    }
    fn peek_tab_id(&self) -> Option<&str>;
    fn has_blocking_overlay(&self) -> bool;
    fn has_plugin_tui(&self) -> bool;
    fn is_active_connected(&self) -> bool;
    fn active_scope_available(&self) -> bool;
    fn show_tab_controls(&self) -> bool;
    fn connection_id(&self, host: &str) -> Option<u64>;
    fn catalog_seq(&self, host: &str) -> Option<u64>;
    fn room(&self) -> Option<&RoomView>;
    fn room_mut(&mut self) -> Option<&mut RoomView>;
    fn layout_room(&self, host: &str, room: &RoomId) -> Option<&RoomView>;
    fn layout_room_mut(&mut self, host: &str, room: &RoomId) -> Option<&mut RoomView>;
    fn cancel_terminal_mouse(&mut self);
    fn terminal_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
    fn observe_layout_change(&mut self);
    fn start_scoped_tab_in_split(&mut self, params: TabSplitParams);
    fn split_tab(&self, host: &str, id: String, axis: SplitAxis, cols: u16, rows: u16);
    fn set_room_layout(&self, host: &str, room: RoomId, seq: Option<u64>, layout: RoomLayout);
    fn insert_tab_group(&mut self, drag: &TabDrag, before: usize) -> bool;
}
