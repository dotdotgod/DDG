use super::{
    UpdateHost,
    model::{
        Change, CheckCommand, Confirmation, UpdateController, UpdatePhase, UpdateResult, card,
        display_error,
    },
};
use ddg_agents_transport::HostTransport;
use ddg_agents_update::{
    ApplyOutcome, UpdateError, UpdateErrorCode as Code,
    manager::{UpdateManager, UpdatePaths},
    state::{AutoRolledBackNotice, UpdateStateStore},
    version::ReleaseTag,
};
use gpui::{Context, Window};
use std::sync::atomic::Ordering;

pub(crate) fn open_update_modal<H: UpdateHost>(
    host: &mut H,
    guide: bool,
    window: &mut Window,
    cx: &mut Context<H>,
) -> bool {
    if !host.open_update_settings(window, cx) {
        return false;
    }
    if let Some(modal) = host.active_update_modal_mut() {
        modal.container_guide_expanded |= guide;
    }
    true
}

pub(crate) fn close_update_modal<H: UpdateHost>(
    host: &mut H,
    window: &mut Window,
    cx: &mut Context<H>,
) {
    host.close_update_settings(window, cx);
}

pub(crate) fn check_updates<H: UpdateHost>(host: &mut H, background: bool) {
    let machine_installing = host.machine_installing();
    let Some(CheckCommand { paths, background }) = host
        .update_state_mut()
        .begin_check(background, machine_installing)
    else {
        return;
    };
    let req_id = host.run_update(None, move || async move {
        UpdateResult::Check(
            UpdateManager::new(paths)
                .check_for_updates(background)
                .await,
        )
    });
    host.update_state_mut().controller.active_req_id = Some(req_id);
}

pub(crate) fn configure_update<H: UpdateHost>(
    host: &mut H,
    edit: impl FnOnce(&mut ddg_agents_update::config::UpdateConfig),
    check: bool,
) {
    if host.update_state().controller.active_req_id.is_some() {
        return;
    }
    let mut config = host.update_state().controller.config.clone();
    edit(&mut config);
    match host
        .update_state()
        .controller
        .paths
        .clone()
        .and_then(|paths| UpdateManager::new(paths).save_config(&config))
    {
        Ok(()) => {
            let source_changed = host.update_state_mut().controller.config.channel
                != config.channel
                || host.update_state_mut().controller.config.repo != config.repo;
            host.update_state_mut().controller.config = config;
            if let Some(modal) = host.any_update_modal_mut() {
                modal.cancel_confirmation();
            }
            if check {
                if source_changed
                    && matches!(
                        host.update_state_mut().controller.phase,
                        UpdatePhase::UpdateAvailable(_)
                    )
                {
                    host.update_state_mut().controller.phase = UpdatePhase::Idle;
                }
                check_updates(host, true);
            }
        }
        Err(error) => host.update_state_mut().controller.phase = UpdatePhase::Error(card(&error)),
    }
}

pub(crate) fn hold_update_quit<H: UpdateHost>(host: &mut H) -> bool {
    if !host.update_state_mut().controller.request_quit() {
        return false;
    }
    host.set_update_notice(Some(
        "The app will wait for the update to finish before quitting.".into(),
    ));
    true
}

pub(crate) fn confirm_change<H: UpdateHost>(host: &mut H, confirmation: Confirmation) {
    if let Some(modal) = host.active_update_modal_mut() {
        modal.inline_confirm = Some(confirmation);
    }
}

pub(crate) fn request_rollback<H: UpdateHost>(host: &mut H, target: Option<String>) {
    confirm_change(
        host,
        Confirmation {
            target,
            change: Change::Rollback,
            restart: false,
            downgrade: false,
            label: "Roll Back to Previous Version",
        },
    );
}

