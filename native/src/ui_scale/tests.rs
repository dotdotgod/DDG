use super::UI_PREFS_LOCK_TIMEOUT;
use super::controller::{terminal_cell_width, zoom_action};
use super::prefs::UI_PREFS_MAX_BYTES;
use super::{NotificationPrefs, UiPrefs, UiScale, ZoomAction};
use crate::{
    settings_modal::{SettingsModal, SettingsTab},
    tests::headless::desktop,
};
use gpui::private::serde_json;
use gpui::{AppContext, Entity, Modifiers, TestAppContext, px, size};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

#[cfg(test)]
fn unique_name(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[test]
fn clamps_and_snaps_percent() {
    for (input, expected) in [
        (0, 50),
        (54, 50),
        (55, 60),
        (144, 140),
        (145, 150),
        (199, 200),
        (u16::MAX, 200),
    ] {
        assert_eq!(UiScale::from_percent(input).percent(), expected);
    }
}

#[test]
fn steps_without_drift_and_reports_limit_and_reset() {
    let mut scale = UiScale::default();
    for _ in 0..100 {
        for expected in (110..=200).step_by(10) {
            assert!(scale.zoom_in());
            assert_eq!(scale.percent(), expected);
        }
        assert!(!scale.zoom_in());
        for expected in (50..200).step_by(10).rev() {
            assert!(scale.zoom_out());
            assert_eq!(scale.percent(), expected);
        }
        assert!(!scale.zoom_out());
        for _ in 0..5 {
            assert!(scale.zoom_in());
        }
        assert_eq!(scale.percent(), 100);
        assert!(!scale.reset());
    }
    assert!(scale.zoom_out());
    assert!(scale.reset());
    assert_eq!(scale, UiScale::default());
}

#[test]
fn scales_logical_pixels_and_type() {
    for (pct, factor, pixels, rem, font) in [
        (50, 0.55, 2., 7.7, 7.),
        (90, 0.99, 3., 13.86, 11.88),
        (100, 1.1, 3., 15.4, 13.2),
        (150, 1.65, 5., 23.1, 19.8),
        (200, 2.2, 7., 30.8, 26.4),
    ] {
        let scale = UiScale::from_percent(pct);
        assert!((scale.factor() - factor).abs() < 1e-5);
        assert_eq!(fixed_px!(scale, 3.), pixels);
        assert_eq!(scale.px(0.1), 1.);
        assert!((scale.rem_px() - rem).abs() < 1e-5);
        assert!((scale.term_font_px() - font).abs() < 1e-5);
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir();
        loop {
            let path = root.join(unique_name("ddg-ui-test"));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create scratch directory: {e}"),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// UT-NATIVE-01: legacy v2 defaults, then two writers using stale in-memory prefs.
#[test]
fn seeded_pref_history_survives_stale_and_concurrent_writers() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    fs::write(&path, br#"{"schema_version":2,"ui_scale_pct":90}"#).unwrap();
    let mut stale = UiPrefs::load(&path).unwrap();
    assert!(stale.seeded_preset_ids.is_empty());
    let mut current = UiPrefs::from(UiScale::from_percent(140));
    current.collapsed_sections.insert("rooms".into());
    current.save(&path).unwrap();
    let owned = UiPrefs::reserve_preset_ids(&path, Duration::ZERO, |ids| {
        ids.insert("pi".into());
    })
    .unwrap();
    assert_eq!(owned, ["pi".into()].into());
    let loaded = UiPrefs::load(&path).unwrap();
    assert_eq!(loaded.ui_scale_pct, 140);
    assert_eq!(loaded.collapsed_sections, current.collapsed_sections);
    assert_eq!(loaded.seeded_preset_ids, owned);
    stale.seeded_preset_ids.insert("codex".into());
    let barrier = std::sync::Barrier::new(3);
    let saved = std::thread::scope(|scope| {
        let save = scope.spawn(|| {
            barrier.wait();
            stale.save(&path)
        });
        scope.spawn(|| {
            barrier.wait();
            UiPrefs::reserve_preset_ids(&path, UI_PREFS_LOCK_TIMEOUT, |ids| {
                ids.insert("antigravity".into());
            })
            .unwrap();
        });
        barrier.wait();
        save.join().unwrap()
    });
    if let Err(err) = saved {
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        stale.save(&path).unwrap();
    }
    assert_eq!(
        UiPrefs::load(&path).unwrap().seeded_preset_ids,
        ["pi".into(), "codex".into(), "antigravity".into()].into()
    );
}

#[test]
fn prefs_foreground_save_does_not_wait_on_busy_ledger() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    let lock = UiPrefs::lock(&path, Duration::ZERO).unwrap();
    let err = UiPrefs::default().save(&path).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(!path.exists());
    drop(lock);
    UiPrefs::default().save(&path).unwrap();
}

#[cfg(unix)]
#[test]
fn prefs_do_not_change_existing_directory_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o755)).unwrap();
    UiPrefs::default().save(&path).unwrap();
    assert_eq!(mode(&root.0), 0o755);
    let bytes = fs::read(&path).unwrap();
    fs::set_permissions(&root.0, fs::Permissions::from_mode(0o775)).unwrap();
    let err = UiPrefs::from(UiScale::from_percent(90))
        .save(&path)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(mode(&root.0), 0o775);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn prefs_round_trip_replaces_file_with_private_permissions() {
    let root = Scratch::new();
    let dir = root.0.join("config/ddg");
    let path = dir.join("ui.json");
    for pct in [130, 70] {
        let prefs = UiPrefs::from(UiScale::from_percent(pct));
        prefs.save(&path).unwrap();
        assert_eq!(UiPrefs::load_or_default(&path), prefs);
    }
    assert!(path.with_extension("lock").is_file());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in [(&path, 0o600), (&dir, 0o700)] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }
}

