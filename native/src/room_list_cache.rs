//! Disk projection of visible room labels. Never a source of live room state.
use ddg_agents_os::{fs::write_atomic, lock::FileLock};
use ddg_agents_transport::HostProfile;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

const SCHEMA_VERSION: u32 = 1;
const MAX_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 128;
pub(crate) const MAX_ROOMS: usize = 256;
const LABEL_MAX_CHARS: usize = 128;

#[derive(Serialize, Deserialize)]
struct RoomListCacheFile {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, CachedMachineRooms>,
}

impl Default for RoomListCacheFile {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CachedMachineRooms {
    config_namespace_hash: String,
    profile_id: String,
    binding_fingerprint: String,
    last_host_id: String,
    rooms: Vec<CachedRoomEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CachedRoomEntry {
    pub room_id: String,
    pub display_label: String,
}

impl CachedRoomEntry {
    pub(crate) fn new(room_id: String, label: &str) -> Self {
        Self {
            room_id,
            display_label: crate::sanitize_display_text(label, LABEL_MAX_CHARS),
        }
    }
}

pub(crate) fn config_namespace(hosts_path: Option<&Path>) -> String {
    let Some(path) = hosts_path else {
        return "default".into();
    };
    let path = path.canonicalize().unwrap_or_else(|_| {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        // hosts.json need not exist yet; normalize its directory if possible.
        match (
            absolute.parent().and_then(|p| p.canonicalize().ok()),
            absolute.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => absolute,
        }
    });
    path.to_string_lossy().into_owned()
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn binding(ns: &str, profile: &HostProfile) -> String {
    // Only the digest leaves this function; transport paths are never persisted.
    hash(
        &serde_json::to_vec(&(
            ns,
            &profile.id,
            &profile.transport,
            &profile.expected_host_id,
        ))
        .expect("host binding consists of JSON-serializable strings and ports"),
    )
}

fn key(ns: &str, profile_id: &str) -> String {
    format!("{ns}:{profile_id}")
}

impl CachedMachineRooms {
    fn matches(&self, ns: &str, profile: &HostProfile) -> bool {
        self.config_namespace_hash == ns
            && self.profile_id == profile.id
            && self.binding_fingerprint == binding(ns, profile)
            && profile
                .expected_host_id
                .as_ref()
                .is_none_or(|pin| *pin == self.last_host_id)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(unix)]
fn check_dir(parent: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    let meta = dir.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(invalid("unsafe room-list cache directory"));
    }
    Ok(())
}

fn load(path: &Path) -> io::Result<RoomListCacheFile> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        check_dir(path.parent().unwrap_or_else(|| Path::new(".")))?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe room-list cache file",
            ));
        }
        file
    };
    #[cfg(windows)]
    let file = ddg_agents_os::fs::open_regular(path)?;
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid("room-list cache exceeds byte limit"));
    }
    let mut data: RoomListCacheFile =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid room-list cache JSON"))?;
    if data.schema_version != SCHEMA_VERSION
        || data.entries.len() > MAX_ENTRIES
        || data
            .entries
            .values()
            .any(|entry| entry.rooms.len() > MAX_ROOMS)
    {
        return Err(invalid(
            "unsupported room-list cache version or entry count",
        ));
    }
    for room in data.entries.values_mut().flat_map(|entry| &mut entry.rooms) {
        room.display_label = crate::sanitize_display_text(&room.display_label, LABEL_MAX_CHARS);
    }
    Ok(data)
}

fn lock(path: &Path) -> io::Result<FileLock> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let lock_path = path.with_extension("lock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        check_dir(parent)?;
        match fs::symlink_metadata(&lock_path) {
            Ok(meta)
                if !meta.is_file()
                    || meta.uid() != unsafe { libc::geteuid() }
                    || meta.mode() & 0o077 != 0 =>
            {
                return Err(invalid("unsafe room-list cache lock"));
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    #[cfg(windows)]
    ddg_agents_os::fs::ensure_private_dir(parent)?;
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match FileLock::try_lock_exclusive(&lock_path) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            result => return result,
        }
    }
}

