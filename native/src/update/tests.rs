use super::model::*;
use crate::{
    BridgeEvent, ConnectionState, HostBridge, PeekState, ResetNotice,
    tests::headless::{LEFT, LEFT_BODY, desktop},
    ui_scale::ZoomAction,
};
use ddg_agents_proto::host::{
    browser_live::FEATURE_BROWSER_LIVE_V1, browser_tabs::FEATURE_BROWSER_TABS_V1,
};
use ddg_agents_update::{
    ApplyOutcome, UpdateError, UpdateErrorCode as Code,
    config::{AutoCheckPolicy, UpdateChannel},
    state::{AutoRolledBackNotice, ReleaseSummary},
};
use gpui::{TestAppContext, px};

#[test]
fn update_controller_cards() {
    assert_eq!(Code::ALL.len(), 33);
    let legacy = card(&UpdateError::legacy_migration(
        "local",
        "DDG",
        "Legacy Host",
    ));
    assert_eq!(legacy.title, "Manual migration required");
    assert!(!legacy.can_retry);
    assert!(legacy.message.contains("manually stop"));
    let managed = card(
        &ddg_agents_update::managed::ManagedInstall::WindowsMsi {
            install_dir: "DDG".into(),
        }
        .into_error(),
    );
    assert_eq!(managed.title, "Update with your package manager");
    assert!(managed.message.contains("DDG MSI"));
    assert!(!managed.can_retry);
    assert_eq!(
        error_card(Code::RateLimited, "", None).title,
        "GitHub rate limit"
    );
    for &code in Code::ALL {
        let card = error_card(code, "Bearer not-for-display", Some(123));
        assert!(!card.message.contains("not-for-display"));
        assert!(!card.title.is_empty());
        assert!(!card.message.is_empty());
        assert_eq!(
            card.can_retry,
            matches!(code, Code::NetworkError | Code::LockBusy)
        );
        assert_eq!(card.copy_hint.is_some(), code == Code::RateLimited);
        assert_eq!(card.reset_at.is_some(), code == Code::RateLimited);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn skipped_background_check_keeps_download() {
    let mut state = super::UpdateState::default();
    state.controller.phase = UpdatePhase::UpdateAvailable(ReleaseSummary {
        version: "2.0.0".into(),
        tag: "v2.0.0".into(),
        repo: "ddg/ddg".into(),
        check_channel: UpdateChannel::Stable,
        notes: String::new(),
        web_url: String::new(),
    });
    state.schedule.prepared = Some(super::apply::Prepared::fixture());
    assert!(!state.finish_check(Ok(None)));
    assert!(state.finish_check(Err(UpdateError::new(Code::LockBusy, "busy"))));
    assert!(matches!(
        state.controller.phase,
        UpdatePhase::UpdateAvailable(_)
    ));
    assert!(state.schedule.prepared.is_some());
    state.finish_check(Err(UpdateError::new(Code::SignatureInvalid, "invalid")));
    assert!(state.schedule.prepared.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn install_retry_keeps_only_reusable_downloads() {
    for (code, keep) in [
        (Code::LockBusy, true),
        (Code::HolderRestartRequired, true),
        (Code::NetworkError, true),
        (Code::ChecksumMismatch, false),
        (Code::SignatureInvalid, false),
        (Code::InvalidRepo, false),
    ] {
        let result = UpdateResult::applied(
            Err(UpdateError::new(code, "test")),
            Some(super::apply::Prepared::fixture()),
        );
        assert_eq!(
            matches!(result, UpdateResult::Apply(_, Some(_))),
            keep,
            "{code:?}"
        );
    }
}

#[test]
fn update_controller_banner_and_handoff() {
    let mut local = UpdateController {
        phase: UpdatePhase::UpdateAvailable(ReleaseSummary {
            version: "2.0.0".into(),
            tag: "v2.0.0".into(),
            repo: "ddg/ddg".into(),
            check_channel: UpdateChannel::Stable,
            notes: String::new(),
            web_url: String::new(),
        }),
        ..Default::default()
    };
    assert_eq!(local.banner(), Some(Banner::Available));
    local.dismiss_available();
    assert_eq!(local.banner(), None);
    assert_eq!(
        UpdateController::default().dismissed_available_version,
        None
    );
    local.phase = UpdatePhase::Applying("2.0.0".into());
    assert_eq!(local.banner(), Some(Banner::Local));
    assert!(local.finish_apply(ApplyOutcome::HandedOffToHelper {
        helper_pid: 42,
        to_version: "2.0.0".into()
    }));
    assert!(local.quitting_for_update_restart);
}

#[test]
fn update_controller_quiet_states_and_opt_out() {
    let mut controller = UpdateController::default();
    controller.config.auto_check = AutoCheckPolicy::Off;
    assert!(!controller.can_check(true));
    controller.config.channel = UpdateChannel::Prerelease;
    assert!(!controller.can_check(true));
    assert!(controller.can_check(false));
    for phase in [
        UpdatePhase::Idle,
        UpdatePhase::Checking,
        UpdatePhase::UpToDate,
        UpdatePhase::Error(error_card(Code::NetworkError, "offline", None)),
    ] {
        controller.phase = phase;
        assert_eq!(controller.banner(), None);
    }
    for phase in [
        UpdatePhase::PendingHolderRestart("v2.0.0".into()),
        UpdatePhase::AutoRolledBack(AutoRolledBackNotice {
            attempted_version: "2.0.0".into(),
            restored_version: "1.0.0".into(),
            reason: "failed".into(),
        }),
    ] {
        controller.phase = phase;
        assert_eq!(controller.banner(), Some(Banner::Local));
    }
}

#[test]
fn key_routing_quit_and_error_secrets() {
    for applying in [false, true] {
        for restarting in [false, true] {
            assert_eq!(hold_quit(applying, restarting), applying && !restarting);
        }
    }
    for input in [
        "GitHub_Token=secret",
        "gh_token=secret",
        "ghp_secret",
        "Authorization: secret",
        "Bearer secret",
        "https://user:secret@github.com",
    ] {
        let card = error_card(Code::RateLimited, input, None);
        assert!(!card.message.contains("secret"));
        assert!(!card.message.contains('='));
        assert_eq!(
            card.copy_hint,
            Some("GITHUB_TOKEN=<token> ddg update check")
        );
    }
    for url in [
        "file:///x",
        "smb://github.com/x",
        "https://evil.example/a/b/releases/tag/v1.2.3",
        "https://github.com/a/b/releases/tag/v1.2.3?x=1",
    ] {
        assert!(open_url(url).is_err());
    }
    assert!(open_url("https://github.com/a/b/releases/tag/v1.2.3").is_ok());
}

#[test]
fn key_routing_update_modal_priority_and_enter_trap() {
    use crate::{Desktop, KeyRoute};
    let zoom = Some(ZoomAction::Reset);
    assert_eq!(
        Desktop::route_key(zoom, Some(true), false, true, true, "escape"),
        KeyRoute::Zoom(ZoomAction::Reset)
    );
    assert_eq!(
        Desktop::route_key(None, Some(true), false, true, true, "enter"),
        KeyRoute::UpdateTrap
    );
    assert_eq!(
        Desktop::route_key(None, Some(true), false, true, true, "escape"),
        KeyRoute::UpdateCancel
    );
    assert_eq!(
        Desktop::route_key(None, Some(false), false, true, true, "escape"),
        KeyRoute::UpdateClose
    );
    assert_eq!(
        Desktop::route_key(None, None, false, true, true, "escape"),
        KeyRoute::Rename
    );
    assert_eq!(
        Desktop::route_key(None, None, false, false, true, "escape"),
        KeyRoute::ResetNotice
    );
    assert_eq!(
        Desktop::route_key(None, None, true, false, false, "enter"),
        KeyRoute::Settings
    );
    assert_eq!(
        Desktop::route_key(None, None, false, false, false, "escape"),
        KeyRoute::Terminal
    );
}

#[gpui::test]
fn local_connection_warning_clears_on_healthy_reconnect_without_clearing_other_notice(
    cx: &mut TestAppContext,
) {
    let (view, cx) = desktop(cx);
    let mut inbox = HostBridge::new(&[]).take_inbox();
    let connected = |conn_id| BridgeEvent::StateChanged(ConnectionState::Connected {
        host_id: "local-host".into(),
        conn_id,
        features: vec![FEATURE_BROWSER_TABS_V1.into(), FEATURE_BROWSER_LIVE_V1.into()],
    });
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.notice = Some("Unrelated notice".into());
            d.handle_host_event("local", None, connected(1), &mut inbox, cx);
            let unequal = if d.update.controller.current_version == "1.2.2" {
                "1.2.3"
            } else {
                "1.2.2"
            };
            let version = VersionInfo {
                terminal_server_version: Some(unequal.into()),
                ..VersionInfo::default()
            };
            d.handle_host_event("local", None, BridgeEvent::VersionInfo(version), &mut inbox, cx);
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("local-connection-warning").is_some());
    assert!(cx.debug_bounds("sidebar-notice").is_some());

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.handle_host_event("local", None, connected(2), &mut inbox, cx);
            let version = VersionInfo {
                app_version: Some(d.update.controller.current_version.clone()),
                terminal_server_version: Some(d.update.controller.current_version.clone()),
                ..VersionInfo::default()
            };
            d.handle_host_event("local", None, BridgeEvent::VersionInfo(version), &mut inbox, cx);
            assert_eq!(d.notice.as_deref(), Some("Unrelated notice"));
            cx.notify();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("local-connection-warning").is_none());
    assert!(cx.debug_bounds("sidebar-notice").is_some());
}

#[gpui::test]
fn update_banner_and_reset_notice_both_offset_the_canvas(cx: &mut TestAppContext) {
    let (view, cx) = desktop(cx);
    cx.update(|_, app| {
        view.update(app, |desktop, cx| {
            desktop.machines[0].reset_notice = Some(ResetNotice {
                notice_id: "backup".into(),
                backup_file: "catalog.backup.json".into(),
            });
            desktop.update.controller.phase = UpdatePhase::Applying("v2.0.0".into());
            cx.notify();
        })
    });
    cx.run_until_parked();
    let tab_bar = cx.debug_bounds("tab-bar").unwrap();
    assert_eq!(tab_bar.top(), px(30.));
    assert_eq!(tab_bar.bottom(), px(61.));
    let terminal = cx.debug_bounds("terminal").unwrap();
    assert_eq!(terminal.top(), px(91.));
    assert_eq!(cx.update(|_, app| view.read(app).layout.canvas.y), 91.);
    let pane = cx.debug_bounds(LEFT).unwrap();
    let body = cx.debug_bounds(LEFT_BODY).unwrap();
    assert_eq!(pane.top(), terminal.top());
    assert_eq!(body.top(), pane.top() + px(22.));
    assert_eq!(body.left(), pane.left() + px(2.));
    assert_eq!(body.right(), pane.right() - px(2.));
    assert_eq!(body.bottom(), pane.bottom() - px(1.));

    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.peek = Some(PeekState {
                host: "local".into(),
                room: "peek-test".into(),
                tab: d.room().unwrap().focused_tab().unwrap().metadata_copy(),
                claim: None,
            });
            cx.notify();
        })
    });
    cx.run_until_parked();
    // The background preview has the same inset in layout and rendering.
    let inset = cx.update(|_, app| view.read(app).scale.current.px(20.));
    let preview_top = cx.debug_bounds("child-peek-header").unwrap().bottom() + px(inset);
    assert_eq!(cx.update(|_, app| view.read(app).layout.canvas.y), f32::from(preview_top));
    assert_eq!(cx.debug_bounds("terminal").unwrap().top(), preview_top);
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.update.controller.phase = UpdatePhase::Idle;
            cx.notify();
        })
    });
    cx.run_until_parked();
    let terminal = cx.debug_bounds("terminal").unwrap();
    assert_eq!(terminal.top(), preview_top - px(30.));
    assert_eq!(cx.update(|_, app| view.read(app).layout.canvas.y), f32::from(terminal.top()));
    assert_eq!(cx.debug_bounds(LEFT_BODY).unwrap().top(), terminal.top());
}