#[test]
fn prefs_rejects_bad_files_and_normalizes_percent() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    assert_eq!(UiPrefs::load_or_default(&path), UiPrefs::default());
    assert_eq!(UiPrefs::load_or_default(&root.0), UiPrefs::default());
    for json in [
        "{",
        r#"{"schema_version":1,"ui_scale_pct":90}"#,
        r#"{"schema_version":3,"ui_scale_pct":160}"#,
        r#"{"ui_scale_pct":160}"#,
    ] {
        fs::write(&path, json).unwrap();
        assert_eq!(UiPrefs::load_or_default(&path), UiPrefs::default());
    }
    for (raw, expected) in [(1, 50), (125, 130), (65535, 200)] {
        fs::write(
            &path,
            format!(r#"{{"schema_version":2,"ui_scale_pct":{raw}}}"#),
        )
        .unwrap();
        let prefs = UiPrefs::load_or_default(&path);
        assert_eq!(prefs.schema_version, 2);
        assert_eq!(prefs.ui_scale_pct, expected);
    }
}

#[test]
fn v2_legacy_order_keys_are_read_only_until_normal_save() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    let expected = UiPrefs {
        ui_scale_pct: 120,
        pinned_agents: vec!["local:t1".into()],
        collapsed_sections: ["section:rooms".into()].into(),
        seeded_preset_ids: ["pi".into()].into(),
        notifications: NotificationPrefs {
            background_os: false,
            foreground_in_app: true,
            sound_enabled: false,
        },
        ..UiPrefs::default()
    };
    for mode in ["priority", "manual", "grouped"] {
        let raw = format!(
            r#"{{"schema_version":2,"ui_scale_pct":120,"agent_sort":"{mode}",
                 "manual_agent_order":["local:t2","local:t1"],"pinned_agents":["local:t1"],
                 "collapsed_sections":["section:rooms"],"seeded_preset_ids":["pi"],
                 "notifications":{{"background_os":false,"foreground_in_app":true,"sound_enabled":false}}}}"#
        );
        fs::write(&path, &raw).unwrap();
        let mut loaded = UiPrefs::load(&path).unwrap();
        assert_eq!(loaded, expected, "{mode}");
        assert_eq!(fs::read(&path).unwrap(), raw.as_bytes());

        loaded.ui_scale_pct = 130;
        loaded.save(&path).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut expected_json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let fields = expected_json.as_object_mut().unwrap();
        fields.remove("agent_sort");
        fields.remove("manual_agent_order");
        fields.insert("ui_scale_pct".into(), 130.into());
        assert_eq!(saved, expected_json, "{mode}");
        assert_eq!(UiPrefs::load(&path).unwrap(), loaded);
    }
}

