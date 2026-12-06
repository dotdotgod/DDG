mod controller;
mod host;
mod model;
#[cfg(test)]
mod tests;
mod view;

pub(crate) use controller::{
    finish_recovery_close, hold_recovery_close, maybe_auto_link, pause_recovery,
    recovery_connection_changed, recovery_presets, recovery_reply, recovery_review_has_input,
    refresh_recovery_snapshot, try_lazy_resume,
};
pub(crate) use host::RecoveryHost;
pub(crate) use view::{
    recovery_link_offer, recovery_settings, recovery_settings_visible, recovery_view,
    tab_recovery_banner,
};

use gpui::Task;
use model::{HostRecovery, Presentation};
use std::{collections::HashMap, time::Duration};

const COUNTDOWN: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct RecoveryState {
    hosts: HashMap<String, HostRecovery>,
    presentation: Option<Presentation>,
    tick: Option<Task<()>>,
    close: Option<bool>, // true: quit the application; false: close the window
}
