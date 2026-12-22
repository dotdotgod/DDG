use crate::{
    Desktop, MachineView, RoomView,
    host_bridge::{RecoveryCommand, RecoveryConnection},
    recovery::{RecoveryHost, RecoveryState},
    ui_scale::UiPrefs,
};
use gpui::{Context, Window};

impl RecoveryHost for Desktop {
    fn recovery_state(&self) -> &RecoveryState {
        &self.recovery
    }
    fn recovery_state_mut(&mut self) -> &mut RecoveryState {
        &mut self.recovery
    }
    fn active_host_id(&self) -> &str {
        &self.active_host_id
    }
    fn window_active(&self) -> bool {
        self.focus_ctl.window_active
    }
    fn viewport_grid(&self) -> (u16, u16) {
        self.layout.viewport_grid
    }
    fn ui_prefs(&self) -> &UiPrefs {
        &self.scale.ui_prefs
    }
    fn has_blocking_overlay(&self) -> bool {
        self.active_overlay.is_some()
    }
    fn has_peek_or_plugin_overlay(&self) -> bool {
        self.peek.is_some() || self.plugins.overlay.is_some()
    }
    fn machine(&self, id: &str) -> Option<&MachineView> {
        self.machine(id)
    }
    fn focused_tab_id(&self) -> Option<&str> {
        self.room().and_then(RoomView::focused_tab_id)
    }
    fn recovery_connection(&self, host: &str) -> Option<RecoveryConnection> {
        self.bridge.recovery_connection(host)
    }
    fn send_recovery(
        &self,
        host: &str,
        connection: &RecoveryConnection,
        command: RecoveryCommand,
    ) -> Option<u64> {
        self.bridge.recovery(host, connection, command)
    }
    fn set_recovery_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }
    fn dismiss_link_offer(&mut self, identity: String) {
        self.scale.ui_prefs.dismissed_link_offers.insert(identity);
        self.save_ui_prefs();
    }
    fn close_window_or_quit(&mut self, quit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if quit {
            if self.hold_update_quit() || crate::update::schedule::apply_on_quit(self) {
                cx.notify();
            } else {
                cx.quit();
            }
        } else {
            window.remove_window();
        }
    }
}
