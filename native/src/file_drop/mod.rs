mod controller;
mod host;
mod model;
mod platform;
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(crate) use controller::on_platform_file_drop;
pub(crate) use controller::{
    advance_file_drop_authority, cancel_pending_file_drop, cancel_stale_file_drop, handle_file_drop,
    pending_file_drop_matches,
    start_platform_file_drops, supersede_file_drops, try_deliver_pending_file_drop,
};
pub(crate) use host::FileDropHost;
pub(crate) use model::PendingFileDropDelivery;
#[cfg(test)]
use model::format_dropped_paths;
pub(crate) use model::{DropAuthority, PendingDropTarget};
#[cfg(test)]
use platform::StagedDropDir;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use platform::test_batch;
pub(crate) use platform::{DropInstallOutcome, PlatformDropEvent, install};

use ddg_agents_proto::host::TabId;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct FileDropState {
    _platform_file_drop_task: Option<gpui::Task<()>>,
    pub(crate) platform_drag_hover_tab: Option<TabId>,
    pub(crate) pending_platform_drops: HashMap<u64, PendingDropTarget>,
    next_file_drop_delivery_id: u64,
    pub(crate) pending_file_drop_delivery: Option<PendingFileDropDelivery>,
    file_drop_delivery_timeout: Option<gpui::Task<()>>,
}
