use super::{NotificationState, NotificationTarget};
use crate::ui_scale::{NotificationPrefs, UiPrefs, UiScale};
use ddg_agents_proto::host::TabActivity;
use gpui::{Context, Window};
use std::path::Path;

pub(crate) struct NotificationTabInfo {
    pub identity: String,
    pub room: String,
    pub host_label: String,
    pub room_label: Option<String>,
    pub profile_label: Option<String>,
    pub alias: Option<String>,
    pub background: bool,
    pub closing: bool,
    pub run_generation: u64,
    pub has_agent_profile: bool,
    pub runtime_agent: Option<&'static str>,
    pub legacy_activity: bool,
}

pub(crate) trait NotificationHost: Sized + 'static {
    fn notification_state(&self) -> &NotificationState;
    fn notification_state_mut(&mut self) -> &mut NotificationState;
    fn notification_prefs(&self) -> NotificationPrefs;
    fn notification_prefs_path(&self) -> Option<&Path>;
    fn apply_notification_prefs(&mut self, prefs: UiPrefs);
    fn notification_notice(&self) -> Option<&str>;
    fn set_notification_notice(&mut self, notice: Option<String>);
    fn ui_scale(&self) -> UiScale;
    fn notification_top(&self) -> f32;
    fn window_active(&self) -> bool;
    fn is_tab_visible_and_active(&self, host: &str, tab: &str) -> bool;
    fn resolve_notification_tab(&self, host: &str, tab: &str, activity: Option<&TabActivity>) -> Option<NotificationTabInfo>;
    fn open_notification_destination(
        &mut self,
        target: &NotificationTarget,
        room: String,
        background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
}
