use super::{FocusControlState, FocusTargetKind};
use crate::{
    MachineView, PeekState, RoomView, TabView, host_bridge::HostBridge, layout::PaneRect,
    ui_scale::UiScale,
};
use gpui::{FocusHandle, Window};

pub(crate) trait FocusHost: Sized + 'static {
    fn focus_state(&self) -> &FocusControlState;
    fn focus_state_mut(&mut self) -> &mut FocusControlState;
    fn bridge(&self) -> &HostBridge;
    fn root_focus(&self) -> FocusHandle;
    fn focus_kind(&self) -> FocusTargetKind;
    fn active_host_id(&self) -> &str;
    fn active_terminal_target(&self) -> Option<(&str, &TabView)>;
    fn find_tab_mut(&mut self, host: &str, tab: &str) -> Option<&mut TabView>;
    fn machine(&self, host: &str) -> Option<&MachineView>;
    fn connection_id(&self, host: &str) -> Option<u64>;
    fn room(&self) -> Option<&RoomView>;
    fn room_mut(&mut self) -> Option<&mut RoomView>;
    fn peek(&self) -> Option<&PeekState>;
    fn peek_mut(&mut self) -> Option<&mut PeekState>;
    fn take_peek(&mut self) -> Option<PeekState>;
    fn set_peek(&mut self, peek: PeekState);
    fn has_plugin_overlay(&self) -> bool;
    fn plugin_releasing(&self, host: &str, tab: &str) -> bool;
    fn claim_plugin_focus(&mut self, host: &str, tab: &str) -> Option<u64>;
    fn detach_plugin_peek(&mut self, peek: PeekState);
    fn observe_plugin_view(&mut self);
    fn focus_intent_blocked(&self) -> bool;
    fn has_pending_paste(&self) -> bool;
    fn terminal_has_keyboard(&self) -> bool;
    fn is_active_connected(&self) -> bool;
    fn mark_active_seen(&mut self);
    fn cancel_attachment(&mut self);
    fn cancel_stale_file_drop(&mut self);
    fn cancel_pending_file_drop(&mut self);
    fn invalidate_tab_drag(&mut self);
    fn invalidate_find_if_stale(&mut self, window: &mut Window);
    fn focus_terminal_or_find(&self, window: &mut Window);
    fn font_grid(&self) -> (&'static str, f32, f32);
    fn ui_scale(&self) -> UiScale;
    fn panes_for_focus(&self) -> Vec<(String, PaneRect)>;
    fn viewport_grid(&self) -> (u16, u16);
    fn measure_peek_viewport(&mut self, host: &str, window: &Window) -> ((u16, u16), bool);
    fn note_pane_attach(&mut self, host: &str, room: &str, tab: &str);
}