enum CacheWriteOp {
    Upsert {
        key: String,
        entry: CachedMachineRooms,
    },
    Remove {
        key: String,
    },
    PruneNamespace {
        config_namespace_hash: String,
        profiles: Vec<HostProfile>,
    },
    Flush(mpsc::Sender<()>),
}

fn apply(path: &Path, op: CacheWriteOp) -> io::Result<()> {
    let _guard = lock(path)?;
    let mut data = match load(path) {
        Ok(data) => data,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            RoomListCacheFile::default()
        }
        Err(err) => return Err(err),
    };
    match op {
        CacheWriteOp::Upsert { key, entry } => {
            if !data.entries.contains_key(&key) && data.entries.len() == MAX_ENTRIES {
                return Ok(());
            }
            data.entries.insert(key.clone(), entry);
            let bytes = serde_json::to_vec(&data).map_err(io::Error::other)?;
            if bytes.len() <= MAX_BYTES {
                return write_atomic(path, &bytes);
            }
            // An oversized replacement must not leave older rows for this profile.
            data.entries.remove(&key);
        }
        CacheWriteOp::Remove { key } => {
            if data.entries.remove(&key).is_none() {
                return Ok(());
            }
        }
        CacheWriteOp::PruneNamespace {
            config_namespace_hash: ns,
            profiles,
        } => {
            let len = data.entries.len();
            let prefix = format!("{ns}:");
            data.entries.retain(|k, entry| {
                k.strip_prefix(&prefix).is_none_or(|id| {
                    profiles
                        .iter()
                        .any(|profile| id == profile.id && entry.matches(&ns, profile))
                })
            });
            if data.entries.len() == len {
                return Ok(());
            }
        }
        CacheWriteOp::Flush(_) => unreachable!("handled by the worker"),
    }
    let bytes = serde_json::to_vec(&data).map_err(io::Error::other)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid("room-list cache exceeds byte limit"));
    }
    write_atomic(path, &bytes)
}

#[derive(Default)]
pub(crate) struct RoomListCacheStore {
    namespace_hash: String,
    writer: Option<mpsc::Sender<CacheWriteOp>>,
}

impl RoomListCacheStore {
    pub(crate) fn open(
        cache_path: Option<PathBuf>,
        config_namespace: String,
        profiles: &[HostProfile],
    ) -> (Self, BTreeMap<String, (String, Vec<CachedRoomEntry>)>) {
        let Some(path) = cache_path else {
            return (Self::default(), BTreeMap::new());
        };
        let ns = hash(config_namespace.as_bytes());
        let mut data = load(&path).unwrap_or_default();
        let cached = profiles
            .iter()
            .filter_map(|profile| {
                let entry = data.entries.remove(&key(&ns, &profile.id))?;
                entry
                    .matches(&ns, profile)
                    .then(|| (profile.id.clone(), (entry.last_host_id, entry.rooms)))
            })
            .collect();
        let (tx, rx) = mpsc::channel();
        let writer = std::thread::Builder::new()
            .name("room-list-cache".into())
            .spawn(move || {
                for op in rx {
                    match op {
                        CacheWriteOp::Flush(done) => {
                            let _ = done.send(());
                        }
                        op => {
                            let _ = apply(&path, op);
                        }
                    }
                }
            })
            .ok()
            .map(|_| tx);
        let store = Self {
            namespace_hash: ns,
            writer,
        };
        store.send(CacheWriteOp::PruneNamespace {
            config_namespace_hash: store.namespace_hash.clone(),
            profiles: profiles.to_vec(),
        });
        (store, cached)
    }

    fn send(&self, op: CacheWriteOp) {
        if let Some(writer) = &self.writer {
            let _ = writer.send(op);
        }
    }

    pub(crate) fn upsert(
        &self,
        profile: &HostProfile,
        last_host_id: String,
        mut rooms: Vec<CachedRoomEntry>,
    ) {
        if self.writer.is_none() {
            return;
        }
        rooms.truncate(MAX_ROOMS);
        let ns = &self.namespace_hash;
        self.send(CacheWriteOp::Upsert {
            key: key(ns, &profile.id),
            entry: CachedMachineRooms {
                config_namespace_hash: ns.clone(),
                profile_id: profile.id.clone(),
                binding_fingerprint: binding(ns, profile),
                last_host_id,
                rooms,
            },
        });
    }

