macro_rules! fixed_px {
    ($scale:expr, $length:expr) => {{
        const PIXELS: [f32; $crate::ui_scale::ZOOM_LEVELS] =
            $crate::ui_scale::zoom_table($length, true, 1.0);
        $scale.lookup(&PIXELS)
    }};
}

mod controller;
mod host;
mod model;
mod prefs;
#[cfg(test)]
mod tests;

pub(crate) use controller::{
    apply_ui_prefs, apply_ui_scale, apply_zoom_action, font_grid, save_ui_prefs, zoom_action,
};
pub(crate) use host::UiScaleHost;
pub(crate) use model::ZOOM_INDICATOR_DURATION;
pub(crate) use model::{
    BASE_REM_PX, BASE_TERM_FONT_PX, NotificationPrefs, UiPrefs, UiScale, ZOOM_LEVELS, ZoomAction,
    zoom_table,
};
pub(crate) use prefs::UI_PREFS_LOCK_TIMEOUT;

use gpui::Task;
use std::{path::PathBuf, time::Instant};

pub(crate) struct UiScaleState {
    pub(crate) current: UiScale,
    pub(crate) pending_ui_scale: Option<UiScale>,
    pub(crate) ui_prefs: UiPrefs,
    pub(crate) ui_prefs_path: Option<PathBuf>,
    pub(crate) zoom_indicator: Option<(u16, Instant)>,
    zoom_expiry: Option<Task<()>>,
    pub(crate) font_grid: (&'static str, f32, f32),
}

impl UiScaleState {
    pub(crate) fn new(
        current: UiScale,
        ui_prefs: UiPrefs,
        ui_prefs_path: Option<PathBuf>,
        font_grid: (&'static str, f32, f32),
    ) -> Self {
        Self {
            current,
            ui_prefs,
            ui_prefs_path,
            font_grid,
            pending_ui_scale: None,
            zoom_indicator: None,
            zoom_expiry: None,
        }
    }
}
