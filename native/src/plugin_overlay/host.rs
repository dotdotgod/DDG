use super::{PluginOverlayState, PluginPalette};
use crate::{
    MachineView, PeekState, RoomKey, RoomView, host_bridge::HostBridge, ui_scale::UiScale,
};
use ddg_agents_proto::host::RoomId;
use gpui::{AnyElement, Context, Div, FocusHandle, Window};

pub(crate) trait PluginOverlayHost: Sized + 'static {
    fn plugin_state(&self) -> &PluginOverlayState;
    fn plugin_state_mut(&mut self) -> &mut PluginOverlayState;
    fn bridge(&self) -> &HostBridge;
    fn active_palette(&self) -> Option<&PluginPalette<Self>>;
    fn active_palette_mut(&mut self) -> Option<&mut PluginPalette<Self>>;
    fn set_palette(&mut self, palette: PluginPalette<Self>);
    fn take_palette(&mut self) -> Option<PluginPalette<Self>>;
    fn active_host_id(&self) -> &str;
    fn active_room_id(&self) -> Option<&RoomId>;
    fn room(&self) -> Option<&RoomView>;
    fn peek(&self) -> Option<&PeekState>;
    fn peek_mut(&mut self) -> Option<&mut PeekState>;
    fn take_peek(&mut self) -> Option<PeekState>;
    fn set_peek(&mut self, peek: PeekState);
    fn close_peek(&mut self, promoted: bool);
    fn machine(&self, host: &str) -> Option<&MachineView>;
    fn machines(&self) -> &[MachineView];
    fn viewport_grid(&self) -> (u16, u16);
    fn ui_scale(&self) -> UiScale;
    fn root_focus(&self) -> FocusHandle;
    fn is_active_connected(&self) -> bool;
    fn connection_id(&self, host: &str) -> Option<u64>;
    fn has_overlay(&self) -> bool;
    fn has_find(&self) -> bool;
    fn has_paste(&self) -> bool;
    fn is_pane_dragging(&self) -> bool;
    fn terminal_has_marked_text(&self, cx: &Context<Self>) -> bool;
    fn has_terminal_input_target(&self, window: &Window) -> bool;
    fn remember_plugin_key(&mut self, key: String);
    fn set_plugin_notice(&mut self, notice: String);
    fn ensure_selected_attached(&mut self);
    fn record_focus_control(&mut self);
    fn advance_focus_control(&mut self);
    fn select_room_and_tab(&mut self, key: &RoomKey, tab: &str) -> bool;
    fn plugin_settings_active(&self) -> bool;
    fn overlay_panel(
        &self,
        label: &'static str,
        width: f32,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> Div;
}