    pub(crate) fn remove(&self, profile_id: &str) {
        self.send(CacheWriteOp::Remove {
            key: key(&self.namespace_hash, profile_id),
        });
    }

    pub(crate) fn flush(&self) -> Option<mpsc::Receiver<()>> {
        let writer = self.writer.as_ref()?;
        let (done, reply) = mpsc::channel();
        writer.send(CacheWriteOp::Flush(done)).ok()?;
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddg_agents_transport::HostTransport;

    fn profile(id: &str) -> HostProfile {
        HostProfile {
            id: id.into(),
            label: "private machine label".into(),
            transport: HostTransport::Ssh {
                target: "private-target".into(),
                port: Some(22),
                known_hosts_file: Some("/private/known_hosts_file".into()),
                identity_file: Some("/private/identity_file".into()),
            },
            expected_host_id: None,
        }
    }

    fn flush(store: &RoomListCacheStore) {
        store
            .flush()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }

    fn rooms(label: &str) -> Vec<CachedRoomEntry> {
        vec![CachedRoomEntry::new("room-a".into(), label)]
    }

    #[test]
    fn round_trip_allowlist_and_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("native/room-list-cache.json");
        let mut p = profile("remote");
        let ns = "private config path";
        let (store, cached) = RoomListCacheStore::open(Some(path.clone()), ns.into(), &[p.clone()]);
        assert!(cached.is_empty());
        let label = format!("\n\u{202e}{}", "한".repeat(200));
        store.upsert(&p, "verified".into(), rooms(&label));
        flush(&store);
        let bytes = fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        let ns_hash = hash(ns.as_bytes());
        assert_eq!(
            json,
            serde_json::json!({"schema_version": 1, "entries": { (key(&ns_hash, &p.id)): {
                "config_namespace_hash": ns_hash, "profile_id": "remote",
                "binding_fingerprint": binding(&ns_hash, &p), "last_host_id": "verified",
                "rooms": [{"room_id": "room-a", "display_label": "한".repeat(128)}]
            }}})
        );
        for forbidden in [
            "private",
            "cwd",
            "tabs",
            "repos",
            "icon",
            "executor",
            "identity_file",
            "known_hosts_file",
            "background",
            "Hidden",
        ] {
            assert!(!bytes.contains(forbidden), "{forbidden}");
        }
        p.label = "renamed".into();
        let (reader, cached) = RoomListCacheStore::open(
            Some(path.clone()),
            ns.into(),
            &[profile("other"), p.clone()],
        );
        assert_eq!(cached["remote"], ("verified".into(), rooms(&label)));
        flush(&reader);
        let (other_ns, cached) =
            RoomListCacheStore::open(Some(path.clone()), "other".into(), &[p.clone()]);
        assert!(cached.is_empty());
        flush(&other_ns);
        let data = load(&path).unwrap();
        let entry = &data.entries[&key(&ns_hash, "remote")];
        p.expected_host_id = Some("verified".into());
        assert!(
            !entry.matches(&ns_hash, &p),
            "pin changes fingerprint even if it names the same host"
        );
        store.upsert(&p, "wrong".into(), rooms("wrong pin"));
        flush(&store);
        assert!(!load(&path).unwrap().entries[&key(&ns_hash, "remote")].matches(&ns_hash, &p));
        p.expected_host_id = None;
        p.transport = HostProfile::local_default().transport;
        assert!(!entry.matches(&ns_hash, &p));
        let (retarget, cached) = RoomListCacheStore::open(Some(path.clone()), ns.into(), &[p]);
        assert!(cached.is_empty());
        flush(&retarget);
        assert!(load(&path).unwrap().entries.is_empty());
    }

