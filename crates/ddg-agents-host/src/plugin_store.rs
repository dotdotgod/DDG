//! Host-owned approval records and content-addressed plugin packages.

use crate::paths::{check_plugin_roots, random_hex, unix_secs, write_atomic};
use ddg_agents_os::fs::ensure_private_dir;
#[cfg(windows)]
use ddg_agents_os::lock::FileLock as PluginFileLock;
use ddg_agents_proto::plugin::{
    ExpectedOldState, ManifestDiscovery, PluginActionSpec, PluginCapability, PluginEventTopic,
    PluginManifest, PluginSource, UNSUPPORTED_PLUGIN_PROTOCOL, is_valid_plugin_name,
    require_plugin_protocol,
};
use ddg_agents_update::archive::{
    PackageTree, PackageTreeMetadata, copy_manual_snapshot, verify_package_tree,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub name: String,
    pub entry_revision: u64,
    pub source: PluginSource,
    pub version: String,
    pub approved_command: Vec<String>,
    pub approved_capabilities: Vec<PluginCapability>,
    pub approved_subscriptions: Vec<PluginEventTopic>,
    pub approved_actions: Vec<PluginActionSpec>,
    pub protocol_version: u32,
    pub timeout_ms: u64,
    pub approved_methods: Vec<String>,
    pub approved_at: String,
    pub revoked: bool,
}

impl Entry {
    pub fn approved(manifest: PluginManifest, source: PluginSource) -> Self {
        Self {
            name: manifest.name,
            entry_revision: 0, // Assigned only inside the trust commit.
            source,
            version: manifest.version,
            approved_command: manifest.command,
            approved_capabilities: manifest.capabilities,
            approved_subscriptions: manifest.subscriptions,
            approved_actions: manifest.actions,
            protocol_version: manifest.protocol_version,
            timeout_ms: manifest.timeout_ms,
            approved_methods: manifest.methods,
            approved_at: approved_at(),
            revoked: false,
        }
    }

    pub fn manifest(&self) -> PluginManifest {
        PluginManifest {
            name: self.name.clone(),
            version: self.version.clone(),
            protocol_version: self.protocol_version,
            command: self.approved_command.clone(),
            capabilities: self.approved_capabilities.clone(),
            timeout_ms: self.timeout_ms,
            methods: self.approved_methods.clone(),
            subscriptions: self.approved_subscriptions.clone(),
            actions: self.approved_actions.clone(),
        }
    }
}

// UTC civil date from Unix seconds; the store has no date/time dependency.
fn approved_at() -> String {
    let seconds = unix_secs();
    let days = seconds / 86400 + 719468;
    let era = days / 146097;
    let doe = days % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = era * 400 + yoe + u64::from(month <= 2);
    let day = doy - (153 * mp + 2) / 5 + 1;
    let (h, m, s) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Trust {
    schema_version: u32,
    host_id: String,
    next_revision: u64,
    pub entries: BTreeMap<String, Entry>,
    tombstones: BTreeMap<String, u64>,
}

impl Trust {
    fn empty(host_id: &str) -> Self {
        Self {
            schema_version: 1,
            host_id: host_id.into(),
            next_revision: 1,
            entries: BTreeMap::new(),
            tombstones: BTreeMap::new(),
        }
    }

    pub fn state(&self, name: &str) -> ExpectedOldState {
        match self.entries.get(name) {
            Some(entry) => ExpectedOldState::Present {
                entry_revision: entry.entry_revision,
            },
            None => ExpectedOldState::Absent {
                last_tombstone_revision: self.tombstones.get(name).copied(),
            },
        }
    }

    pub fn check(&self, name: &str, expected: &ExpectedOldState) -> Result<(), String> {
        if &self.state(name) == expected {
            Ok(())
        } else {
            Err("revision_conflict".into())
        }
    }

    fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        let mut valid_rev = |n| n > 0 && n < self.next_revision && seen.insert(n);
        self.schema_version == 1
            && self.next_revision > 0
            && self.entries.iter().all(|(name, e)| {
                name == &e.name
                    && valid_rev(e.entry_revision)
                    && e.manifest().validate_stored().is_ok()
                    && self
                        .tombstones
                        .get(name)
                        .is_none_or(|rev| *rev < e.entry_revision)
                    && match &e.source {
                        PluginSource::Manual { .. } => false,
                        PluginSource::LocalLink { canonical_dir } => {
                            Path::new(canonical_dir).is_absolute()
                        }
                        PluginSource::ManualSnapshot {
                            package_tree_sha256,
                        } => valid_digest(package_tree_sha256),
                        PluginSource::Release {
                            asset_sha256,
                            package_tree_sha256,
                            ..
                        } => valid_digest(asset_sha256) && valid_digest(package_tree_sha256),
                    }
            })
            && self
                .tombstones
                .iter()
                .all(|(name, rev)| is_valid_plugin_name(name) && valid_rev(*rev))
    }
}

