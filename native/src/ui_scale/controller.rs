use gpui::{Context, Modifiers, Pixels, Size, Window, font, px};
use std::time::Instant;

use super::model::ScaleEffect;
use super::{UiPrefs, UiScale, UiScaleHost, ZOOM_INDICATOR_DURATION, ZoomAction};
use crate::notify;

pub(crate) fn zoom_action(key: &str, m: Modifiers, mac: bool) -> Option<ZoomAction> {
    let primary = m.platform == mac && m.control != mac;
    if !primary || m.alt || m.function {
        return None;
    }
    match (key, m.shift) {
        ("+" | "=", _) => Some(ZoomAction::In),
        ("-" | "_", _) => Some(ZoomAction::Out),
        ("0", false) => Some(ZoomAction::Reset),
        _ => None,
    }
}

pub(crate) fn font_grid(window: &Window, scale: UiScale) -> (&'static str, f32, f32) {
    let ts = window.text_system();
    let family = if ts.all_font_names().iter().any(|name| name == "MesloLGS NF") {
        "MesloLGS NF"
    } else {
        "Menlo"
    };
    let font_size = px(scale.term_font_px());
    let id = ts.resolve_font(&font(family));
    let width = terminal_cell_width(ts.advance(id, font_size, 'M').ok(), scale);
    let height =
        (1.15 * f32::from(ts.ascent(id, font_size) + ts.descent(id, font_size).abs())).ceil();
    (family, width, height)
}

pub(super) fn terminal_cell_width(measured: Option<Size<Pixels>>, scale: UiScale) -> f32 {
    measured
        .map(|advance| f32::from(advance.width))
        .unwrap_or(scale.term_font_px() * (8.43 / 14.))
}

pub(crate) fn apply_zoom_action<H: UiScaleHost>(
    host: &mut H,
    action: ZoomAction,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    let effects = host.scale_state_mut().apply_zoom(action, Instant::now());
    run_effects(host, effects, window, cx);
}

pub(crate) fn apply_ui_scale<H: UiScaleHost>(
    host: &mut H,
    scale: UiScale,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    let effects = host.scale_state_mut().apply_scale(scale, Instant::now());
    run_effects(host, effects, window, cx);
}

fn run_effects<H: UiScaleHost>(
    host: &mut H,
    effects: Vec<ScaleEffect>,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    for effect in effects {
        match effect {
            ScaleEffect::RefreshIndicator => {
                host.scale_state_mut().zoom_expiry = Some(cx.spawn(async |host, cx| {
                    cx.background_executor()
                        .timer(ZOOM_INDICATOR_DURATION)
                        .await;
                    let _ = host.update(cx, |this, cx| {
                        if this.scale_state_mut().zoom_indicator.take().is_some() {
                            notify(cx, "zoom_expiry");
                        }
                    });
                }));
            }
            ScaleEffect::RebuildFontGrid(scale) => {
                // The original divider positions no longer match the scaled layout.
                host.cancel_active_interactions(cx);
                window.set_rem_size(px(scale.rem_px()));
                host.scale_state_mut().font_grid = font_grid(window, scale);
            }
            ScaleEffect::PersistZoom => {
                let state = host.scale_state();
                if let Some(path) = &state.ui_prefs_path
                    && let Err(err) = state.ui_prefs.save(path)
                {
                    eprintln!("could not save UI zoom to {}: {err}", path.display());
                }
            }
            ScaleEffect::NotifyZoom => notify(cx, "zoom"),
        }
    }
}

pub(crate) fn apply_ui_prefs<H: UiScaleHost>(host: &mut H, prefs: UiPrefs) -> bool {
    let (changed, pins_changed) = host.scale_state_mut().apply_prefs(prefs);
    if pins_changed {
        host.invalidate_pinned_agents();
    }
    changed
}

pub(crate) fn save_ui_prefs<H: UiScaleHost>(host: &mut H) {
    let state = host.scale_state();
    if let Some(path) = &state.ui_prefs_path
        && let Err(err) = state.ui_prefs.save(path)
    {
        host.set_scale_notice(format!("Failed to save UI settings: {err}"));
    }
}