#[test]
fn u07_notification_prefs_v2_defaults_and_validation() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ui.json");
    for (fields, expected) in [
        ("", [true, true, true]),
        (
            r#","notifications":{"foreground_in_app":false}"#,
            [true, false, true],
        ),
        (
            r#","notifications":{"background_os":false,"foreground_in_app":false,"sound_enabled":false}"#,
            [false, false, false],
        ),
    ] {
        fs::write(
            &path,
            format!(r#"{{"schema_version":2,"ui_scale_pct":90{fields}}}"#),
        )
        .unwrap();
        let json = serde_json::to_value(UiPrefs::load(&path).unwrap()).unwrap();
        for (key, value) in ["background_os", "foreground_in_app", "sound_enabled"]
            .into_iter()
            .zip(expected)
        {
            assert_eq!(json["notifications"][key], value, "{key}");
        }
    }
    for invalid in [
        "null",
        "false",
        "[]",
        "[true,true,true]",
        r#"{"background_os":"off"}"#,
        r#"{"foreground_in_app":null}"#,
        r#"{"sound_enabled":1}"#,
    ] {
        fs::write(
            &path,
            format!(r#"{{"schema_version":2,"ui_scale_pct":90,"notifications":{invalid}}}"#),
        )
        .unwrap();
        assert!(UiPrefs::load(&path).is_err(), "{invalid}");
    }
}

#[test]
fn u07_notification_patch_preserves_latest_prefs_and_fails_without_mutating() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ui.json");
    fs::write(&path, br#"{"schema_version":2,"ui_scale_pct":90}"#).unwrap();
    let mut external = UiPrefs::load(&path).unwrap();
    external.ui_scale_pct = 140;
    external.pinned_agents.push("local:pi".into());
    external.seeded_preset_ids.insert("pi".into());
    external.save(&path).unwrap();
    let patched =
        UiPrefs::update_notifications(Some(&path), |prefs| prefs.sound_enabled = false).unwrap();
    external.notifications.sound_enabled = false;
    assert_eq!(patched, external);
    assert_eq!(UiPrefs::load(&path).unwrap(), external);
    let bytes = fs::read(&path).unwrap();
    let lock = UiPrefs::lock(&path, Duration::ZERO).unwrap();
    assert_eq!(
        UiPrefs::update_notifications(Some(&path), |_| panic!("locked"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(UiPrefs::update_notifications(None, |_| panic!("missing path")).is_err());
    drop(lock);
    assert_eq!(fs::read(&path).unwrap(), bytes);

    // Valid at the read boundary, but adding the defaulted prefs exceeds the write limit.
    let mut capped = format!(
        r#"{{"schema_version":2,"ui_scale_pct":90,"collapsed_sections":["{}"]}}"#,
        "x".repeat(UI_PREFS_MAX_BYTES - 70)
    )
    .into_bytes();
    capped.resize(UI_PREFS_MAX_BYTES, b' ');
    fs::write(&path, &capped).unwrap();
    assert!(UiPrefs::load(&path).is_ok());
    assert!(
        UiPrefs::update_notifications(Some(&path), |prefs| prefs.background_os = false).is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), capped);
}

#[test]
fn u07_stale_scale_and_pin_save_preserves_completed_notification_toggle() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("ui.json");
    fs::write(&path, br#"{"schema_version":2,"ui_scale_pct":90}"#).unwrap();
    let mut stale = UiPrefs::load(&path).unwrap();
    let toggled = UiPrefs::update_notifications(Some(&path), |prefs| {
        prefs.background_os = false;
        prefs.sound_enabled = false;
    })
    .unwrap();
    stale.ui_scale_pct = 140;
    stale.pinned_agents.push("local:pi".into());
    stale.save(&path).unwrap();
    let saved = UiPrefs::load(&path).unwrap();
    assert_eq!(saved.ui_scale_pct, 140);
    assert_eq!(saved.pinned_agents, ["local:pi"]);
    assert_eq!(saved.notifications, toggled.notifications);
}

#[test]
fn prefs_accepts_exactly_64_kib_and_rejects_one_more_byte() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    let mut json = br#"{"schema_version":2,"ui_scale_pct":90}"#.to_vec();
    json.resize(65_536, b' ');
    fs::write(&path, &json).unwrap();
    assert_eq!(UiPrefs::load(&path).unwrap().ui_scale_pct, 90);
    json.push(b' ');
    fs::write(&path, &json).unwrap();
    assert!(UiPrefs::load(&path).is_err());
}

#[test]
fn prefs_save_rejects_nonregular_existing_file() {
    let root = Scratch::new();
    let path = root.0.join("ui.json");
    fs::create_dir(&path).unwrap();
    assert!(UiPrefs::default().save(&path).is_err());
    assert!(path.is_dir());
    assert!(path.with_extension("lock").is_file());
    assert_eq!(fs::read_dir(&root.0).unwrap().count(), 2);
}

#[gpui::test]
fn modal_and_tooltip_widths_scale_once(cx: &mut TestAppContext) {
    use crate::{ActiveOverlay, AgentSettingsModal, AgentTooltip};
    use gpui::{Context, IntoElement, ParentElement, Render, Styled, Window, div};

    struct TooltipHost(Entity<AgentTooltip>);
    impl Render for TooltipHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().flex().items_start().child(self.0.clone())
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let good = temp.path().join("agents.json");
    let bad = temp.path().join("broken.json");
    std::fs::write(&bad, b"{").unwrap();

    for (percent, launcher, settings, height, rail, selector, tooltip) in [
        (100, 472., 946., 660., 180., 141., 337.),
        (150, 708., 1419., 990., 271., 211., 505.),
    ] {
        let scale = UiScale::from_percent(percent);
        let (view, visual) = desktop(cx);
        // Measure zoom independently of viewport clamping.
        visual.simulate_resize(size(px(1550.), px(1100.)));
        visual.update(|window, app| {
            view.update(app, |d, cx| {
                d.apply_ui_scale(scale, window, cx);
                d.open_launcher();
                cx.notify();
            })
        });
        visual.run_until_parked();
        assert_eq!(
            visual
                .debug_bounds("agent-overlay-panel")
                .unwrap()
                .size
                .width,
            px(launcher)
        );

        for (path, blocked) in [(&bad, true), (&good, false)] {
            visual.update(|_, app| {
                view.update(app, |d, cx| {
                    let modal = AgentSettingsModal::load(path.clone());
                    assert_eq!(modal.blocked, blocked);
                    d.active_overlay =
                        Some(ActiveOverlay::SettingsModal(Box::new(SettingsModal {
                            agent: Some(modal),
                            ..SettingsModal::new(SettingsTab::Agents)
                        })));
                    cx.notify();
                })
            });
            visual.run_until_parked();
            assert_eq!(
                visual.debug_bounds("settings-modal-panel").unwrap().size,
                size(px(settings), px(height))
            );
            let actual = visual
                .debug_bounds("agent-settings-selector")
                .map(|b| b.size.width);
            assert_eq!(actual, (!blocked).then_some(px(selector)));
        }

        visual
            .update(|window, app| view.update(app, |d, cx| d.open_update_modal(window, cx)));
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("settings-modal-panel").unwrap().size,
            size(px(settings), px(height))
        );

        assert_eq!(
            visual
                .debug_bounds("settings-side-rail")
                .unwrap()
                .size
                .width,
            px(rail)
        );

        let message = "A long agent status that wraps across several lines. ".repeat(12);
        let selector = Box::leak(format!("agent-tooltip:{message}").into_boxed_str());
        let (_, tooltip_window) = cx.add_window_view(|window, cx| {
            window.set_rem_size(px(scale.rem_px()));
            TooltipHost(cx.new(|_| AgentTooltip(message, scale.px(306.))))
        });
        tooltip_window.simulate_resize(size(px(1400.), px(900.)));
        let bounds = tooltip_window.debug_bounds(selector).unwrap();
        assert_eq!(bounds.size.width, px(tooltip));
        assert!(bounds.size.height > px(2. * scale.rem_px()));
    }
}

#[test]
fn font_grid_uses_measured_advance_or_calibrated_fallback() {
    for (percent, fallback) in [(100, 7.948), (50, 4.215)] {
        let scale = UiScale::from_percent(percent);
        assert_eq!(
            terminal_cell_width(Some(size(px(6.25), px(9.))), scale),
            6.25
        );
        assert!((terminal_cell_width(None, scale) - fallback).abs() < 0.001);
    }
}

#[gpui::test]
fn resetting_zoom_preserves_v2_preferences_and_skips_unchanged_write(cx: &mut TestAppContext) {
    use std::{fs, time::SystemTime};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("ui.json");
    fs::write(
        &path,
        br#"{"schema_version":2,"ui_scale_pct":90,"agent_sort":"manual","pinned_agents":["local:t1"],"manual_agent_order":["local:t1","local:t2"],"collapsed_sections":["section:rooms"]}"#,
    )
    .unwrap();
    let mut expected = UiPrefs::load(&path).unwrap();
    assert_eq!(expected.ui_scale_pct, 90);
    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.scale.ui_prefs_path = Some(path.clone());
            d.scale.ui_prefs = expected.clone();
            d.apply_ui_scale(
                UiScale::from_percent(d.scale.ui_prefs.ui_scale_pct),
                window,
                cx,
            );
            assert_eq!(d.scale.current.percent(), 90);
            d.apply_zoom_action(ZoomAction::Reset, window, cx);
            assert_eq!(d.zoom_badge_pct(), Some(100));
        })
    });
    expected.ui_scale_pct = 100;
    assert_eq!(UiPrefs::load(&path).unwrap(), expected);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(saved.get("agent_sort").is_none());
    assert!(saved.get("manual_agent_order").is_none());

    let sentinel = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(sentinel)
        .unwrap();
    let bytes = fs::read(&path).unwrap();
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.scale.zoom_indicator = None;
            d.apply_zoom_action(ZoomAction::Reset, window, cx);
            assert_eq!(d.zoom_badge_pct(), Some(100));
        })
    });
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), sentinel);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[gpui::test]
fn ui_zoom_resizes_the_tab_bar_and_sidebar(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.simulate_resize(size(px(1200.), px(800.)));
    for (percent, bar_height, sidebar_width) in
        [(100, 31., 209.), (150, 46., 314.), (90, 27.5, 188.)]
    {
        cx.update(|window, app| {
            view.update(app, |desktop, cx| {
                desktop.apply_ui_scale(UiScale::from_percent(percent), window, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
        let bar = cx.debug_bounds("tab-bar").unwrap();
        assert_eq!(bar.size.height, px(bar_height));
        assert_eq!(
            cx.debug_bounds("sidebar").unwrap().size.width,
            px(sidebar_width)
        );
        assert_eq!(cx.debug_bounds("terminal").unwrap().top(), bar.bottom());
        assert_eq!(
            cx.update(|_, app| view.read(app).layout.canvas.y),
            bar_height.round()
        );
    }
}

#[test]
fn zoom_shortcuts_require_the_platform_primary_modifier() {
    for mac in [true, false] {
        let primary = Modifiers {
            platform: mac,
            control: !mac,
            ..Default::default()
        };
        for (key, action) in [
            ("+", ZoomAction::In),
            ("=", ZoomAction::In),
            ("-", ZoomAction::Out),
            ("_", ZoomAction::Out),
            ("0", ZoomAction::Reset),
        ] {
            assert_eq!(zoom_action(key, primary, mac), Some(action));
            assert_eq!(
                zoom_action(
                    key,
                    Modifiers {
                        shift: true,
                        ..primary
                    },
                    mac
                ),
                (action != ZoomAction::Reset).then_some(action),
            );
            for modifiers in [
                Modifiers::default(),
                Modifiers {
                    platform: !mac,
                    control: mac,
                    ..primary
                },
                Modifiers {
                    platform: true,
                    control: true,
                    ..primary
                },
                Modifiers {
                    alt: true,
                    ..primary
                },
                Modifiers {
                    function: true,
                    ..primary
                },
            ] {
                assert_eq!(zoom_action(key, modifiers, mac), None);
            }
        }
        for key in ["1", "9", ")", "enter", "n"] {
            assert_eq!(zoom_action(key, primary, mac), None);
        }
    }
}

#[test]
fn zoom_at_limit_only_refreshes_indicator() {
    use super::{UiScaleState, model::ScaleEffect};
    use std::time::Instant;
    let scale = UiScale::from_percent(200);
    let mut state = UiScaleState::new(scale, scale.into(), None, ("Menlo", 8., 16.));
    let now = Instant::now();
    assert_eq!(
        state.apply_zoom(ZoomAction::In, now),
        [ScaleEffect::RefreshIndicator, ScaleEffect::NotifyZoom]
    );
    assert_eq!(
        state.zoom_indicator,
        Some((200, now + super::ZOOM_INDICATOR_DURATION))
    );
    assert_eq!(
        state.apply_zoom(ZoomAction::Reset, now),
        [
            ScaleEffect::RefreshIndicator,
            ScaleEffect::RebuildFontGrid(UiScale::default()),
            ScaleEffect::PersistZoom,
            ScaleEffect::NotifyZoom
        ]
    );
    assert_eq!(state.ui_prefs.ui_scale_pct, 100);
}

struct MockUiScaleHost {
    state: super::UiScaleState,
    invalidations: usize,
}

impl super::UiScaleHost for MockUiScaleHost {
    fn scale_state(&self) -> &super::UiScaleState {
        &self.state
    }
    fn scale_state_mut(&mut self) -> &mut super::UiScaleState {
        &mut self.state
    }
    fn cancel_active_interactions(&mut self, _: &mut gpui::Context<Self>) {
        panic!("reload should defer zoom")
    }
    fn invalidate_pinned_agents(&mut self) {
        self.invalidations += 1;
    }
    fn set_scale_notice(&mut self, _: String) {
        panic!("reload should not write")
    }
}

#[test]
fn preference_reload_defers_zoom_and_only_invalidates_changed_pins() {
    let mut host = MockUiScaleHost {
        state: super::UiScaleState::new(
            UiScale::default(),
            UiPrefs::default(),
            None,
            ("Menlo", 8., 16.),
        ),
        invalidations: 0,
    };
    let mut prefs = UiPrefs::from(UiScale::from_percent(150));
    prefs.pinned_agents.push("local:t1".into());
    assert!(super::apply_ui_prefs(&mut host, prefs.clone()));
    assert!(super::apply_ui_prefs(&mut host, prefs));
    assert_eq!(host.invalidations, 1);
    assert_eq!(host.state.current, UiScale::default());
    assert_eq!(
        host.state.pending_ui_scale,
        Some(UiScale::from_percent(150))
    );
}
