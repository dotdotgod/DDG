mod controller;
mod host;
mod model;
#[cfg(test)]
mod tests;
pub(crate) use controller::{
    advance_focus_control, close_peek, dismiss_background_peek, ensure_selected_attached,
    focus_pane, is_releasing, open_background_peek, record_focus_control, terminal_channel_allowed,
};
pub(crate) use host::FocusHost;
#[cfg(test)]
pub(crate) use model::peek_release_allowed;
pub(crate) use model::{FocusControlState, FocusTargetKind, ScopedClaim, TabControl};
