use gpui::private::serde;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use super::UiScaleState;

pub const UI_SCALE_MIN: u16 = 50;
pub const UI_SCALE_MAX: u16 = 200;
pub const UI_SCALE_STEP: u16 = 10;
pub const UI_SCALE_DEFAULT: u16 = 100;
pub const BASE_REM_PX: f32 = 14.0;
pub const BASE_TERM_FONT_PX: f32 = 12.0;
pub const UI_PREFS_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiScale(u16);

impl Default for UiScale {
    fn default() -> Self {
        Self(UI_SCALE_DEFAULT)
    }
}

// Each fixed design length becomes a read-only pixel table at compile time.

pub const ZOOM_LEVELS: usize = ((UI_SCALE_MAX - UI_SCALE_MIN) / UI_SCALE_STEP + 1) as usize;
pub const fn zoom_table(base: f32, snap: bool, minimum: f32) -> [f32; ZOOM_LEVELS] {
    let mut values = [0.; ZOOM_LEVELS];
    let mut i = 0;
    while i < ZOOM_LEVELS {
        let percent = UI_SCALE_MIN + i as u16 * UI_SCALE_STEP;
        let value = base * (1.1 * (percent as f32 / 100.));
        values[i] = (if snap { value.round() } else { value }).max(minimum);
        i += 1;
    }
    values
}

impl UiScale {
    pub fn lookup(self, values: &[f32; ZOOM_LEVELS]) -> f32 {
        values[((self.0 - UI_SCALE_MIN) / UI_SCALE_STEP) as usize]
    }
    pub fn from_percent(percent: u16) -> Self {
        let percent = percent.clamp(UI_SCALE_MIN, UI_SCALE_MAX);
        Self((percent + UI_SCALE_STEP / 2) / UI_SCALE_STEP * UI_SCALE_STEP)
    }

    pub fn percent(self) -> u16 {
        self.0
    }

    pub fn factor(self) -> f32 {
        self.lookup(&const { zoom_table(1., false, 0.) })
    }

    pub fn px(self, base: f32) -> f32 {
        // Shared lookup for fixed sizes, including panel widths and tree indentation.
        macro_rules! lengths {
            ($($n:literal),+) => { match base {
                $($n => fixed_px!(self, $n),)+
                // Arbitrary widths from dragging the sidebar have no fixed table.
                _ => (base * self.factor()).round().max(1.0),
            } };
        }
        lengths!(
            1., 1.5, 2., 3., 3.5, 4.5, 5., 6., 7., 7.5, 9., 10., 10.5, 11., 12., 13., 14., 15.,
            17., 19., 20., 27., 28., 49., 95., 111., 136., 157., 170., 190., 204., 234., 306.,
            357., 391., 408., 429., 442., 544.
        )
    }

    pub fn rem_px(self) -> f32 {
        self.lookup(&const { zoom_table(BASE_REM_PX, false, 0.) })
    }

    pub fn term_font_px(self) -> f32 {
        self.lookup(&const { zoom_table(BASE_TERM_FONT_PX, false, 7.) })
    }

    pub fn zoom_in(&mut self) -> bool {
        self.set(Self::from_percent(self.0 + UI_SCALE_STEP))
    }

    pub fn zoom_out(&mut self) -> bool {
        self.set(Self::from_percent(self.0 - UI_SCALE_STEP))
    }

    pub fn reset(&mut self) -> bool {
        self.set(Self::default())
    }

    fn set(&mut self, scale: Self) -> bool {
        std::mem::replace(self, scale) != scale
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "serde", default)]
pub struct NotificationPrefs {
    pub background_os: bool,
    pub foreground_in_app: bool,
    pub sound_enabled: bool,
}

impl Default for NotificationPrefs {
    fn default() -> Self {
        Self {
            background_os: true,
            foreground_in_app: true,
            sound_enabled: true,
        }
    }
}

fn deserialize_notification_prefs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<NotificationPrefs, D::Error> {
    // Require a JSON object; Serde's derived struct reader also accepts sequences.
    let fields = serde_json::Map::deserialize(deserializer)?;
    serde_json::from_value(serde_json::Value::Object(fields)).map_err(serde::de::Error::custom)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(crate = "serde")]
pub struct UiPrefs {
    pub schema_version: u32,
    pub ui_scale_pct: u16,
    #[serde(default)]
    pub pinned_agents: Vec<String>,
    #[serde(default)]
    pub collapsed_sections: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seeded_preset_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dismissed_link_offers: BTreeSet<String>,
    #[serde(default, deserialize_with = "deserialize_notification_prefs")]
    pub notifications: NotificationPrefs,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self::from(UiScale::default())
    }
}

impl From<UiScale> for UiPrefs {
    fn from(scale: UiScale) -> Self {
        Self {
            schema_version: UI_PREFS_SCHEMA_VERSION,
            ui_scale_pct: scale.percent(),
            pinned_agents: Vec::new(),
            collapsed_sections: BTreeSet::new(),
            seeded_preset_ids: BTreeSet::new(),
            dismissed_link_offers: BTreeSet::new(),
            notifications: NotificationPrefs::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZoomAction {
    In,
    Out,
    Reset,
}

pub(crate) const ZOOM_INDICATOR_DURATION: Duration = Duration::from_millis(1500);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScaleEffect {
    RefreshIndicator,
    RebuildFontGrid(UiScale),
    PersistZoom,
    NotifyZoom,
}

impl UiScaleState {
    pub(crate) fn zoom_badge_pct(&self) -> Option<u16> {
        let pct = self.current.percent();
        self.zoom_indicator
            .map(|(pct, _)| pct)
            .or((pct != UI_SCALE_DEFAULT).then_some(pct))
    }

    pub(super) fn apply_scale(&mut self, scale: UiScale, now: Instant) -> Vec<ScaleEffect> {
        self.zoom_indicator = Some((scale.percent(), now + ZOOM_INDICATOR_DURATION));
        let mut effects = vec![ScaleEffect::RefreshIndicator];
        if self.current != scale {
            self.current = scale;
            effects.push(ScaleEffect::RebuildFontGrid(scale));
        }
        effects
    }

    pub(super) fn apply_zoom(&mut self, action: ZoomAction, now: Instant) -> Vec<ScaleEffect> {
        let mut scale = self.current;
        let changed = match action {
            ZoomAction::In => scale.zoom_in(),
            ZoomAction::Out => scale.zoom_out(),
            ZoomAction::Reset => scale.reset(),
        };
        let mut effects = self.apply_scale(scale, now);
        if changed {
            self.pending_ui_scale = None;
            self.ui_prefs.ui_scale_pct = scale.percent();
            effects.push(ScaleEffect::PersistZoom);
        }
        effects.push(ScaleEffect::NotifyZoom);
        effects
    }

    // Returns (preferences changed, pinned-agent cache invalidated).
    pub(super) fn apply_prefs(&mut self, prefs: UiPrefs) -> (bool, bool) {
        let scale = UiScale::from_percent(prefs.ui_scale_pct);
        self.pending_ui_scale = (scale != self.current).then_some(scale);
        let pins_changed = self.ui_prefs.pinned_agents != prefs.pinned_agents;
        let changed = self.ui_prefs != prefs || self.pending_ui_scale.is_some();
        self.ui_prefs = prefs;
        (changed, pins_changed)
    }
}
