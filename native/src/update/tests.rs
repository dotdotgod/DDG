use super::model::*;
use crate::{
    PeekState, ResetNotice,
    tests::headless::{LEFT, LEFT_BODY, desktop},
    ui_scale::ZoomAction,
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
    assert_eq!(local.banner(true, false), Some(Banner::Remote));
    assert_eq!(local.banner(true, true), Some(Banner::Available));
    local.dismiss_available();
    assert_eq!(local.banner(true, true), None);
    assert_eq!(
        UpdateController::default().dismissed_available_version,
        None
    );
    local.phase = UpdatePhase::Applying("2.0.0".into());
    assert_eq!(local.banner(true, false), Some(Banner::Local));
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
        assert_eq!(controller.banner(false, false), None);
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
        assert_eq!(controller.banner(true, false), Some(Banner::Local));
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
fn container_template_is_copy_only_and_single_line() {
    assert_eq!(
        container_update_command("image\n\r\u{202e}\u{2028}\u{2029}'x", "v1\t"),
        "docker pull -- 'image'\\''x:v1'"
    );
}

#[test]
fn key_routing_update_modal_priority_and_enter_trap() {
    use crate::{Desktop, KeyRoute};
    let zoom = Some(ZoomAction::Reset);
    assert_eq!(
        Desktop::route_key(zoom, Some(true), true, false, true, true, "escape"),
        KeyRoute::Zoom(ZoomAction::Reset)
    );
    assert_eq!(
        Desktop::route_key(None, Some(true), true, false, true, true, "enter"),
        KeyRoute::UpdateTrap
    );
    assert_eq!(
        Desktop::route_key(None, Some(true), true, false, true, true, "escape"),
        KeyRoute::UpdateCancel
    );
    assert_eq!(
        Desktop::route_key(None, Some(false), true, false, true, true, "escape"),
        KeyRoute::UpdateClose
    );
    assert_eq!(
        Desktop::route_key(None, None, true, false, true, true, "escape"),
        KeyRoute::Machine
    );
    assert_eq!(
        Desktop::route_key(None, None, false, false, true, true, "escape"),
        KeyRoute::Rename
    );
    assert_eq!(
        Desktop::route_key(None, None, false, false, false, true, "escape"),
        KeyRoute::ResetNotice
    );
    assert_eq!(
        Desktop::route_key(None, None, false, true, false, false, "enter"),
        KeyRoute::Settings
    );
    assert_eq!(
        Desktop::route_key(None, None, false, false, false, false, "escape"),
        KeyRoute::Terminal
    );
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
    // Only the update and Peek banners contribute when normal tabs are hidden.
    assert_eq!(cx.update(|_, app| view.read(app).layout.canvas.y), 84.);
    assert_eq!(cx.debug_bounds("terminal").unwrap().top(), px(84.));
    cx.update(|_, app| {
        view.update(app, |d, cx| {
            d.update.controller.phase = UpdatePhase::Idle;
            cx.notify();
        })
    });
    cx.run_until_parked();
    let terminal = cx.debug_bounds("terminal").unwrap();
    assert_eq!(terminal.top(), px(54.));
    assert_eq!(cx.update(|_, app| view.read(app).layout.canvas.y), 54.);
    assert_eq!(cx.debug_bounds(LEFT_BODY).unwrap().top(), terminal.top());
}

#[test]
fn check_command_respects_installation_and_opt_out_before_touching_paths() {
    let mut state = super::UpdateState::default();
    state.controller.paths = Err(UpdateError::new(Code::InstallDirNotWritable, "offline"));
    state.controller.config.auto_check = AutoCheckPolicy::Off;
    assert!(state.begin_check(false, true).is_none());
    assert!(state.begin_check(true, false).is_none());
    assert!(matches!(state.controller.phase, UpdatePhase::Idle));
    assert!(state.begin_check(false, false).is_none());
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
    fn machine_mut(&mut self, _: &str) -> Option<&mut crate::MachineView> {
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
    fn machine_installing(&self) -> bool {
        false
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
        _: Option<String>,
        _: impl FnOnce() -> F + Send + 'static,
    ) -> u64 {
        panic!("quit must not start an update")
    }
    fn reconnect_updated_machine(&mut self, _: crate::HostProfile) {
        panic!("quit must not reconnect")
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
    for restart in [false, true] {
        let command = helper_command(
            "/app/ddg".into(),
            Path::new("/state/job file"),
            Path::new("/state"),
            42,
            restart,
        );
        let mut args = vec![
            "__update-apply-helper",
            "--job",
            "/state/job file",
            "--state-dir",
            "/state",
            "--parent-pid",
            "42",
            "--relaunch",
        ];
        if restart {
            args.push("--restart-sessions");
        }
        assert!(command.get_args().eq(args));
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "GITHUB_TOKEN" && value.is_none())
        );
    }
}