#[derive(Deserialize, Serialize)]
struct Sidecar {
    source: PluginSource,
    #[serde(flatten)]
    tree: PackageTreeMetadata,
}

const STAGE_OWNER: &str = ".stage-owner";

/// Each direct child of `staging` is one owned, one-shot preparation.
pub(crate) struct Stage {
    pub id: String,
    dir: PathBuf,
    identity: (u64, u64),
    staging: Arc<Staging>,
}

impl Stage {
    pub fn package(&self) -> PathBuf {
        self.dir.join("package")
    }

    #[cfg(all(test, unix))]
    pub(crate) fn simulate_crash(self) -> PathBuf {
        self.staging.active_stages.lock().unwrap().remove(&self.id);
        self.dir.clone()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let mut active_stages = self
            .staging
            .active_stages
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if active_stages.remove(&self.id)
            && self.staging.check().is_ok()
            && self.staging.owned_stage(&self.id, &self.dir) == Some(self.identity)
        {
            let _ = remove_stage_payload(&self.dir);
        }
    }
}

struct Staging {
    root: PathBuf,
    manual_root: PathBuf,
    host_id: String,
    identity: (u64, u64),
    active_stages: Mutex<HashSet<String>>,
}

impl Staging {
    fn check(&self) -> Result<(), String> {
        check_plugin_roots(&self.root, &self.manual_root).map_err(|e| e.to_string())?;
        if directory_identity(&self.root.join("staging")).map_err(io_error)? != self.identity {
            return Err("integrity_error: plugin staging directory replaced".into());
        }
        Ok(())
    }

    fn marker(&self, id: &str, identity: (u64, u64)) -> Vec<u8> {
        serde_json::to_vec(&(&self.host_id, id, identity)).expect("serializable stage owner")
    }

    fn owned_stage(&self, id: &str, dir: &Path) -> Option<(u64, u64)> {
        if !valid_stage_id(id) {
            return None;
        }
        let identity = directory_identity(dir).ok()?;
        let path = dir.join(STAGE_OWNER);
        let marker = open_regular(&path).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = marker.metadata().ok()?;
            // The marker and directory must both be private to this user.
            if meta.uid() != unsafe { libc::geteuid() }
                || meta.nlink() != 1
                || meta.mode() & 0o7777 != 0o600
            {
                return None;
            }
        }
        #[cfg(windows)]
        if !ddg_agents_os::fs::is_current_user_file(&path).ok()? {
            return None;
        }
        let expected = self.marker(id, identity);
        let mut bytes = Vec::new();
        marker
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes == expected).then_some(identity)
    }

    fn gc(&self) -> Result<(), String> {
        let active_stages = self.active_stages.lock().unwrap_or_else(|p| p.into_inner());
        self.check()?;
        for entry in fs::read_dir(self.root.join("staging")).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if let Some(id) = name.to_str()
                && !active_stages.contains(id)
                && self.owned_stage(id, &entry.path()).is_some()
            {
                remove_stage_payload(&entry.path()).map_err(io_error)?;
            }
        }
        Ok(())
    }
}

