use super::*;

#[test]
fn launch_is_incognito_by_default_and_inherits_overrides() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.common.folder = Some(temp.path().join("common"));
    let launch = config.launch(None).unwrap();
    assert_eq!(launch.key, None);
    assert!(launch.ask);
    assert_eq!(launch.folder, temp.path().join("common"));
    config.common.ask = Some(false);
    config.incognito.ask = Some(true);
    assert!(config.launch(None).unwrap().ask);
    config.incognito.ask = None;
    assert!(!config.launch(None).unwrap().ask);
}

#[test]
fn persistent_keys_isolate_default_rooms_and_customs() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.common.folder = Some(temp.path().join("common"));
    config.selected = Selection::Default;
    let default = config.launch(None).unwrap().key.unwrap();
    config.selected = Selection::Workspace;
    assert!(config.launch(None).is_err());
    assert!(config.launch(Some("")).is_err());
    let one = config.launch(Some("local-room-one")).unwrap().key.unwrap();
    let two = config.launch(Some("local-room-two")).unwrap().key.unwrap();
    let workspace = Target::workspace("local-room-one");
    config.prefs_mut(&workspace).unwrap().ask = Some(false);
    assert!(!config.launch(Some("local-room-one")).unwrap().ask);
    assert!(config.launch(Some("local-room-two")).unwrap().ask);
    assert_eq!(
        config.launch(Some("local-room-one")).unwrap().key,
        Some(one.clone())
    );
    let id = "0".repeat(64);
    config.name_custom(&id, "Work", true).unwrap();
    config.selected = Selection::Custom(id.clone());
    let custom = config.launch(Some("local-room-one")).unwrap().key.unwrap();
    config.name_custom(&id, "Renamed", false).unwrap();
    assert_eq!(config.launch(None).unwrap().key, Some(custom.clone()));
    let keys = [default, one, two, custom];
    assert!(keys.iter().all(|k| valid_key(k)));
    assert_eq!(
        keys.iter().collect::<std::collections::BTreeSet<_>>().len(),
        4
    );
}

#[test]
fn config_persists_atomically_and_does_not_fall_back_on_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("browser/settings.json");
    assert_eq!(Config::load(&path).unwrap().selected, Selection::Incognito);
    let id = "1".repeat(64);
    Config::change(&path, |config| {
        config.selected = Selection::Custom(id.clone());
        config.name_custom(&id, "Named profile", true)
    })
    .unwrap();
    assert_eq!(Config::load(&path).unwrap().selected, Selection::Custom(id));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert!(
        Config::change(&path, |config| {
            config.common.folder = Some("relative".into());
            Ok(())
        })
        .is_err()
    );
    assert!(Config::load(&path).unwrap().common.folder.is_none());
    fs::write(&path, "{").unwrap();
    assert!(Config::change(&path, |_| Ok(())).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{");
}

#[test]
fn clearing_history_only_clears_the_selected_profile_log_and_respects_writer_lock() {
    let temp = tempfile::tempdir().unwrap();
    let download = temp.path().join("file.zip");
    fs::write(&download, b"download").unwrap();
    let folder = temp.path().join("history");
    fs::create_dir(&folder).unwrap();
    let one = Target::Default.key().unwrap();
    let two = Target::workspace("room").key().unwrap();
    let list = vec![download.to_str().unwrap().to_owned()];
    for key in [&one, &two] {
        fs::write(
            history_path(&folder, key).unwrap(),
            serde_json::to_vec(&list).unwrap(),
        )
        .unwrap();
    }
    let lock = FileLock::try_lock_exclusive(&folder.join(format!("{one}.lock"))).unwrap();
    assert!(clear_history(&folder, &one).is_err());
    drop(lock);
    assert_eq!(history(&folder, &one).unwrap(), list);
    clear_history(&folder, &one).unwrap();
    assert!(history(&folder, &one).unwrap().is_empty());
    assert_eq!(history(&folder, &two).unwrap(), list);
    assert_eq!(fs::read(download).unwrap(), b"download");
    assert!(clear_history(&folder, "../file.zip").is_err());
}

#[test]
fn extension_metadata_is_profile_local_and_never_part_of_launch() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    let manifest = folder.join("manifest.json");
    fs::write(
        &manifest,
        r#"{"manifest_version":2,"name":"Example","version":"1.2"}"#,
    )
    .unwrap();
    assert!(Extension::inspect(folder.clone()).is_err());
    fs::write(
        &manifest,
        r#"{"manifest_version":3,"name":"Example","version":"01.2"}"#,
    )
    .unwrap();
    assert!(Extension::inspect(folder.clone()).is_err());
    fs::write(
        &manifest,
        r#"{"manifest_version":3,"name":"Example","version":"1.2"}"#,
    )
    .unwrap();
    let mut config = Config::default();
    config.common.folder = Some(folder.clone());
    let target = Target::workspace("one");
    config
        .profile_mut(&target)
        .unwrap()
        .extensions
        .push(Extension::inspect(folder).unwrap());
    assert_eq!(config.profile(&target).unwrap().extensions.len(), 1);
    assert!(config.profile(&Target::workspace("two")).is_none());
    assert!(config.profile_mut(&Target::Incognito).is_err());
    assert!(config.launch(Some("one")).unwrap().key.is_none());
}