    #[test]
    fn bad_files_fall_back_and_caps_preserve_other_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("room-list-cache.json");
        let keep = profile("keep");
        assert!(load(&path).is_err());
        for bytes in [
            b"not json".to_vec(),
            b"{\"schema_version\":2}".to_vec(),
            vec![b' '; MAX_BYTES + 1],
        ] {
            write_atomic(&path, &bytes).unwrap();
            let (store, cached) =
                RoomListCacheStore::open(Some(path.clone()), "ns".into(), &[keep.clone()]);
            assert!(cached.is_empty());
            store.upsert(&keep, "host".into(), rooms("Keep"));
            flush(&store);
            assert_eq!(load(&path).unwrap().entries.len(), 1);
        }
        let (store, _) = RoomListCacheStore::open(Some(path.clone()), "ns".into(), &[keep.clone()]);
        let count = profile("count");
        store.upsert(
            &count,
            "host".into(),
            vec![rooms("a").pop().unwrap(); MAX_ROOMS + 1],
        );
        store.upsert(
            &profile("bytes"),
            "host".into(),
            vec![CachedRoomEntry::new("r".repeat(MAX_BYTES), "large")],
        );
        for i in 0..MAX_ENTRIES {
            store.upsert(&profile(&format!("fill{i}")), "host".into(), rooms("fill"));
        }
        flush(&store);
        let data = load(&path).unwrap();
        let ns = hash(b"ns");
        assert_eq!(data.entries.len(), MAX_ENTRIES);
        assert_eq!(data.entries[&key(&ns, "count")].rooms.len(), MAX_ROOMS);
        assert!(!data.entries.contains_key(&key(&ns, "bytes")));
        assert_eq!(data.entries[&key(&ns, "keep")].rooms, rooms("Keep"));
        assert!(fs::metadata(&path).unwrap().len() <= MAX_BYTES as u64);
    }

    #[test]
    fn independent_writers_merge_and_fifo_delete_prunes_only_its_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("room-list-cache.json");
        let a = profile("a");
        let b = profile("b");
        let both = [a.clone(), b.clone()];
        let (first, _) = RoomListCacheStore::open(Some(path.clone()), "one".into(), &both);
        let (second, _) = RoomListCacheStore::open(Some(path.clone()), "one".into(), &both);
        let (other, _) = RoomListCacheStore::open(Some(path.clone()), "two".into(), &both);
        first.upsert(&a, "host".into(), rooms("A"));
        second.upsert(&b, "host".into(), rooms("B"));
        other.upsert(&a, "host".into(), rooms("other A"));
        flush(&first);
        flush(&second);
        flush(&other);
        assert_eq!(load(&path).unwrap().entries.len(), 3);
        first.upsert(&a, "host".into(), rooms("new A"));
        first.remove("a");
        flush(&first);
        assert_eq!(load(&path).unwrap().entries.len(), 2);
        let (pruner, _) = RoomListCacheStore::open(Some(path.clone()), "one".into(), &[]);
        flush(&pruner);
        let data = load(&path).unwrap();
        assert_eq!(data.entries.len(), 1);
        assert_eq!(
            data.entries[&key(&hash(b"two"), "a")].rooms,
            rooms("other A")
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_permissions_and_unsafe_paths() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("native");
        let path = parent.join("room-list-cache.json");
        let p = profile("remote");
        let (store, _) = RoomListCacheStore::open(Some(path.clone()), "ns".into(), &[p.clone()]);
        store.upsert(&p, "host".into(), rooms("first"));
        flush(&store);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&parent), 0o700);
        assert_eq!(mode(&path), 0o600);
        let lock_path = path.with_extension("lock");
        assert_eq!(mode(&lock_path), 0o600);
        let alias = tmp.path().join("alias");
        symlink(&parent, &alias).unwrap();
        assert!(load(&alias.join("room-list-cache.json")).is_err());
        assert!(lock(&alias.join("room-list-cache.json")).is_err());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o722)).unwrap();
        assert!(load(&path).is_err());
        assert!(lock(&path).is_err());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(lock(&path).is_err());
        fs::remove_file(&lock_path).unwrap();
        symlink(&path, lock_path).unwrap();
        assert!(lock(&path).is_err());
        let target = parent.join("real.json");
        fs::rename(&path, &target).unwrap();
        symlink(target, &path).unwrap();
        assert!(load(&path).is_err());
    }
}