pub(crate) fn run_change<H: UpdateHost>(
    host: &mut H,
    target: Option<String>,
    change: Change,
    restart: bool,
    downgrade: bool,
) {
    let (profile, version) = if let Some(id) = &target {
        let Some(machine) = host.machine(id).filter(|m| {
            m.install_req_id.is_none()
                && m.remote_update.req_id.is_none()
                && matches!(m.profile.transport, HostTransport::Ssh { .. })
        }) else {
            return;
        };
        (
            Some(machine.profile.clone()),
            machine.remote_update.version.clone(),
        )
    } else {
        if host.update_state().controller.active_req_id.is_some() {
            return;
        }
        let info = host
            .machine("local")
            .filter(|m| {
                matches!(
                    m.profile.transport,
                    HostTransport::Local { sock_path: None }
                )
            })
            .map(|m| m.remote_update.version.clone())
            .unwrap_or_default();
        (None, info)
    };
    let paths = match host.update_state().controller.paths.clone() {
        Ok(paths) => paths,
        Err(error) => {
            host.update_state_mut().controller.phase = UpdatePhase::Error(card(&error));
            return;
        }
    };
    if let Some(modal) = host.any_update_modal_mut() {
        modal.cancel_confirmation();
    }
    let label = match &change {
        Change::LocalApply { tag, .. } => tag.clone(),
        Change::ApplyRemote => "Update Remote Host".into(),
        Change::Rollback => "Previous Version".into(),
    };
    let operation = change.clone();
    if target.is_none() {
        host.update_state_mut()
            .controller
            .applying_guard
            .store(true, Ordering::Release);
    }
    let applying = target
        .is_none()
        .then(|| host.update_state_mut().controller.applying_guard.clone());
    let req_id = host.run_update(target.clone(), move || async move {
        let result =
            super::apply::apply(paths, profile, version, operation, restart, downgrade).await;
        if let Some(applying) = applying {
            applying.store(false, Ordering::Release);
        }
        UpdateResult::Apply(result)
    });
    if let Some(id) = target {
        if let Some(machine) = host.machine_mut(&id) {
            machine.remote_update.req_id = Some(req_id);
            machine.remote_update.phase = UpdatePhase::Applying(label);
            machine.remote_update.last_change = Some(change);
        }
    } else {
        host.update_state_mut().controller.phase = UpdatePhase::Applying(label);
        host.update_state_mut().controller.active_req_id = Some(req_id);
        host.update_state_mut().last_local_change = Some(change);
    }
}

pub(crate) fn finish_update<H: UpdateHost>(
    host: &mut H,
    req_id: u64,
    target: Option<String>,
    result: UpdateResult,
    cx: &mut Context<H>,
) {
    let last_change = if let Some(id) = &target {
        let Some(machine) = host
            .machine_mut(id)
            .filter(|m| m.remote_update.req_id == Some(req_id))
        else {
            return;
        };
        machine.remote_update.req_id = None;
        machine.remote_update.last_change.clone()
    } else {
        if host.update_state_mut().controller.active_req_id != Some(req_id) {
            return;
        }
        host.update_state_mut().controller.active_req_id = None;
        host.update_state_mut()
            .controller
            .applying_guard
            .store(false, Ordering::Release);
        host.update_state_mut().last_local_change.clone()
    };
    let result = match result {
        UpdateResult::Check(result) => {
            host.update_state_mut().controller.finish_check(result);
            return;
        }
        UpdateResult::Apply(result) => result,
    };
    let result = match result {
        Ok(ApplyOutcome::PendingHolderRestart { to_version, .. }) => {
            if target.is_none() {
                host.update_state_mut().controller.phase =
                    UpdatePhase::PendingHolderRestart(to_version);
            }
            Err(UpdateError::new(
                Code::HolderRestartRequired,
                "Confirmation is required to stop running sessions.",
            ))
        }
        other => other,
    };
    if let Err(error) = &result
        && let Some(change) = last_change
    {
        let restart = error.code == Code::HolderRestartRequired;
        let downgrade = error.code == Code::DowngradeDenied;
        if (restart || downgrade) && target.as_ref().is_none_or(|id| id == host.active_host_id()) {
            confirm_change(
                host,
                Confirmation {
                    target: target.clone(),
                    change,
                    restart,
                    downgrade,
                    label: if restart {
                        "Stop Sessions & Apply"
                    } else {
                        "Apply Downgrade"
                    },
                },
            );
        }
    }
    if let Some(id) = target {
        if let Some(machine) = host.machine_mut(&id) {
            let reconnect = matches!(
                result,
                Ok(ApplyOutcome::Completed { .. } | ApplyOutcome::AutoRolledBack { .. })
            );
            machine.remote_update.phase = match result {
                Ok(ApplyOutcome::AutoRolledBack {
                    attempted_version,
                    restored_version,
                    reason,
                }) => UpdatePhase::AutoRolledBack(AutoRolledBackNotice {
                    attempted_version,
                    restored_version,
                    reason,
                }),
                Ok(_) => UpdatePhase::UpToDate,
                Err(error) => UpdatePhase::Error(card(&error)),
            };
            if reconnect {
                let profile = machine.profile.clone();
                host.reconnect_updated_machine(profile);
            }
        }
    } else {
        let wanted_quit = std::mem::take(
            &mut host
                .update_state_mut()
                .controller
                .quit_requested_during_apply,
        );
        if wanted_quit {
            host.set_update_notice(None);
        }
        match result {
            Ok(outcome) => {
                if host.update_state_mut().controller.finish_apply(outcome) {
                    cx.quit();
                } else {
                    let _ = load(&mut host.update_state_mut().controller);
                    host.set_update_notice(Some(
                        "Rollback complete. Reopen the app to use the restored version.".into(),
                    ));
                    if wanted_quit {
                        cx.quit();
                    }
                }
            }
            Err(error) if error.code == Code::HolderRestartRequired => {
                let version = match &host.update_state().last_local_change {
                    Some(Change::LocalApply { tag, .. }) => tag.clone(),
                    _ => String::new(),
                };
                host.update_state_mut().controller.phase =
                    UpdatePhase::PendingHolderRestart(version);
            }
            Err(error) => {
                host.update_state_mut().controller.phase = UpdatePhase::Error(card(&error))
            }
        }
    }
}

