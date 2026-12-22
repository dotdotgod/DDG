use crate::focus::{FocusControlState, FocusHost, FocusTargetKind};
use crate::{
    MachineView, PeekState, RoomView, TabView, host_bridge::HostBridge, layout::PaneRect,
    ui_scale::UiScale,
};
use gpui::{FocusHandle, Window};

use crate::Desktop;

impl FocusHost for Desktop {
    fn focus_state(&self) -> &FocusControlState {
        &self.focus_ctl
    }
    fn focus_state_mut(&mut self) -> &mut FocusControlState {
        &mut self.focus_ctl
    }
    fn bridge(&self) -> &HostBridge {
        &self.bridge
    }
    fn root_focus(&self) -> FocusHandle {
        self.focus.clone()
    }
    fn focus_kind(&self) -> FocusTargetKind {
        if self.plugins.overlay.is_some() {
            FocusTargetKind::PluginOverlay
        } else if self.peek.is_some() {
            FocusTargetKind::BackgroundPeek
        } else {
            FocusTargetKind::Normal
        }
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn active_terminal_target(&self) -> Option<(&str, &TabView)> {
        self.active_terminal_target()
    }
    fn find_tab_mut(&mut self, host: &str, tab: &str) -> Option<&mut TabView> {
        self.find_tab_mut(host, tab)
    }
    fn machine(&self, host: &str) -> Option<&MachineView> {
        self.machine(host)
    }
    fn connection_id(&self, host: &str) -> Option<u64> {
        self.connection_id(host)
    }
    fn room(&self) -> Option<&RoomView> {
        self.room()
    }
    fn room_mut(&mut self) -> Option<&mut RoomView> {
        self.room_mut()
    }
    fn peek(&self) -> Option<&PeekState> {
        self.peek.as_ref()
    }
    fn peek_mut(&mut self) -> Option<&mut PeekState> {
        self.peek.as_mut()
    }
    fn take_peek(&mut self) -> Option<PeekState> {
        self.peek.take()
    }
    fn set_peek(&mut self, peek: PeekState) {
        self.peek = Some(peek);
    }
    fn has_plugin_overlay(&self) -> bool {
        self.plugins.overlay.is_some()
    }
    fn plugin_releasing(&self, host: &str, tab: &str) -> bool {
        self.plugins
            .releasing
            .contains_key(&(host.to_owned(), tab.to_owned()))
    }
    fn claim_plugin_focus(&mut self, host: &str, tab: &str) -> Option<u64> {
        self.claim_plugin_focus(host, tab)
    }
    fn detach_plugin_peek(&mut self, peek: PeekState) {
        self.detach_plugin_peek(peek);
    }
    fn observe_plugin_view(&mut self) {
        self.observe_plugin_view();
    }
    fn focus_intent_blocked(&self) -> bool {
        self.active_overlay.is_some()
            || self.recovery_review_has_input()
            || self.find.is_some()
            || self.pending_paste.is_some()
            || self.layout.pane_drag.is_some()
            || self.layout.sidebar_drag.is_some()
            || self.layout.sidebar_split_drag.is_some()
    }
    fn has_pending_paste(&self) -> bool {
        self.pending_paste.is_some()
    }
    fn terminal_has_keyboard(&self) -> bool {
        self.terminal_has_keyboard()
    }
    fn is_active_connected(&self) -> bool {
        self.is_active_connected()
    }
    fn mark_active_seen(&mut self) {
        self.mark_active_seen();
    }
    fn cancel_attachment(&mut self) {
        self.cancel_attachment_on_focus_change();
    }
    fn cancel_stale_file_drop(&mut self) {
        self.cancel_stale_file_drop();
    }
    fn cancel_pending_file_drop(&mut self) {
        self.cancel_pending_file_drop(None);
    }
    fn invalidate_tab_drag(&mut self) {
        self.invalidate_tab_drag();
    }
    fn invalidate_find_if_stale(&mut self, window: &mut Window) {
        self.invalidate_find_if_stale(window);
    }
    fn focus_terminal_or_find(&self, window: &mut Window) {
        if let Some(find) = &self.find {
            find.focus.focus(window);
        } else {
            self.focus.focus(window);
        }
    }
    fn font_grid(&self) -> (&'static str, f32, f32) {
        self.scale.font_grid
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn panes_for_focus(&self) -> Vec<(String, PaneRect)> {
        self.pane_geometry().0
    }
    fn viewport_grid(&self) -> (u16, u16) {
        self.layout.viewport_grid
    }
    fn measure_peek_viewport(&mut self, host: &str, window: &Window) -> ((u16, u16), bool) {
        (
            self.layout.canvas,
            self.layout.viewport_grid,
            self.layout.viewport_measured,
        ) = self.viewport_layout(
            window.viewport_size(),
            Some(host),
            self.show_update_banner(),
        );
        (self.layout.viewport_grid, self.layout.viewport_measured)
    }
    fn note_pane_attach(&mut self, _host: &str, _room: &str, _tab: &str) {
        #[cfg(test)]
        self.test_tab_requests.push(crate::TestTabRequest::Attach(
            _host.into(),
            _room.into(),
            _tab.into(),
        ));
    }
}
