use super::RecoveryState;
use crate::{
    MachineView,
    host_bridge::{RecoveryCommand, RecoveryConnection},
    ui_scale::UiPrefs,
};
use gpui::{Context, Window};

pub(crate) trait RecoveryHost: Sized + 'static {
    fn recovery_state(&self) -> &RecoveryState;
    fn recovery_state_mut(&mut self) -> &mut RecoveryState;
    fn active_host_id(&self) -> &str;
    fn window_active(&self) -> bool;
    fn viewport_grid(&self) -> (u16, u16);
    fn ui_prefs(&self) -> &UiPrefs;
    fn has_blocking_overlay(&self) -> bool;
    fn has_peek_or_plugin_overlay(&self) -> bool;
    fn machine(&self, id: &str) -> Option<&MachineView>;
    fn focused_tab_id(&self) -> Option<&str>;
    fn recovery_connection(&self, host: &str) -> Option<RecoveryConnection>;
    fn send_recovery(
        &self,
        host: &str,
        connection: &RecoveryConnection,
        command: RecoveryCommand,
    ) -> Option<u64>;
    fn set_recovery_notice(&mut self, notice: Option<String>);
    fn dismiss_link_offer(&mut self, identity: String);
    fn close_window_or_quit(&mut self, quit: bool, window: &mut Window, cx: &mut Context<Self>);
}