fn remove_stage_payload(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != STAGE_OWNER && name != "package" {
            return Ok(()); // A stage wrapper never contains other host-created entries.
        }
    }
    let package = dir.join("package");
    match directory_identity(&package) {
        Ok(_) => fs::remove_dir_all(package)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Ok(()), // A link, foreign directory or unreadable payload is not ours.
    }
    fs::remove_file(dir.join(STAGE_OWNER))?;
    fs::remove_dir(dir)
}

fn valid_stage_id(id: &str) -> bool {
    id.strip_prefix("stg_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn directory_identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const REPARSE_POINT: u32 = 0x0400;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    ddg_agents_os::fs::file_identity(&dir)
}

#[cfg(unix)]
struct PluginFileLock(File);

#[cfg(unix)]
impl PluginFileLock {
    fn try_lock_exclusive(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for PluginFileLock {
    fn drop(&mut self) {
        // A concurrently forked child can retain this open file description until exec.
        let _ = self.0.unlock();
    }
}

pub(crate) struct Store {
    root: PathBuf,
    host_id: String,
    // Keep in-process, cross-name RMW serialized; the OS lock also covers other processes.
    writer: Mutex<()>,
    staging: Arc<Staging>,
}

impl Store {
    pub fn open(root: PathBuf, manual_root: &Path, host_id: String) -> Result<Self, String> {
        let root = std::path::absolute(root).map_err(|_| "store_path_conflict")?;
        let manual_root = std::path::absolute(manual_root).map_err(|_| "store_path_conflict")?;
        check_plugin_roots(&root, &manual_root).map_err(|e| e.to_string())?;
        for dir in [&root, &root.join("installed"), &root.join("staging")] {
            ensure_private_dir(dir).map_err(io_error)?;
        }
        let staging = Arc::new(Staging {
            identity: directory_identity(&root.join("staging")).map_err(io_error)?,
            root: root.clone(),
            manual_root,
            host_id: host_id.clone(),
            active_stages: Mutex::new(HashSet::new()),
        });
        let store = Self {
            root,
            host_id,
            writer: Mutex::new(()),
            staging,
        };
        let _file = store.lock()?;
        store.read_inner(true)?;
        store.staging.gc()?;
        Ok(store)
    }

    pub(crate) fn check_manual_root(&self, manual_root: &Path) -> Result<(), String> {
        self.staging.check()?;
        check_plugin_roots(&self.root, manual_root).map_err(|e| e.to_string())
    }

    fn lock(&self) -> Result<PluginFileLock, String> {
        PluginFileLock::try_lock_exclusive(&self.root.join("plugins.lock")).map_err(io_error)
    }

    pub fn read(&self) -> Result<Trust, String> {
        self.read_inner(false)
    }

    fn read_inner(&self, recover: bool) -> Result<Trust, String> {
        let path = self.root.join("trust.json");
        let bytes = match read_regular(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Trust::empty(&self.host_id));
            }
            Err(e) => return Err(io_error(e)),
        };
        match serde_json::from_slice::<Trust>(&bytes) {
            Ok(trust) if trust.host_id != self.host_id => Err("host_id_mismatch".into()),
            Ok(trust) if trust.valid() => Ok(trust),
            _ if recover => {
                self.staging.check()?;
                let backup =
                    path.with_extension(format!("json.corrupt.{}.{}", unix_secs(), random_hex()));
                fs::rename(&path, backup).map_err(io_error)?;
                eprintln!(
                    "ddg-host: corrupt plugin trust quarantined; all plugin approvals disabled"
                );
                Ok(Trust::empty(&self.host_id))
            }
            _ => Err("integrity_error: invalid plugin trust".into()),
        }
    }

    /// None removes the entry but retains a new, name-local tombstone.
    pub fn commit(
        &self,
        name: &str,
        expected: &ExpectedOldState,
        entry: Option<Entry>,
    ) -> Result<(), String> {
        if let Some(entry) = &entry
            && !entry.revoked
        {
            require_plugin_protocol(entry.protocol_version)?;
        }
        let _writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        self.staging.check()?;
        let _file = self.lock()?;
        let mut trust = self.read()?;
        trust.check(name, expected)?;
        let rev = trust.next_revision;
        trust.next_revision = rev.checked_add(1).ok_or("plugin revision exhausted")?;
        if let Some(mut entry) = entry {
            entry.entry_revision = rev;
            trust.entries.insert(name.into(), entry);
        } else {
            trust.entries.remove(name);
            trust.tombstones.insert(name.into(), rev);
        }
        if !trust.valid() {
            return Err("integrity_error: invalid plugin approval".into());
        }
        write_atomic(
            &self.root.join("trust.json"),
            &serde_json::to_vec_pretty(&trust).map_err(io_error)?,
        )
        .map_err(io_error)
    }

    pub fn stage(&self) -> Result<Stage, String> {
        let mut active_stages = self
            .staging
            .active_stages
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.staging.check()?;
        let mut nonce = [0; 16];
        ddg_agents_proto::id::fill_csprng(&mut nonce).map_err(io_error)?;
        let id = format!("stg_{:032x}", u128::from_be_bytes(nonce));
        let dir = self.root.join("staging").join(&id);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .map_err(io_error)?;
        }
        #[cfg(windows)]
        fs::create_dir(&dir).map_err(io_error)?;

        let setup = (|| {
            ensure_private_dir(&dir)?;
            let identity = directory_identity(&dir)?;
            let mut owner = ddg_agents_os::fs::create_private_file(&dir.join(STAGE_OWNER))?;
            owner.write_all(&self.staging.marker(&id, identity))?;
            owner.sync_all()?;
            Ok::<_, io::Error>(identity)
        })();
        let identity = setup
            .inspect_err(|_| {
                // A partial owner marker cannot authorize recursive deletion.
                let _ = fs::remove_dir(&dir);
            })
            .map_err(io_error)?;
        active_stages.insert(id.clone());
        Ok(Stage {
            id,
            dir,
            identity,
            staging: self.staging.clone(),
        })
    }

    pub fn freeze_manual(&self, source: &Path, stage: &Stage) -> Result<PackageTree, String> {
        self.check_manual_root(source)?;
        self.check_stage(stage)?;
        copy_manual_snapshot(source, &stage.package()).map_err(io_error)
    }

    fn check_stage(&self, stage: &Stage) -> Result<(), String> {
        self.staging.check()?;
        if !Arc::ptr_eq(&self.staging, &stage.staging)
            || self.staging.owned_stage(&stage.id, &stage.dir) != Some(stage.identity)
        {
            return Err("integrity_error: plugin stage replaced".into());
        }
        Ok(())
    }

    /// The name lock covers verification/placement. A digest path is never replaced.
    pub fn install(&self, stage: &Stage, entry: &Entry, tree: PackageTree) -> Result<(), String> {
        self.check_stage(stage)?;
        let (dest, meta, digest) = self.package_paths(entry)?;
        if digest != tree.package_tree_sha256 {
            return Err("integrity_error: staged digest changed".into());
        }
        verify_tree(&stage.package(), digest, &tree.metadata, &entry.source)?;
        let installed = self.root.join("installed").join(&entry.name);
        for dir in [
            &installed,
            &installed.join("releases"),
            &installed.join("meta"),
        ] {
            ensure_private_dir(dir).map_err(io_error)?;
        }
        match fs::symlink_metadata(&dest) {
            Ok(_) => {
                self.verify_installed(entry)?;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(e)),
        }
        // Sidecar first: an interruption can leave harmless unpublished metadata, never an
        // installed tree missing its metadata. Only trust.json can activate the result.
        let sidecar = Sidecar {
            source: entry.source.clone(),
            tree: tree.metadata,
        };
        write_atomic(&meta, &serde_json::to_vec(&sidecar).map_err(io_error)?).map_err(io_error)?;
        fs::rename(stage.package(), dest).map_err(io_error)
    }

    fn package_paths<'a>(&self, entry: &'a Entry) -> Result<(PathBuf, PathBuf, &'a str), String> {
        let digest = match &entry.source {
            PluginSource::Release {
                package_tree_sha256,
                ..
            }
            | PluginSource::ManualSnapshot {
                package_tree_sha256,
            } => package_tree_sha256,
            _ => return Err("integrity_error: not an installed package".into()),
        };
        if !valid_digest(digest) || !is_valid_plugin_name(&entry.name) {
            return Err("integrity_error: invalid package address".into());
        }
        let dir = self.root.join("installed").join(&entry.name);
        Ok((
            dir.join("releases").join(digest),
            dir.join("meta").join(format!("{digest}.json")),
            digest,
        ))
    }

    fn verify_installed(&self, entry: &Entry) -> Result<PathBuf, String> {
        let (dir, meta, digest) = self.package_paths(entry)?;
        let mut parent = dir.as_path();
        while parent != self.root {
            check_package_dir(parent)?;
            parent = parent.parent().expect("installed path is below the store");
        }
        check_package_dir(meta.parent().expect("sidecar directory"))?;
        let sidecar: Sidecar =
            serde_json::from_slice(&read_regular(&meta).map_err(integrity_error)?)
                .map_err(integrity_error)?;
        match &sidecar.source {
            PluginSource::ManualSnapshot {
                package_tree_sha256,
            }
            | PluginSource::Release {
                package_tree_sha256,
                ..
            } if package_tree_sha256 == digest => {}
            _ => {
                return Err(
                    "integrity_error: sidecar provenance does not identify the tree".into(),
                );
            }
        }
        verify_tree(&dir, digest, &sidecar.tree, &entry.source)?;
        Ok(dir)
    }

    pub fn executable(&self, entry: &Entry) -> Result<(PathBuf, PluginManifest), String> {
        if entry.revoked {
            return Err("plugin_revoked".into());
        }
        require_plugin_protocol(entry.protocol_version)?;
        let dir = match &entry.source {
            PluginSource::LocalLink { canonical_dir } => {
                let path = Path::new(canonical_dir);
                if path.canonicalize().map_err(io_error)? != path {
                    return Err("approval_required".into());
                }
                path.to_owned()
            }
            _ => self.verify_installed(entry)?,
        };
        let linked = matches!(entry.source, PluginSource::LocalLink { .. });
        let load_error = |e: String| {
            if linked && e.starts_with(UNSUPPORTED_PLUGIN_PROTOCOL) {
                e
            } else if linked {
                format!("approval_required: {e}")
            } else {
                integrity_error(e)
            }
        };
        let (manifest, _) = read_manifest(&dir)
            .map_err(load_error)?
            .ok_or_else(|| load_error("missing manifest".into()))?;
        if manifest != entry.manifest() {
            return Err(load_error("approved manifest changed".into()));
        }
        if !linked {
            manifest
                .validate_package_entrypoints()
                .map_err(integrity_error)?;
        }
        Ok((dir, manifest))
    }
}

