//! Host/account-private resume authority. Never serialize these records to RPCs.

use crate::paths;
use ddg_agents_proto::host::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{self, Read},
    path::Path,
};

const MAX_BYTES: u64 = 2 << 20;
const MAX_TABS: usize = 4096;
const MAX_FIELD: usize = 4096;

pub(crate) fn provider_valid(provider: &str) -> bool {
    matches!(
        provider,
        "pi" | "antigravity" | "claude-code" | "codex" | "opencode"
    )
}

pub(crate) fn field_valid(field: &str) -> bool {
    !field.trim().is_empty() && field.len() <= MAX_FIELD && !field.contains('\0')
}

pub(crate) fn canonical_dir(dir: &str) -> bool {
    let path = Path::new(dir);
    field_valid(dir)
        && path.is_absolute()
        && path
            .canonicalize()
            .is_ok_and(|p| p.as_os_str() == path.as_os_str() && p.is_dir())
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub provider: String,
    pub conversation_id: String,
    pub canonical_cwd: String,
    pub store_scope: Option<String>,
    pub launch_mode: AgentLaunchMode,
    pub invocation_nonce: String,
    pub generation: u64,
    pub rev: u64,
}

impl Binding {
    fn valid(&self) -> bool {
        provider_valid(&self.provider)
            && field_valid(&self.conversation_id)
            && field_valid(&self.invocation_nonce)
            && field_valid(&self.canonical_cwd)
            && Path::new(&self.canonical_cwd).is_absolute()
            && self.store_scope.as_deref().is_none_or(field_valid)
            && self.generation > 0
    }
}

/// Select an allowlisted open command after local verification. See the built-in
/// adapters' documented preflight limits; this is not an atomic provider open.
pub(crate) trait ResumeAdapter: Send + Sync {
    fn supports(&self, mode: AgentLaunchMode) -> bool;
    /// Validate the binding under the provider-specific preflight and return only
    /// its allowlisted resume argv. No env or shell.
    fn strict_open_argv(&self, binding: &Binding, tab: &TabRecord) -> Option<Vec<String>>;
}

#[derive(Default)]
pub(crate) struct ResumeAdapterRegistry(pub BTreeMap<&'static str, Box<dyn ResumeAdapter>>);

impl ResumeAdapterRegistry {
    pub fn adapter(&self, binding: &Binding) -> Option<&dyn ResumeAdapter> {
        self.0
            .get(binding.provider.as_str())
            .map(Box::as_ref)
            .filter(|a| a.supports(binding.launch_mode))
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct ResumeStore {
    host_id: String,
    high_water_rev: u64,
    pub bindings: BTreeMap<TabId, Binding>,
    pub excluded: BTreeSet<TabId>,
}

impl ResumeStore {
    pub fn load(path: &Path, host_id: &str) -> io::Result<Self> {
        let store = read_private::<Self>(path)?.unwrap_or_else(|| Self {
            host_id: host_id.into(),
            ..Self::default()
        });
        let mut revisions = BTreeSet::new();
        if store.host_id != host_id
            || !store.bounded()
            || store.bindings.values().any(|b| {
                !b.valid() || b.rev == 0 || b.rev > store.high_water_rev || !revisions.insert(b.rev)
            })
        {
            return Err(invalid());
        }
        Ok(store)
    }

    fn bounded(&self) -> bool {
        self.bindings.len() <= MAX_TABS && self.excluded.len() <= MAX_TABS
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if !self.bounded() {
            return Err(invalid());
        }
        write_private(path, self)
    }

    pub fn put(&mut self, tab: TabId, mut binding: Binding) -> io::Result<()> {
        self.high_water_rev = self.high_water_rev.checked_add(1).ok_or_else(invalid)?;
        binding.rev = self.high_water_rev;
        self.bindings.insert(tab, binding);
        Ok(())
    }

    pub fn project(&self, catalog: &mut Catalog, adapters: &ResumeAdapterRegistry) {
        for room in &mut catalog.rooms {
            for tab in &mut room.tabs {
                tab.resume = if tab.plugin_origin.is_none() {
                    self.summary(tab, adapters)
                } else {
                    None
                };
            }
        }
    }

    pub fn summary(
        &self,
        tab: &TabRecord,
        adapters: &ResumeAdapterRegistry,
    ) -> Option<TabResumeSummary> {
        let binding = self
            .bindings
            .get(&tab.id)
            .filter(|b| b.generation == tab.run_generation)?;
        // A projection is a point-in-time preflight, never launch authority.
        // The launch path verifies again rather than caching provider file state.
        let (availability, reason) = match adapters.adapter(binding) {
            Some(adapter) if adapter.strict_open_argv(binding, tab).is_some() => {
                (ResumeAvailability::Ready, None)
            }
            Some(_) => (ResumeAvailability::Unavailable, Some("resume_unverified")),
            None => (ResumeAvailability::ManualPickerOnly, None),
        };
        Some(TabResumeSummary {
            provider: binding.provider.clone(),
            availability,
            binding_rev: binding.rev,
            auto_resume_excluded: self.excluded.contains(&tab.id),
            reason: reason.map(str::to_owned),
        })
    }

    pub fn prune(&mut self, catalog: &Catalog) -> bool {
        let tabs: BTreeMap<_, _> = catalog
            .rooms
            .iter()
            .flat_map(|r| &r.tabs)
            .filter(|t| t.plugin_origin.is_none())
            .map(|t| (&t.id, t))
            .collect();
        let count = (self.bindings.len(), self.excluded.len());
        self.bindings.retain(|id, b| {
            tabs.get(id).is_some_and(|t| {
                t.run_generation == b.generation
                    && !matches!(t.runtime, TabRuntimeState::Exited { .. })
            })
        });
        self.excluded.retain(|id| tabs.contains_key(id));
        count != (self.bindings.len(), self.excluded.len())
    }
}

pub(crate) fn valid_consent(consent: &ResumeHookConsent) -> bool {
    let providers = &consent.approved_providers;
    providers.len() <= 5
        && providers.iter().all(|s| provider_valid(s))
        && providers.iter().collect::<BTreeSet<_>>().len() == providers.len()
}

pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or oversized private resume state",
    )
}

pub(crate) fn read_private<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o777 != 0o600 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(invalid());
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid())
}

pub(crate) fn write_private(path: &Path, state: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    paths::write_atomic(path, &bytes)
}