pub(crate) fn acknowledge_update_rollback<H: UpdateHost>(host: &mut H) {
    match acknowledge_rollback(&mut host.update_state_mut().controller) {
        Ok(()) => check_updates(host, true),
        Err(error) => host.set_update_notice(Some(display_error(error.message()))),
    }
}

pub(crate) fn start<H: UpdateHost>(host: &mut H) {
    match load(&mut host.update_state_mut().controller) {
        Ok(()) => check_updates(host, true),
        Err(error) => host.update_state_mut().controller.phase = UpdatePhase::Error(card(&error)),
    }
}

impl Default for UpdateController {
    fn default() -> Self {
        Self::new(UpdatePaths::from_environment())
    }
}

fn load(state: &mut UpdateController) -> Result<(), UpdateError> {
    let paths = state.paths.clone()?;
    let manager = UpdateManager::new(paths.clone());
    state.config = manager.load_config()?;
    let stored = manager.load_state()?;
    state.rollback_version = rollback_version(&paths);
    if let Some(notice) = stored.auto_rolled_back {
        state.phase = UpdatePhase::AutoRolledBack(notice);
    } else if let Some(pending) = stored.pending_holder_restart {
        state.phase = UpdatePhase::PendingHolderRestart(pending.to_version);
    }
    Ok(())
}

fn acknowledge_rollback(state: &mut UpdateController) -> Result<(), UpdateError> {
    UpdateStateStore::new(state.paths.clone()?.state_dir).update(|state| {
        state.auto_rolled_back = None;
        Ok(())
    })?;
    state.phase = UpdatePhase::Idle;
    Ok(())
}

fn rollback_version(paths: &UpdatePaths) -> Option<String> {
    let state = ddg_agents_update::manager::recorded_state(&paths.state_dir).ok()?;
    ddg_agents_update::rollback::reject_legacy_rollback(
        &paths.rollback_dir(),
        state.as_ref().and_then(|s| s.rollback.as_ref()),
        "local",
        "DDG",
    )
    .ok()?;
    if cfg!(target_os = "macos")
        && std::env::current_exe()
            .ok()
            .as_deref()
            .and_then(enclosing_app)
            .is_some()
    {
        let raw = std::fs::read(paths.state_dir.join("app-rollback.json")).ok()?;
        #[derive(serde::Deserialize)]
        struct Backup {
            record: ddg_agents_update::rollback::RollbackRecord,
        }
        let record = serde_json::from_slice::<Backup>(&raw).ok()?.record;
        return Some(
            ReleaseTag::parse(&record.version)
                .ok()?
                .version()
                .to_string(),
        );
    }
    state?.rollback.map(|r| r.version)
}

pub(crate) fn enclosing_app(path: &std::path::Path) -> Option<&std::path::Path> {
    path.ancestors().find(|p| {
        p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    })
}