#[test]
fn path_labels_distinguish_controls_bidi_and_literal_escapes() {
    let plain = panel::display_path(Path::new("file"));
    let control = panel::display_path(Path::new("fi\nle"));
    let bidi = panel::display_path(Path::new("fi\u{202e}le"));
    assert_eq!(control, r"fi\u{a}le");
    assert_eq!(bidi, r"fi\u{202e}le");
    assert_ne!(control, plain);
    assert_ne!(bidi, plain);
    assert_ne!(bidi, panel::display_path(Path::new(r"fi\u{202e}le")));
}

#[gpui::test]
fn browser_settings_ui_smoke(cx: &mut gpui::TestAppContext) {
    use crate::{SettingsTab, tests::headless::{click_settings_control, desktop}};
    use gpui::{Modifiers, px, size};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let (view, visual) = desktop(cx);
    visual.simulate_resize(size(px(1000.), px(700.)));
    visual.update(|window, app| {
        view.update(app, |d, cx| {
            assert!(d.open_settings_modal(SettingsTab::Browser, window, cx));
            d.settings_modal_mut().unwrap().browser = Some(Panel::at(path.clone()));
            cx.notify();
        })
    });
    visual.run_until_parked();
    assert!(visual.debug_bounds("settings-tab-browser").is_some());
    assert!(visual.debug_bounds("settings-browser-scroll").is_some());
    let add = visual.debug_bounds("browser-custom-add").unwrap().center();
    visual.simulate_click(add, Modifiers::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("browser-name-input").is_some());
    visual.simulate_input("Smoke");
    click_settings_control(visual, "browser-profile:common");
    click_settings_control(visual, "browser-profile:incognito");
    click_settings_control(visual, "settings-search-input");
    visual.simulate_input("update");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    visual.update(|window, app| {
        let d = view.read(app);
        assert_eq!(d.settings_modal().unwrap().tab, SettingsTab::Version);
        assert!(!d.browser_name_owns_input(window, app));
    });
    click_settings_control(visual, "settings-search-input");
    visual.simulate_input("browser");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    assert!(visual.debug_bounds("browser-name-input").is_some());
    click_settings_control(visual, "settings-search-input");
    visual.simulate_input("unmatched");
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|window, app| assert!(view.read(app).browser_name_owns_input(window, app)));
    click_settings_control(visual, "settings-search-input");
    click_settings_control(visual, "browser-name-input");
    visual.update(|window, app| assert!(view.read(app).browser_name_owns_input(window, app)));
    visual.simulate_keystrokes("end left left");
    visual.simulate_input("x");
    visual.run_until_parked();
    let save = visual.debug_bounds("browser-name-save").unwrap().center();
    visual.simulate_click(save, Modifiers::default());
    visual.run_until_parked();
    let saved = Config::load(&path).unwrap();
    assert_eq!(saved.custom.values().next().unwrap().name, "Smoxke");
    assert_eq!(saved.selected, Selection::Incognito);

    visual.simulate_resize(size(px(740.), px(390.)));
    visual.run_until_parked();
    click_settings_control(visual, "settings-search-input");
    visual.simulate_input("download");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    let viewport = visual.debug_bounds("settings-browser-scroll").unwrap();
    let downloads = visual.debug_bounds("browser-downloads").unwrap();
    assert!(downloads.top() >= viewport.top() && downloads.top() < viewport.bottom());
}
