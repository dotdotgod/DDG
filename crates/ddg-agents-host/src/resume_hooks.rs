//! Operator-managed linking. Hook installation does not grant resume eligibility.
use crate::paths::Paths;
use crate::resume_adapters::{Account, PROVIDERS};
use ddg_agents_proto::host::*;
#[cfg(not(unix))]
use std::io;
use std::{path::PathBuf, sync::Mutex};

#[cfg(unix)]
mod files;
#[cfg(unix)]
mod helper;
#[cfg(unix)]
mod install;
#[cfg(unix)]
pub(crate) use helper::run_helper;
#[cfg(not(unix))]
pub(crate) fn run_helper(_: &str) {}

// Also acquired by resume_policy_set, which may update the same consent.
pub(crate) static OPERATIONS: Mutex<()> = Mutex::new(());

pub(crate) struct Hooks {
    account: Option<Account>,
    #[cfg(unix)]
    helper: PathBuf,
    #[cfg(unix)]
    host: Option<PathBuf>,
}

impl Hooks {
    pub fn current(#[cfg(unix)] paths: &Paths, #[cfg(not(unix))] _paths: &Paths) -> Self {
        Self {
            account: Account::current(),
            #[cfg(unix)]
            helper: paths.state_dir.join("hooks/ddg-resume-hook.sh"),
            #[cfg(unix)]
            host: std::env::current_exe().ok(),
        }
    }

    pub fn status(&self, consent: &ResumeHookConsent) -> ResumeHooksStatusResult {
        self.result(consent, Default::default())
    }

    fn result(
        &self,
        consent: &ResumeHookConsent,
        overrides: std::collections::BTreeMap<&str, (ResumeHookState, &'static str)>,
    ) -> ResumeHooksStatusResult {
        ResumeHooksStatusResult {
            auto_link_future_detected: consent.auto_link_future_detected,
            providers: PROVIDERS
                .iter()
                .map(|&(id, bin)| {
                    let (state, reason) = if let Some(&(state, reason)) = overrides.get(id) {
                        (state, Some(reason))
                    } else {
                        match self.installed(id) {
                            Ok(true) => (ResumeHookState::Installed, None),
                            Ok(false) if self.binary(bin).is_none() => {
                                (ResumeHookState::BinaryNotFound, Some("binary_not_found"))
                            }
                            Ok(false) => (ResumeHookState::NotInstalled, None),
                            Err(_) => (
                                ResumeHookState::Conflict,
                                Some("hook_configuration_conflict"),
                            ),
                        }
                    };
                    ResumeHookProviderStatus {
                        provider: id.into(),
                        state,
                        approved: consent.approved_providers.iter().any(|p| p == id),
                        supports_auto_resume: true,
                        reason: reason.map(str::to_owned),
                    }
                })
                .collect(),
        }
    }

    fn binary(&self, bin: &str) -> Option<PathBuf> {
        self.account.as_ref()?.executable(bin)
    }

    pub fn select(
        &self,
        requested: &[String],
        uninstall: bool,
    ) -> Vec<(&'static str, &'static str)> {
        PROVIDERS
            .iter()
            .copied()
            .filter(|&(id, bin)| {
                if !requested.is_empty() {
                    requested.iter().any(|p| p == id)
                } else if uninstall {
                    self.owned(id).is_ok_and(|owned| owned)
                } else {
                    self.binary(bin).is_some()
                }
            })
            .collect()
    }

    pub fn install(
        &self,
        providers: &[(&str, &str)],
        before: &ResumeHookConsent,
        after: &ResumeHookConsent,
        grant: bool,
    ) -> ResumeHooksStatusResult {
        let mut overrides = std::collections::BTreeMap::new();
        for &(id, bin) in providers {
            if !grant
                && !before.auto_link_future_detected
                && !before.approved_providers.iter().any(|p| p == id)
            {
                // Do not even probe a binary before approval.
                if self.installed(id) == Ok(false) {
                    overrides.insert(id, (ResumeHookState::NotInstalled, "hook_consent_required"));
                }
                continue;
            }
            let error = match self.binary(bin) {
                None => Some((ResumeHookState::BinaryNotFound, "binary_not_found")),
                Some(bin) if !self.version_supported(id, &bin) => {
                    Some((ResumeHookState::Conflict, "unsupported_hook_environment"))
                }
                Some(_) => self
                    .change(id, true)
                    .err()
                    .map(|_| (ResumeHookState::Conflict, "hook_configuration_conflict")),
            };
            if let Some(error) = error {
                overrides.insert(id, error);
            }
        }
        self.result(after, overrides)
    }

    pub fn uninstall(
        &self,
        providers: &[(&str, &str)],
        consent: &ResumeHookConsent,
        all: bool,
    ) -> ResumeHooksStatusResult {
        #[cfg(not(unix))]
        let _ = all;
        let mut overrides = std::collections::BTreeMap::new();
        for &(id, _) in providers {
            if self.change(id, false).is_err() {
                overrides.insert(
                    id,
                    (ResumeHookState::Conflict, "hook_configuration_conflict"),
                );
            }
        }
        #[cfg(unix)]
        if (all || providers.iter().any(|(id, _)| matches!(*id, "antigravity" | "claude-code" | "codex")))
            && self.clean_helper().is_err()
        {
            for &(id, _) in PROVIDERS.iter().filter(|(id, _)| {
                !matches!(*id, "pi" | "opencode") && (all || providers.iter().any(|(p, _)| p == id))
            }) {
                overrides
                    .entry(id)
                    .or_insert((ResumeHookState::Conflict, "hook_configuration_conflict"));
            }
        }
        self.result(consent, overrides)
    }

    #[cfg(not(unix))]
    fn owned(&self, _: &str) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(not(unix))]
    fn installed(&self, _: &str) -> Result<bool, ()> {
        Err(())
    }
    #[cfg(not(unix))]
    fn change(&self, _: &str, _: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    #[cfg(not(unix))]
    fn version_supported(&self, _: &str, _: &std::path::Path) -> bool {
        false
    }
}
