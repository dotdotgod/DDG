use crate::plugin_overlay::{PluginOverlayHost, PluginOverlayState, PluginPalette};
use crate::{
    MachineView, PeekState, RoomKey, RoomView, host_bridge::HostBridge, ui_scale::UiScale,
};
use ddg_agents_proto::host::RoomId;
use gpui::{AnyElement, Context, Div, FocusHandle, Window};

use crate::{ActiveOverlay, Desktop, SettingsTab};

impl PluginOverlayHost for Desktop {
    fn plugin_state(&self) -> &PluginOverlayState {
        &self.plugins
    }
    fn plugin_state_mut(&mut self) -> &mut PluginOverlayState {
        &mut self.plugins
    }
    fn bridge(&self) -> &HostBridge {
        &self.bridge
    }
    fn active_palette(&self) -> Option<&PluginPalette<Self>> {
        if let Some(ActiveOverlay::PluginCommandPalette(p)) = &self.active_overlay {
            Some(p)
        } else {
            None
        }
    }
    fn active_palette_mut(&mut self) -> Option<&mut PluginPalette<Self>> {
        if let Some(ActiveOverlay::PluginCommandPalette(p)) = &mut self.active_overlay {
            Some(p)
        } else {
            None
        }
    }
    fn set_palette(&mut self, palette: PluginPalette<Self>) {
        self.active_overlay = Some(ActiveOverlay::PluginCommandPalette(palette));
    }
    fn take_palette(&mut self) -> Option<PluginPalette<Self>> {
        if let Some(ActiveOverlay::PluginCommandPalette(p)) = self.active_overlay.take() {
            Some(p)
        } else {
            None
        }
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn active_room_id(&self) -> Option<&RoomId> {
        self.active_room_id.as_ref()
    }
    fn room(&self) -> Option<&RoomView> {
        self.room()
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
    fn close_peek(&mut self, promoted: bool) {
        self.close_peek(promoted);
    }
    fn machine(&self, host: &str) -> Option<&MachineView> {
        self.machine(host)
    }
    fn machines(&self) -> &[MachineView] {
        &self.machines
    }
    fn viewport_grid(&self) -> (u16, u16) {
        self.layout.viewport_grid
    }
    fn ui_scale(&self) -> UiScale {
        self.scale.current
    }
    fn root_focus(&self) -> FocusHandle {
        self.focus.clone()
    }
    fn is_active_connected(&self) -> bool {
        self.is_active_connected()
    }
    fn connection_id(&self, host: &str) -> Option<u64> {
        self.connection_id(host)
    }
    fn has_overlay(&self) -> bool {
        self.active_overlay.is_some()
    }
    fn has_find(&self) -> bool {
        self.find.is_some()
    }
    fn has_paste(&self) -> bool {
        self.pending_paste.is_some()
    }
    fn is_pane_dragging(&self) -> bool {
        self.layout.pane_drag.is_some()
    }
    fn terminal_has_marked_text(&self, cx: &Context<Self>) -> bool {
        self.terminal_input
            .as_ref()
            .is_some_and(|input| !input.read(cx).marked.is_empty())
    }
    fn has_terminal_input_target(&self, window: &Window) -> bool {
        self.input_target(window).is_some()
    }
    fn remember_plugin_key(&mut self, key: String) {
        self.input_owner_repeat.insert(key);
    }
    fn set_plugin_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
    fn ensure_selected_attached(&mut self) {
        self.ensure_selected_attached();
    }
    fn record_focus_control(&mut self) {
        self.record_focus_control();
    }
    fn advance_focus_control(&mut self) {
        self.advance_focus_control();
    }
    fn select_room_and_tab(&mut self, key: &RoomKey, tab: &str) -> bool {
        self.select_room_and_tab(key, tab)
    }
    fn plugin_settings_active(&self) -> bool {
        self.settings_modal()
            .is_some_and(|m| m.tab == SettingsTab::Plugins)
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
}
