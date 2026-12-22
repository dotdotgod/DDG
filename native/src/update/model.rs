use crate::MachineView;
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_transport::{ConnectionState, HostTransport};
use ddg_agents_update::{
    ApplyOutcome, UpdateError, UpdateErrorCode as Code,
    config::{AutoCheckPolicy, UpdateConfig},
    manager::{CheckOutcome, UpdatePaths},
    redact::redact_sensitive_text,
    release::validate_open_url,
    state::{AutoRolledBackNotice, ReleaseSummary},
    version::ReleaseTag,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Banner {
    Local,
    Available,
}

#[derive(Clone, Debug, Default)]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    UpdateAvailable(ReleaseSummary),
    Applying(String),
    PendingHolderRestart(String),
    AutoRolledBack(AutoRolledBackNotice),
    Error(ErrorCard),
}

pub struct UpdateController {
    pub current_version: String,
    pub config: UpdateConfig,
    pub rollback_version: Option<String>,
    pub phase: UpdatePhase,
    pub active_req_id: Option<u64>,
    pub dismissed_available_version: Option<String>,
    pub quit_requested_during_apply: bool,
    pub quitting_for_update_restart: bool,
    pub applying_guard: Arc<AtomicBool>,
    pub paths: Result<UpdatePaths, UpdateError>,
}

impl UpdateController {
    pub(super) fn new(paths: Result<UpdatePaths, UpdateError>) -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").into(),
            config: UpdateConfig::default(),
            rollback_version: None,
            phase: UpdatePhase::Idle,
            active_req_id: None,
            dismissed_available_version: None,
            quit_requested_during_apply: false,
            quitting_for_update_restart: false,
            applying_guard: Arc::default(),
            paths,
        }
    }
}

impl UpdateController {
    pub fn auto_check(&self) -> bool {
        self.config.auto_check == AutoCheckPolicy::On
    }

    pub fn can_check(&self, background: bool) -> bool {
        self.active_req_id.is_none()
            && !matches!(
                self.phase,
                UpdatePhase::AutoRolledBack(_) | UpdatePhase::PendingHolderRestart(_)
            )
            && (!background || self.auto_check())
    }

    pub fn is_applying(&self) -> bool {
        self.applying_guard.load(Ordering::Acquire)
            || matches!(self.phase, UpdatePhase::Applying(_))
    }

    pub fn banner(&self) -> Option<Banner> {
        if matches!(
            self.phase,
            UpdatePhase::Applying(_)
                | UpdatePhase::PendingHolderRestart(_)
                | UpdatePhase::AutoRolledBack(_)
        ) {
            Some(Banner::Local)
        } else if let UpdatePhase::UpdateAvailable(release) = &self.phase
            && self.dismissed_available_version.as_deref() != Some(&release.version)
        {
            Some(Banner::Available)
        } else {
            None
        }
    }

    pub fn dismiss_available(&mut self) {
        if let UpdatePhase::UpdateAvailable(release) = &self.phase {
            self.dismissed_available_version = Some(release.version.clone());
        }
    }

    pub fn finish_check(&mut self, outcome: Result<Option<CheckOutcome>, UpdateError>) {
        self.phase =
            match outcome {
                Ok(Some(CheckOutcome::UpdateAvailable(plan)))
                    if ReleaseTag::parse(&plan.release.tag).is_ok_and(|tag| {
                        ReleaseTag::parse(&self.current_version).is_ok_and(|current| {
                            tag.version().cmp_precedence(current.version()).is_gt()
                        })
                    }) =>
                {
                    UpdatePhase::UpdateAvailable(plan.release)
                }
                Ok(Some(CheckOutcome::UpToDate { .. } | CheckOutcome::UpdateAvailable(_))) => {
                    UpdatePhase::UpToDate
                }
                Ok(Some(CheckOutcome::FailedVersionBlocked { reason, .. })) => {
                    UpdatePhase::Error(error_card(Code::FailedVersionBlocked, &reason, None))
                }
                Ok(Some(CheckOutcome::RateLimited { reset_at, .. })) => UpdatePhase::Error(
                    error_card(Code::RateLimited, "GitHub rate limit reached.", reset_at),
                ),
                Ok(Some(CheckOutcome::Disabled) | None) => UpdatePhase::Idle,
                Err(error) => UpdatePhase::Error(card(&error)),
            };
    }