fn check_package_dir(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(integrity_error)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("integrity_error: package directory is a reparse point".into());
        }
    }
    if !metadata.is_dir() {
        return Err("integrity_error: not a package directory".into());
    }
    Ok(())
}

fn verify_tree(
    dir: &Path,
    digest: &str,
    tree: &PackageTreeMetadata,
    _source: &PluginSource,
) -> Result<(), String> {
    // Windows releases preserve canonical archive bits from the sidecar, even when a
    // filename extension disagrees. Only manual copies derive their bits from extensions.
    #[cfg(windows)]
    if matches!(_source, PluginSource::ManualSnapshot { .. })
        && tree.exec_bits.iter().any(|(name, exec)| {
            let ext = Path::new(name).extension().and_then(|s| s.to_str());
            *exec
                != ext.is_some_and(|ext| {
                    ["exe", "cmd", "bat", "ps1", "com"]
                        .iter()
                        .any(|s| ext.eq_ignore_ascii_case(s))
                })
        })
    {
        return Err("integrity_error: invalid Windows manual snapshot exec bits".into());
    }
    verify_package_tree(dir, digest, tree).map_err(integrity_error)
}

pub(crate) fn read_manifest(dir: &Path) -> Result<Option<(PluginManifest, String)>, String> {
    match discover_manifest(dir)? {
        Some((ManifestDiscovery::Supported(manifest), digest)) => Ok(Some((manifest, digest))),
        Some((ManifestDiscovery::Unsupported { error, .. }, _)) => Err(error),
        None => Ok(None),
    }
}

