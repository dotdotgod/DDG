mod controller;
mod host;
mod model;
#[cfg(test)]
mod tests;
mod view;

pub(crate) use controller::PluginPalette;
pub(crate) use controller::{
    claim_plugin_focus, close_plugin_palette, detach_plugin_peek, hold_empty_view_for_plugin, load,
    observe_plugin_view, open_plugin_palette, palette_chord, plugin_event,
    plugin_overlay_connection, plugin_overlay_key, plugin_palette_key, plugin_shortcut,
    plugin_terminal_input_allowed, reset_plugin_settings, resolve_plugin_tab,
    restore_pending_plugin_focus,
};
#[cfg(test)]
pub(crate) use controller::{
    dispatch_plugin_action, plugin_actions, plugin_context, promote_plugin_overlay,
};
pub(crate) use host::PluginOverlayHost;
#[cfg(test)]
pub(crate) use model::{ActionRow, ActionTarget, ViewTarget};
pub(crate) use model::{PluginCall, PluginOverlayState, PluginReply};
pub(crate) use view::{
    plugin_badge_slot, plugin_overlay_banner, plugin_palette_view, plugin_settings_view,
};