    pub fn finish_apply(&mut self, outcome: ApplyOutcome) -> bool {
        match outcome {
            ApplyOutcome::HandedOffToHelper { .. } => {
                self.quitting_for_update_restart = true;
                return true;
            }
            ApplyOutcome::PendingHolderRestart { to_version, .. } => {
                self.phase = UpdatePhase::PendingHolderRestart(to_version)
            }
            ApplyOutcome::AutoRolledBack {
                attempted_version,
                restored_version,
                reason,
            } => {
                self.phase = UpdatePhase::AutoRolledBack(AutoRolledBackNotice {
                    attempted_version,
                    restored_version,
                    reason,
                });
            }
            ApplyOutcome::Completed { .. } => self.phase = UpdatePhase::Idle,
        }
        false
    }
}

pub fn hold_quit(applying: bool, restarting: bool) -> bool {
    applying && !restarting
}

#[derive(Clone, Debug)]
pub struct ErrorCard {
    pub code: Code,
    pub title: &'static str,
    pub message: String,
    pub can_retry: bool,
    pub reset_at: Option<u64>,
    pub copy_hint: Option<&'static str>,
}

pub fn display_error(raw: &str) -> String {
    sanitize_display_text(&redact_sensitive_text(raw), 1200)
}

pub fn card(error: &UpdateError) -> ErrorCard {
    error_card(error.code, error.message(), None)
}

pub(super) fn error_card(code: Code, message: &str, reset_at: Option<u64>) -> ErrorCard {
    let (title, can_retry, rate_limit) = match code {
        Code::NetworkError => ("Network connection failed", true, false),
        Code::LockBusy => ("Another update is in progress", true, false),
        Code::RateLimited => ("GitHub rate limit", false, true),
        Code::UpdateDisabled => ("Updates are disabled", false, false),
        Code::InvalidRepo => ("Invalid release source", false, false),
        Code::DisallowedUrlOrHost => ("Address not allowed", false, false),
        Code::RedirectLimitExceeded => ("Redirect limit exceeded", false, false),
        Code::ResponseTooLarge => ("Response size limit exceeded", false, false),
        Code::AssetNotFound => ("Installer not found", false, false),
        Code::ManifestInvalid => ("Invalid release information", false, false),
        Code::ChecksumMismatch => ("File checksum mismatch", false, false),
        Code::SignatureInvalid => ("Release signature verification failed", false, false),
        Code::SignatureMissing => ("Release signature missing", false, false),
        Code::CodesignInvalid => ("App signature verification failed", false, false),
        Code::NotarizationInvalid => ("App notarization verification failed", false, false),
        Code::AppTranslocated => ("Run the app from its installed location", false, false),
        Code::InstallDirNotWritable => ("Install location is not writable", false, false),
        Code::ManagedByPackageManager => ("Update with your package manager", false, false),
        Code::InsufficientDiskSpace => ("Not enough disk space", false, false),
        Code::ArchiveUnsafe => ("Unsafe archive", false, false),
        Code::ConfirmationRequired => ("Confirmation required", false, false),
        Code::DowngradeDenied => ("Downgrade confirmation required", false, false),
        Code::SchemaIncompatibleDowngrade => (
            "Change blocked by an incompatible data schema",
            false,
            false,
        ),
        Code::HolderRestartRequired => ("Holder restart required", false, false),
        Code::FailedVersionBlocked => ("Automatic retry blocked for failed version", false, false),
        Code::LegacyMigrationRequired => ("Manual migration required", false, false),
        Code::RollbackUnavailable => ("No rollback backup available", false, false),
        Code::RollbackVerificationFailed => ("Rollback backup verification failed", false, false),
        Code::DaemonSwapFailedRolledBack => {
            ("Update failed · Rolled back automatically", false, false)
        }
        Code::DaemonSwapFailedRollbackFailed => ("Update and recovery failed", false, false),
        Code::ContainerUpdateUnsupported => ("Updates are unavailable for this installation", false, false),
        Code::ProtocolIncompatible => ("Incompatible protocol version", false, false),
        Code::HostSecurityBlocked => ("Blocked by host security policy", false, false),
    };
    let message = display_error(message);
    ErrorCard {
        code,
        title,
        can_retry,
        message: if rate_limit {
            message.replace('=', "")
        } else {
            message
        },
        reset_at: reset_at.filter(|_| rate_limit),
        copy_hint: rate_limit.then_some("GITHUB_TOKEN=<token> ddg update check"),
    }
}