#[gpui::test]
fn version_settings_progress_and_stop_sessions_confirmation_are_separate(cx: &mut TestAppContext) {
    use crate::tests::headless::click_settings_control;

    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.update.controller.phase = UpdatePhase::PendingHolderRestart("v2.0.0".into());
            assert!(d.open_update_modal(window, cx));
        })
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("settings-version-local").is_some());
    assert!(cx.debug_bounds("settings-update-local-status").is_some());
    assert!(cx.debug_bounds("settings-machine-status").is_some());
    assert!(cx.debug_bounds("settings-update-confirmation").is_none());

    click_settings_control(cx, "update-holder");
    assert!(cx.debug_bounds("settings-update-confirmation").is_some());
    cx.simulate_keystrokes("enter");
    cx.update(|_, app| {
        let d = view.read(app);
        let confirm = d
            .active_update_modal()
            .unwrap()
            .inline_confirm
            .as_ref()
            .unwrap();
        assert!(confirm.restart);
        assert_eq!(confirm.label, "Stop Sessions & Apply");
        assert!(d.update.controller.active_req_id.is_none());
    });

    // A request may already be in flight when a confirmation is rendered.
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.update.controller.active_req_id = Some(42);
            cx.notify();
        })
    });
    cx.run_until_parked();
    click_settings_control(cx, "update-confirm");
    cx.update(|_, app| {
        let d = view.read(app);
        assert_eq!(d.update.controller.active_req_id, Some(42));
        assert!(d.active_update_modal().unwrap().has_confirmation());
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|_, app| assert!(!view.read(app).active_update_modal().unwrap().has_confirmation()));
}

