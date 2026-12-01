//! Agent resume v1 wire contracts. Authorization and launch guards are enforced by the host.

use super::{RoomId, TabId, TabRecord};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeAvailability {
    Ready,
    ManualPickerOnly,
    Stale,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabResumeSummary {
    /// Verified provider label, never caller-supplied binding data.
    pub provider: String,
    pub availability: ResumeAvailability,
    pub binding_rev: u64,
    #[serde(default)]
    pub auto_resume_excluded: bool,
    /// Host-generated reason, never a provider error, ID or path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentLaunchMode {
    Direct,
    InteractiveShell,
}

/// Private, same-host bridge request. Only the token identifies the target run.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionBindAgentParams {
    pub session_token: String,
    pub provider: String,
    pub conversation_id: String,
    pub canonical_cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_scope: Option<String>,
    pub launch_mode: AgentLaunchMode,
    pub invocation_nonce: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionBindAgentResult {
    pub resume: TabResumeSummary,
}

/// Private, same-host bridge request. Only the token identifies the target run.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionUnbindAgentParams {
    pub session_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_nonce: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionUnbindAgentResult {
    pub unbound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeTrigger {
    Manual,
    NativeBatch,
    LazyOnSelect,
}

/// Operator-only. Unlike restart, this may only start a stopped-after-reboot tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabResumeParams {
    pub tab_id: TabId,
    pub expected_run_generation: u64,
    pub expected_binding_rev: u64,
    pub cols: u16,
    pub rows: u16,
    pub default_size: bool,
    /// A trigger is intent, not proof of eligibility or authorization.
    pub trigger: ResumeTrigger,
    /// Automatic triggers must match the host's verified reboot epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_epoch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabResumeResult {
    // The updated tab retains its original executor, not the private resume command.
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoverySnapshotParams {}

/// Pair of revisions captured for a displayed tab. Recheck both before launch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoveryTarget {
    pub tab_id: TabId,
    pub expected_run_generation: u64,
    pub expected_binding_rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryCandidate {
    pub tab_id: TabId,
    pub room_id: RoomId,
    pub run_generation: u64,
    /// Absent for unbound tabs shown in the manual selection section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<TabResumeSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoverySnapshotResult {
    pub host_id: String,
    /// Absent when host reboot cannot be verified (not a recoverable epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_epoch: Option<String>,
    pub cancelled: bool,
    pub policy: ResumePolicy,
    pub candidates: Vec<RecoveryCandidate>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStartIntent {
    #[default]
    Countdown,
    OperatorClick,
}

impl RecoveryStartIntent {
    fn is_countdown(&self) -> bool {
        *self == Self::Countdown
    }
}

/// Operator-only Native batch submission after displaying a recovery snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoveryStartParams {
    pub recovery_epoch: String,
    /// Omit countdown on the wire so older hosts with strict request schemas still accept it.
    #[serde(default, skip_serializing_if = "RecoveryStartIntent::is_countdown")]
    pub intent: RecoveryStartIntent,
    /// Only the selected displayed targets; an empty list never means all tabs.
    pub targets: Vec<RecoveryTarget>,
    pub cols: u16,
    pub rows: u16,
    pub default_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryStartResult {
    /// Accepted for the queue, not a guarantee of launch.
    pub queued_tab_ids: Vec<TabId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecoveryCancelParams {
    pub recovery_epoch: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryCancelResult {
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSetResumeExcludedParams {
    pub tab_id: TabId,
    pub expected_run_generation: u64,
    pub expected_binding_rev: u64,
    pub auto_resume_excluded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabSetResumeExcludedResult {
    pub resume: TabResumeSummary,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumePolicy {
    #[default]
    DefaultNativeBatch,
    LazyOnSelect,
    Off,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHookConsent {
    /// Built-in providers explicitly approved on this host and OS user.
    pub approved_providers: Vec<String>,
    pub auto_link_future_detected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumePolicyGetParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResumePolicyGetResult {
    pub policy: ResumePolicy,
    pub hook_consent: ResumeHookConsent,
    pub remote_auto_resume_approved: bool,
}

/// Patch the connected host and OS user only; omitted fields stay unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumePolicySetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<ResumePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_consent: Option<ResumeHookConsent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_auto_resume_approved: Option<bool>,
}

pub type ResumePolicySetResult = ResumePolicyGetResult;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResumeHookState {
    NotInstalled,
    Installed,
    Conflict,
    ManualPickerOnly,
    BinaryNotFound,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHookProviderStatus {
    /// Built-in provider ID, not a binary or settings path.
    pub provider: String,
    pub state: ResumeHookState,
    pub approved: bool,
    pub supports_auto_resume: bool,
    /// Host-generated reason; never a raw provider error, private path, config or secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Operator-only. Read hook status for the connected host and OS user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHooksStatusParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHooksStatusResult {
    pub auto_link_future_detected: bool,
    pub providers: Vec<ResumeHookProviderStatus>,
}

/// Operator-only. Install hooks for the selected providers, subject to consent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHooksInstallParams {
    pub providers: Vec<String>,
    pub grant_consent: bool,
    /// Omission leaves the connected host's setting unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_link_future_detected: Option<bool>,
}

pub type ResumeHooksInstallResult = ResumeHooksStatusResult;

/// Operator-only. Remove only DDG-managed hooks for the selected providers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeHooksUninstallParams {
    pub providers: Vec<String>,
    pub revoke_consent: bool,
}

pub type ResumeHooksUninstallResult = ResumeHooksStatusResult;

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