pub(crate) fn discover_manifest(dir: &Path) -> Result<Option<(ManifestDiscovery, String)>, String> {
    let read = |name| match read_regular(&dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(e)),
    };
    let toml = read("plugin.toml")?;
    let json = read("plugin.json")?;
    let manifest = PluginManifest::discover(toml.as_deref(), json.as_deref())?;
    Ok(manifest.map(|manifest| {
        (
            manifest,
            sha256(toml.as_deref().or(json.as_deref()).unwrap()),
        )
    }))
}

fn open_regular(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(file)
    }
    #[cfg(windows)]
    ddg_agents_os::fs::open_regular(path)
}

fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(all(test, unix))]
#[allow(dead_code, reason = "used only when this module is included by integration tests")]
pub(crate) fn approve_integration_snapshot(state: &Path, source: &Path) -> PathBuf {
    let identity: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("server.json")).unwrap()).unwrap();
    approve_test_snapshot(state, identity["server_id"].as_str().unwrap(), source)
}

#[cfg(all(test, unix))]
pub(crate) fn approve_test_snapshot(state: &Path, host_id: &str, source: &Path) -> PathBuf {
    let store = Store::open(state.join("plugins"), source, host_id.into()).unwrap();
    let stage = store.stage().unwrap();
    let tree = store.freeze_manual(source, &stage).unwrap();
    let (manifest, _) = read_manifest(&stage.package()).unwrap().unwrap();
    let name = manifest.name.clone();
    let entry = Entry::approved(
        manifest,
        PluginSource::ManualSnapshot {
            package_tree_sha256: tree.package_tree_sha256.clone(),
        },
    );
    let expected = store.read().unwrap().state(&name);
    store.install(&stage, &entry, tree).unwrap();
    let installed = store.executable(&entry).unwrap().0;
    store.commit(&name, &expected, Some(entry)).unwrap();
    installed
}

