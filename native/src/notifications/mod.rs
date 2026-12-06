mod controller;
mod host;
mod model;
mod platform;
#[cfg(test)]
mod tests;
mod view;

#[cfg(test)]
pub(crate) use controller::on_platform_notification;
pub(crate) use controller::{
    deliver_live_notification, refresh_os_permission, start_platform_notifications,
};
pub(crate) use host::{NotificationHost, NotificationTabInfo};
use model::{
    InAppNotifications, NotificationEffect, NotificationTab, NotificationTracker,
    route_notification, toast_duration,
};
pub(crate) use model::{NotificationTarget, catalog_is_newer, status_label};
use platform::{AlertSoundSink, OsNotificationSink, PlatformAlertSound, PlatformNotifications};
pub(crate) use platform::{OsPermissionState, PlatformEvent};
pub(crate) use view::{notification_toasts, settings_notification_body};

pub(crate) struct NotificationState {
    pub(crate) os_notification_sink: Box<dyn OsNotificationSink>,
    pub(crate) alert_sound_sink: Box<dyn AlertSoundSink>,
    pub(crate) os_permission_state: OsPermissionState,
    pub(crate) os_permission_in_flight: bool,
    pub(crate) os_permission_requested: bool,
    pub(crate) request_on_permission_refresh: bool,
    pub(crate) _platform_notification_task: Option<gpui::Task<()>>,
    pub(crate) notification_tracker: NotificationTracker,
    pub(crate) in_app_notifications: InAppNotifications,
}
impl Default for NotificationState {
    fn default() -> Self {
        Self {
            os_notification_sink: Box::<PlatformNotifications>::default(),
            alert_sound_sink: Box::new(PlatformAlertSound),
            os_permission_state: OsPermissionState::default(),
            os_permission_in_flight: false,
            os_permission_requested: false,
            request_on_permission_refresh: false,
            _platform_notification_task: None,
            notification_tracker: NotificationTracker::default(),
            in_app_notifications: InAppNotifications::default(),
        }
    }
}