pub fn open_url(url: &str) -> Result<(), UpdateError> {
    validate_open_url(url)
}

#[derive(Clone, Debug, Default)]
pub struct VersionInfo {
    pub app_version: Option<String>,
    pub terminal_server_version: Option<String>,
    #[cfg(target_os = "macos")]
    pub holder_protocol_version: Option<u32>,
    #[cfg(target_os = "macos")]
    pub active_pty_count: Option<u32>,
}

#[derive(Clone, Debug)]
pub enum Change {
    LocalApply { tag: String, repo: Option<String> },
    Rollback,
}

#[derive(Clone, Copy)]
pub(super) struct ApplyPolicy {
    pub restart: bool,
    pub downgrade: bool,
    pub relaunch: bool,
}
impl ApplyPolicy {
    pub const INTERACTIVE: Self = Self {
        restart: false,
        downgrade: false,
        relaunch: true,
    };
    pub const ON_QUIT: Self = Self {
        relaunch: false,
        ..Self::INTERACTIVE
    };
}

pub enum UpdateResult {
    Prepared(Result<super::apply::Prepared, UpdateError>),
    Check(Result<Option<CheckOutcome>, UpdateError>),
    Apply(
        Result<ApplyOutcome, UpdateError>,
        Option<super::apply::Prepared>,
    ),
}

impl UpdateResult {
    pub(super) fn applied(
        result: Result<ApplyOutcome, UpdateError>,
        prepared: Option<super::apply::Prepared>,
    ) -> Self {
        let retry = match &result {
            Err(error) => matches!(
                error.code,
                Code::LockBusy | Code::HolderRestartRequired | Code::NetworkError
            ),
            Ok(outcome) => matches!(outcome, ApplyOutcome::PendingHolderRestart { .. }),
        };
        Self::Apply(result, prepared.filter(|_| retry))
    }
}

pub(crate) fn storage(error: impl std::fmt::Display) -> UpdateError {
    UpdateError::new(Code::InstallDirNotWritable, error.to_string())
}

#[derive(Clone, Debug)]
pub(super) struct Confirmation {
    pub(super) change: Change,
    pub(super) restart: bool,
    pub(super) downgrade: bool,
    pub(super) label: &'static str,
}

#[derive(Default)]
pub struct UpdateModal {
    pub(super) inline_confirm: Option<Confirmation>,
    pub(super) copied_hint: bool,
}

impl UpdateModal {
    pub fn has_confirmation(&self) -> bool {
        self.inline_confirm.is_some()
    }
    pub fn cancel_confirmation(&mut self) {
        self.inline_confirm = None;
    }
}

pub enum BlockedCard {
    ProtocolIncompatible {
        title: String,
        action: &'static str,
        local_old: bool,
    },
}