#[cfg(test)]
pub(crate) fn assert_cold_start_vectors(root: &Path) {
    use base64::Engine;
    use ddg_agents_update::archive::{ExtractPolicy, extract_zip_with_policy};
    use std::io::Cursor;
    const MANIFEST: &[u8] = br#"{"name":"vector","version":"1","protocol_version":2,"command":["python3","tool.CMD"]}"#;
    const MANUAL: &str = "5ef7a82f5d528ed93ce3788b5c683f97cac3114b02d5f11bbac3e7c96abcf366";
    const RELEASE: &str = "6543c779f1962f8e6e7fda86f75086be362459c20e23e25286729c05a74add34";
    // Same bytes as the manual tree, but the archive marks plugin.json executable and
    // tool.CMD nonexecutable. Windows release verification must not derive these bits by extension.
    let archive = base64::engine::general_purpose::STANDARD
        .decode(concat!(
            "UEsDBBQAAAAAAAAAIQBTbZK5VQAAAFUAAAALAAAAcGx1Z2luLmpzb257Im5hbWUiOiJ2ZWN0b3IiLCJ2",
            "ZXJzaW9uIjoiMSIsInByb3RvY29sX3ZlcnNpb24iOjIsImNvbW1hbmQiOlsicHl0aG9uMyIsInRvb2wu",
            "Q01EIl19UEsDBBQAAAAAAAAAIQBqiDLUBwAAAAcAAAAIAAAAdG9vbC5DTURleGl0IDAKUEsBAhQDFAAA",
            "AAAAAAAhAFNtkrlVAAAAVQAAAAsAAAAAAAAAAAAAAO2BAAAAAHBsdWdpbi5qc29uUEsBAhQDFAAAAAAA",
            "AAAhAGqIMtQHAAAABwAAAAgAAAAAAAAAAAAAAICBfgAAAHRvb2wuQ01EUEsFBgAAAAACAAIAbwAAAKsA",
            "AAAAAA==",
        ))
        .unwrap();
    let source = root.join("vector-source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("plugin.json"), MANIFEST).unwrap();
    let script = source.join("tool.CMD");
    fs::write(&script, b"exit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let store_path = root.join("plugins");
    let store = Store::open(store_path.clone(), &source, "vector-host".into()).unwrap();
    let manifest = PluginManifest::parse(None, Some(MANIFEST))
        .unwrap()
        .unwrap();
    let first = store.stage().unwrap();
    let manual = store.freeze_manual(&source, &first).unwrap();
    assert_eq!(manual.package_tree_sha256, MANUAL);
    assert!(manual.metadata.exec_bits["tool.CMD"]);
    let manual_entry = Entry::approved(
        manifest.clone(),
        PluginSource::ManualSnapshot {
            package_tree_sha256: MANUAL.into(),
        },
    );
    store.install(&first, &manual_entry, manual).unwrap();
    let old = store.read().unwrap().state("vector");
    store.commit("vector", &old, Some(manual_entry)).unwrap();
    drop(first);
    drop(store);

    let store = Store::open(store_path.clone(), &source, "vector-host".into()).unwrap();
    let trust = store.read().unwrap();
    assert_eq!(
        store.executable(&trust.entries["vector"]).unwrap().1,
        manifest
    );
    let second = store.stage().unwrap();
    let release = extract_zip_with_policy(
        Cursor::new(&archive),
        &second.package(),
        ExtractPolicy::plugin(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(release.package_tree_sha256, RELEASE);
    assert!(!release.metadata.exec_bits["tool.CMD"]);
    assert!(release.metadata.exec_bits["plugin.json"]);
    let release_entry = Entry::approved(
        manifest.clone(),
        PluginSource::Release {
            repo: "synthetic/vector".into(),
            release_id: 1,
            tag: "v1".into(),
            asset_name: "vector.zip".into(),
            asset_sha256: sha256(&archive),
            package_tree_sha256: RELEASE.into(),
        },
    );
    store.install(&second, &release_entry, release).unwrap();
    store
        .commit("vector", &trust.state("vector"), Some(release_entry))
        .unwrap();
    drop(second);
    drop(store);

    let store = Store::open(store_path, &source, "vector-host".into()).unwrap();
    let entry = store.read().unwrap().entries.remove("vector").unwrap();
    assert_eq!(store.executable(&entry).unwrap().1, manifest);
    #[cfg(windows)]
    {
        // Reinterpreting release bits as a manual snapshot must not pass.
        let mut wrong_kind = entry;
        wrong_kind.source = PluginSource::ManualSnapshot {
            package_tree_sha256: RELEASE.into(),
        };
        assert!(
            store
                .executable(&wrong_kind)
                .unwrap_err()
                .contains("invalid Windows manual snapshot exec bits")
        );
    }
}

#[cfg(all(test, unix))]
#[test]
fn ut03_lock_releases_while_a_fork_equivalent_descriptor_is_still_open() {
    use ddg_agents_os::lock::FileLock;

    let root = std::env::temp_dir().join(format!("ddg-plugin-lock-{}", random_hex()));
    ensure_private_dir(&root).unwrap();
    let path = root.join("plugins.lock");
    let lock = PluginFileLock::try_lock_exclusive(&path).unwrap();
    // dup and fork both keep the same open file description alive.
    let inherited = lock.0.try_clone().unwrap();
    // The shared OS locker still contends on the same file and lock primitive.
    assert_eq!(
        FileLock::try_lock_exclusive(&path).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(lock);
    let next = FileLock::try_lock_exclusive(&path).unwrap();
    drop(next);
    drop(inherited);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn ut02_stage_gc_preserves_active_unknown_and_replaced_entries() {
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!("ddg-plugin-stages-{}", random_hex()));
    ensure_private_dir(&root).unwrap();
    let store = Store::open(
        root.join("plugins"),
        &root.join("manual"),
        "gc-fixture".into(),
    )
    .unwrap();
    let staging = store.root.join("staging");
    let active = store.stage().unwrap();
    let genuine = store.stage().unwrap();
    ensure_private_dir(&genuine.package()).unwrap();
    fs::write(genuine.package().join("payload"), b"staged fixture").unwrap();
    let genuine = genuine.simulate_crash();
    let unexpected = store.stage().unwrap().simulate_crash();
    fs::write(unexpected.join("unknown"), b"leave intact").unwrap();
    let linked_payload = store.stage().unwrap().simulate_crash();
    symlink(&unexpected, linked_payload.join("package")).unwrap();
    let replaced = store.stage().unwrap();
    let displaced = staging.join("displaced");
    fs::rename(&replaced.dir, &displaced).unwrap();
    ensure_private_dir(&replaced.dir).unwrap();
    fs::copy(displaced.join(STAGE_OWNER), replaced.dir.join(STAGE_OWNER)).unwrap();
    let replacement = replaced.dir.clone();
    drop(replaced);

    let legacy = staging.join("old-stage");
    let unknown = staging.join("stg_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let file = staging.join("stg_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let alias = staging.join("stg_cccccccccccccccccccccccccccccccc");
    let other_host = Store::open(
        root.join("other-store"),
        &root.join("manual"),
        "other-host".into(),
    )
    .unwrap();
    let foreign_orphan = other_host.stage().unwrap().simulate_crash();
    let foreign = staging.join(foreign_orphan.file_name().unwrap());
    fs::rename(foreign_orphan, &foreign).unwrap();
    ensure_private_dir(&legacy).unwrap();
    ensure_private_dir(&unknown).unwrap();
    fs::write(legacy.join("sentinel"), b"legacy").unwrap();
    fs::write(&file, b"unknown").unwrap();
    symlink(&genuine, &alias).unwrap();
    assert!(valid_stage_id(&active.id));
    assert!(store.staging.owned_stage(&active.id, &active.dir).is_some());

    let active_dir = active.dir.clone();
    store.staging.gc().unwrap();
    assert!(!genuine.exists());
    assert!(active_dir.exists());
    assert!(replacement.is_dir());
    assert!(displaced.is_dir());
    assert_eq!(
        fs::read(unexpected.join("unknown")).unwrap(),
        b"leave intact"
    );
    assert!(unknown.is_dir());
    assert!(
        fs::symlink_metadata(linked_payload.join("package"))
            .unwrap()
            .is_symlink()
    );
    assert!(foreign.is_dir());
    assert_eq!(fs::read(legacy.join("sentinel")).unwrap(), b"legacy");
    assert_eq!(fs::read(&file).unwrap(), b"unknown");
    assert!(fs::symlink_metadata(alias).unwrap().is_symlink());
    drop(active);
    assert!(!active_dir.exists());
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, windows))]
#[test]
fn ut02_windows_snapshot_and_release_cold_start_vectors() {
    let root = std::env::temp_dir().join(format!("ddg-plugin-vector-{}", random_hex()));
    ensure_private_dir(&root).unwrap();
    assert_cold_start_vectors(&root);
    fs::remove_dir_all(root).unwrap();
}

pub(crate) fn io_error(e: impl std::fmt::Display) -> String {
    format!("plugin_store_io: {e}")
}
fn integrity_error(e: impl std::fmt::Display) -> String {
    format!("integrity_error: {e}")
}