#[gpui::test]
fn version_settings_names_rollback_target_and_disables_scheduled_check(cx: &mut TestAppContext) {
    use crate::{tests::headless::click_settings_control};

    let (view, cx) = desktop(cx);
    cx.update(|window, app| {
        view.update(app, |d, cx| {
            d.update.controller.rollback_version = Some("0.0.1".into());
            d.update.schedule.on_quit = true;
            assert!(d.open_update_modal(window, cx));
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("update-check-now-disabled").is_some());
    assert!(cx.debug_bounds("update-check-now").is_none());
    click_settings_control(cx, "update-check-now-disabled");
    cx.update(|_, app| assert!(view.read(app).update.controller.active_req_id.is_none()));

    click_settings_control(cx, "settings-update-rollback");
    assert!(cx.debug_bounds("update-confirm-target:Local App").is_some());
    cx.simulate_keystrokes("escape");

    cx.update(|_, app| assert!(!view.read(app).active_update_modal().unwrap().has_confirmation()));
}

#[test]
fn check_command_respects_opt_out_before_touching_paths() {
    let mut state = super::UpdateState::default();
    state.controller.paths = Err(UpdateError::new(Code::InstallDirNotWritable, "offline"));
    state.controller.config.auto_check = AutoCheckPolicy::Off;
    assert!(state.begin_check(true).is_none());
    assert!(matches!(state.controller.phase, UpdatePhase::Idle));
    assert!(state.begin_check(false).is_none());
    assert!(
        matches!(state.controller.phase, UpdatePhase::Error(ref error) if error.code == Code::InstallDirNotWritable)
    );
}

#[derive(Default)]
struct MockUpdateHost {
    state: super::UpdateState,
    notice: Option<String>,
}

impl super::UpdateHost for MockUpdateHost {
    fn update_state(&self) -> &super::UpdateState {
        &self.state
    }
    fn update_state_mut(&mut self) -> &mut super::UpdateState {
        &mut self.state
    }
    fn ui_scale(&self) -> crate::UiScale {
        crate::UiScale::default()
    }
    fn active_host_id(&self) -> &str {
        "local"
    }
    fn machine(&self, _: &str) -> Option<&crate::MachineView> {
        None
    }
    fn active_update_modal(&self) -> Option<&UpdateModal> {
        None
    }
    fn active_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        None
    }
    fn any_update_modal_mut(&mut self) -> Option<&mut UpdateModal> {
        None
    }
    fn open_update_settings(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> bool {
        panic!("unrelated to quit")
    }
    fn close_update_settings(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) {
        panic!("unrelated to quit")
    }
    fn set_update_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
    }
    fn run_update<F: std::future::Future<Output = UpdateResult>>(
        &self,
        _: impl FnOnce() -> F + Send + 'static,
    ) -> u64 {
        panic!("quit must not start an update")
    }
}

#[test]
fn controller_defers_user_quit_but_not_restart_handoff() {
    let mut host = MockUpdateHost::default();
    assert!(!super::hold_update_quit(&mut host));
    assert!(host.notice.is_none());
    host.state.controller.phase = UpdatePhase::Applying("v2.0.0".into());
    assert!(super::hold_update_quit(&mut host));
    assert!(host.state.controller.quit_requested_during_apply);
    assert_eq!(
        host.notice.as_deref(),
        Some("The app will wait for the update to finish before quitting.")
    );
    host.state.controller.quitting_for_update_restart = true;
    host.notice = None;
    assert!(!super::hold_update_quit(&mut host));
    assert!(host.notice.is_none());
}

#[cfg(all(test, windows))]
#[test]
fn update_apply_windows_msi_reports_package_manager_error() {
    use super::apply::reject_managed_windows_install;
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".ddg-msi-managed"), []).unwrap();
    let error = reject_managed_windows_install(&install.path().join("ddg-native.exe")).unwrap_err();
    assert_eq!(error.code, Code::ManagedByPackageManager);
    assert!(error.message().contains("DDG MSI"));
}

#[cfg(target_os = "macos")]
#[test]
fn update_controller_helper_contract() {
    use super::apply::macos::helper_command;
    use std::path::Path;
    for (restart, relaunch) in [(false, false), (false, true), (true, true)] {
        let command = helper_command(
            "/app/ddg".into(),
            Path::new("/state/job file"),
            Path::new("/state"),
            42,
            ApplyPolicy {
                restart,
                relaunch,
                ..ApplyPolicy::INTERACTIVE
            },
        );
        let mut args = vec![
            "__update-apply-helper",
            "--job",
            "/state/job file",
            "--state-dir",
            "/state",
            "--parent-pid",
            "42",
        ];
        if restart {
            args.push("--restart-sessions");
        }
        if relaunch {
            args.push("--relaunch");
        }
        assert!(command.get_args().eq(args));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GITHUB_TOKEN" && value.is_none())
        );
    }
}