impl BlockedCard {
    pub fn for_machine(machine: &MachineView) -> Option<Self> {
        let ConnectionState::ProtocolIncompatible {
            local_protocol,
            remote_protocol,
            remote_version,
            message,
        } = &machine.conn_state
        else {
            return None;
        };
        let remote_old = *remote_protocol != 0 && remote_protocol < local_protocol;
        let local_old = !remote_old || matches!(machine.profile.transport, HostTransport::Local { .. });
        let action = if local_old { "Check for Local Updates" } else { "View Versions" };
        let version = remote_version
            .as_ref()
            .map(|v| format!(" · Remote v{}", display_error(v)))
            .unwrap_or_default();
        Some(Self::ProtocolIncompatible {
            title: format!(
                "Incompatible protocol versions (remote p{remote_protocol} / local p{local_protocol}){version}\n{}",
                display_error(message)
            ),
            action,
            local_old,
        })
    }
}

pub(super) fn rolled_back(notice: &AutoRolledBackNotice) -> String {
    format!(
        "Could not apply v{} · Automatically rolled back to v{}",
        display_error(&notice.attempted_version),
        display_error(&notice.restored_version)
    )
}

pub(super) fn phase_text(phase: &UpdatePhase) -> String {
    match phase {
        UpdatePhase::Idle => "You can check for updates.".into(),
        UpdatePhase::Checking => "Checking for updates…".into(),
        UpdatePhase::UpToDate => "You're up to date.".into(),
        UpdatePhase::UpdateAvailable(release) => format!("v{} is available", release.version),
        UpdatePhase::Applying(version) => format!("Applying {version}…"),
        UpdatePhase::PendingHolderRestart(_) => {
            "Local host (Holder) restart required · Running sessions will be affected".into()
        }
        UpdatePhase::AutoRolledBack(notice) => rolled_back(notice),
        UpdatePhase::Error(error) => error.title.into(),
    }
}

pub(super) struct CheckCommand {
    pub(super) paths: UpdatePaths,
    pub(super) background: bool,
}

impl super::schedule::Schedule {
    pub(super) fn clear_download(&mut self) {
        self.on_quit = false;
        self.prepared = None;
        self.failure = None;
    }
}

impl super::UpdateState {
    /// Returns true when a refresh error should be shown alongside a retained download.
    pub(super) fn finish_check(
        &mut self,
        result: Result<Option<CheckOutcome>, UpdateError>,
    ) -> bool {
        // A skipped background check provides no new information about the release.
        if matches!(result, Ok(None)) && self.schedule.prepared.is_some() {
            return false;
        }
        let previous = std::mem::take(&mut self.controller.phase);
        self.controller.finish_check(result);
        match (&previous, &self.controller.phase) {
            (_, UpdatePhase::Error(e))
                if self.schedule.prepared.is_some()
                    && matches!(
                        e.code,
                        Code::NetworkError | Code::LockBusy | Code::RateLimited
                    ) =>
            {
                self.controller.phase = previous;
                return true;
            }
            (UpdatePhase::UpdateAvailable(a), UpdatePhase::UpdateAvailable(b))
                if a.tag == b.tag && a.repo == b.repo =>
            {
                ()
            }
            _ => self.schedule.clear_download(),
        }
        false
    }

    pub(super) fn begin_check(
        &mut self,
        background: bool,
    ) -> Option<CheckCommand> {
        if self.schedule.on_quit || !self.controller.can_check(background) {
            return None;
        }
        let paths = match self.controller.paths.clone() {
            Ok(paths) => paths,
            Err(error) => {
                self.controller.phase = UpdatePhase::Error(card(&error));
                return None;
            }
        };
        if self.schedule.prepared.is_none() {
            self.controller.phase = UpdatePhase::Checking;
        }
        self.last_local_change = None;
        Some(CheckCommand { paths, background })
    }
}

impl UpdateController {
    pub(super) fn request_quit(&mut self) -> bool {
        if !hold_quit(self.is_applying(), self.quitting_for_update_restart) {
            return false;
        }
        self.quit_requested_during_apply = true;
        true
    }
}
