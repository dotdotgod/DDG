//! Private policy and attempt ledger. The host and verified epoch scope both keys.
use crate::{paths, resume_store::{Binding, invalid, read_private, valid_consent, write_private}};
use ddg_agents_proto::host::{RecoveryStartIntent, ResumeHookConsent, ResumePolicy, ResumePolicyGetResult, ResumeTrigger, TabRecord, TabResumeParams};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, io, path::Path};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct RecoveryState {
    host_id: String,
    observed_boot: Option<String>,
    epoch: Option<String>,
    #[serde(skip)]
    boot_verified: bool,
    pub cancelled: bool,
    #[serde(default)]
    pub broken: bool,
    #[serde(default)]
    outstanding: usize,
    #[serde(default)]
    stopped_at_boot: BTreeSet<(String, u64)>,
    #[serde(default)]
    attempted_tabs: BTreeSet<(String, u64, u64)>,
    #[serde(default)]
    attempted_conversations: BTreeSet<String>,
    pub settings: ResumePolicyGetResult,
}

impl RecoveryState {
    pub fn load(path: &Path, host_id: &str) -> io::Result<Self> {
        let mut state = read_private::<Self>(path)?.unwrap_or_else(|| Self::new(host_id));
        if state.host_id != host_id || !valid_consent(&state.settings.hook_consent) {
            return Err(invalid());
        }
        // A daemon that disappeared mid-launch cannot know whether Core started it.
        state.broken |= state.outstanding != 0;
        state.outstanding = 0;
        Ok(state)
    }

    pub fn new(host_id: &str) -> Self {
        Self {
            host_id: host_id.into(),
            observed_boot: None,
            epoch: None,
            boot_verified: false,
            cancelled: false,
            broken: false,
            outstanding: 0,
            stopped_at_boot: BTreeSet::new(),
            attempted_tabs: BTreeSet::new(),
            attempted_conversations: BTreeSet::new(),
            settings: ResumePolicyGetResult {
                policy: ResumePolicy::default(),
                hook_consent: ResumeHookConsent::default(),
                remote_auto_resume_approved: false,
            },
        }
    }

    pub fn observe_boot(&mut self, boot: Option<String>) -> bool {
        self.boot_verified = boot.is_some();
        let Some(boot) = boot else { return false };
        if self.observed_boot.as_ref() != Some(&boot) {
            self.epoch = self.observed_boot.as_ref().map(|_| paths::random_hex());
            self.cancelled = false;
            self.broken = false;
            self.outstanding = 0;
            self.stopped_at_boot.clear();
            self.attempted_tabs.clear();
            self.attempted_conversations.clear();
            self.observed_boot = Some(boot);
            return self.epoch.is_some();
        }
        false
    }

    pub fn record_stopped(&mut self, tab: &TabRecord) {
        self.stopped_at_boot.insert((tab.id.clone(), tab.run_generation));
    }

    pub fn stopped_at_boot(&self, tab: &TabRecord) -> bool {
        self.stopped_at_boot.contains(&(tab.id.clone(), tab.run_generation))
    }

    pub fn epoch(&self) -> Option<&str> {
        self.epoch.as_deref().filter(|_| self.boot_verified)
    }

    pub fn allows(
        &self, trigger: ResumeTrigger, remote: bool, intent: Option<RecoveryStartIntent>,
    ) -> bool {
        let clicked_batch = trigger == ResumeTrigger::NativeBatch
            && intent == Some(RecoveryStartIntent::OperatorClick);
        (!remote || clicked_batch || self.settings.remote_auto_resume_approved)
            && matches!((self.settings.policy, trigger),
                (ResumePolicy::DefaultNativeBatch, ResumeTrigger::NativeBatch)
                    | (ResumePolicy::LazyOnSelect, ResumeTrigger::LazyOnSelect))
    }

    pub fn attempted_target(&self, p: &TabResumeParams) -> bool {
        self.attempted_tabs.contains(&(p.tab_id.clone(), p.expected_run_generation, p.expected_binding_rev))
    }

    pub fn attempted_conversation(&self, binding: &Binding) -> bool {
        self.attempted_conversations.contains(&conversation_key(binding))
    }

    pub fn begin(&mut self, tab: &TabRecord, binding: &Binding) {
        self.attempted_tabs.insert((tab.id.clone(), tab.run_generation, binding.rev));
        self.attempted_conversations.insert(conversation_key(binding));
        self.outstanding += 1;
    }

    pub fn finish(&mut self, success: bool) {
        self.outstanding -= 1;
        self.broken |= !success;
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_private(path, self)
    }
}

pub(crate) fn boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    #[cfg(target_os = "macos")]
    let value = {
        let result = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.bootsessionuuid"])
            .output()
            .ok()?;
        if !result.status.success() {
            return None;
        }
        String::from_utf8(result.stdout).ok()?
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return None;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let value = value.trim();
        (value.len() == 36
            && value.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            }))
        .then(|| value.to_ascii_lowercase())
    }
}

// The accepted remote transports all use the ddg-host stdio proxy. Don't
// infer local approval from hello's caller-controlled client ID. Unknown
// peer images also require opt-in. Transport pinning remains client-side.
pub(crate) fn proxy_peer(peer: Option<ddg_agents_os::ipc::PeerCred>) -> bool {
    let Some(pid) = peer.and_then(|p| p.pid) else { return true };
    let Some(path) = peer_executable(pid) else { return true };
    let Some(host) = std::env::current_exe().ok() else { return true };
    path == host || path.file_name().is_none_or(|name| name == "ddg-host" || name == "ddg-host.exe")
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_executable(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(target_os = "macos")]
pub(crate) fn peer_executable(pid: u32) -> Option<std::path::PathBuf> {
    use std::{ffi::CStr, os::unix::ffi::OsStrExt};
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid.try_into().ok()?, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 { return None; }
    let name = CStr::from_bytes_until_nul(&buf).ok()?;
    Some(std::ffi::OsStr::from_bytes(name.to_bytes()).into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn peer_executable(_: u32) -> Option<std::path::PathBuf> { None }

fn conversation_key(binding: &Binding) -> String {
    // Neither raw provider IDs nor argv belong in policy, audit, or responses.
    let key = format!("{}\0{}", binding.provider, binding.conversation_id);
    crate::plugin_store::sha256(key.as_bytes())
}
