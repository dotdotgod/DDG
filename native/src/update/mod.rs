mod apply;
mod controller;
mod host;
mod model;
pub(crate) mod schedule;
#[cfg(test)]
mod tests;
mod view;

pub(crate) use controller::{
    check_updates, close_update_modal, finish_update, hold_update_quit, open_update_modal, start,
};
pub(crate) use host::UpdateHost;
#[cfg(test)]
pub(crate) use model::UpdatePhase;
pub(crate) use model::{
    BlockedCard, UpdateModal, UpdateResult, VersionInfo,
};
pub(crate) use view::{
    UPDATE_BANNER_HEIGHT, local_connection_warning, show_update_banner, update_badge_status, update_banner_view,
    version_info_body,
};

#[derive(Default)]
pub(crate) struct UpdateState {
    pub(crate) controller: model::UpdateController,
    last_local_change: Option<model::Change>,
    schedule: schedule::Schedule,
}
