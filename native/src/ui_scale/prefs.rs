use super::model::{NotificationPrefs, UI_PREFS_SCHEMA_VERSION, UiPrefs, UiScale};
#[cfg(windows)]
use ddg_agents_os::fs::ensure_private_dir;
use ddg_agents_os::{fs::write_atomic, lock::FileLock};
use gpui::private::serde_json;
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::fs::{DirBuilder, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

pub(super) const UI_PREFS_MAX_BYTES: usize = 64 * 1024;
pub(crate) const UI_PREFS_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

impl UiPrefs {
    pub fn default_path() -> Option<PathBuf> {
        ddg_agents_os::paths::config_dir()
            .ok()
            .map(|dir| dir.join("ui.json"))
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_default()
    }

    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        let mut bytes = Vec::new();
        #[cfg(unix)]
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        #[cfg(windows)]
        let file = ddg_agents_os::fs::open_regular(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("UI preferences are not a regular file"));
        }
        file.take((UI_PREFS_MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > UI_PREFS_MAX_BYTES {
            return Err(io::Error::other("UI preferences exceed 64 KiB"));
        }
        let mut prefs: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if prefs.schema_version != UI_PREFS_SCHEMA_VERSION {
            return Err(io::Error::other("unsupported UI preferences version"));
        }
        prefs.ui_scale_pct = UiScale::from_percent(prefs.ui_scale_pct).percent();
        prefs.pinned_agents.truncate(256);
        Ok(prefs)
    }

    pub(crate) fn load_or_missing(path: &Path) -> io::Result<Self> {
        match Self::load(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            result => result,
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let _lock = Self::lock(path, Duration::ZERO)?;
        let latest = Self::load_or_missing(path)?;
        let mut next = self.clone();
        next.seeded_preset_ids.extend(latest.seeded_preset_ids);
        next.dismissed_link_offers
            .extend(latest.dismissed_link_offers);
        next.notifications = latest.notifications;
        next.write_locked(path)
    }

    pub(crate) fn update_notifications(
        path: Option<&Path>,
        mutate: impl FnOnce(&mut NotificationPrefs),
    ) -> io::Result<Self> {
        let path = path.ok_or_else(|| io::Error::other("UI settings path unavailable"))?;
        let _lock = Self::lock(path, Duration::ZERO)?;
        let mut latest = Self::load_or_missing(path)?;
        mutate(&mut latest.notifications);
        latest.write_locked(path)?;
        Ok(latest)
    }

    /// Append under the same lock as normal settings writes, retaining the
    /// latest other prefs. The caller owns only IDs newly written here.
    pub(crate) fn reserve_preset_ids(
        path: &Path,
        timeout: Duration,
        propose: impl FnOnce(&mut BTreeSet<String>),
    ) -> io::Result<BTreeSet<String>> {
        let _lock = Self::lock(path, timeout)?;
        let mut latest = Self::load_or_missing(path)?;
        let mut proposed = latest.seeded_preset_ids.clone();
        propose(&mut proposed);
        let added: BTreeSet<_> = proposed
            .difference(&latest.seeded_preset_ids)
            .cloned()
            .collect();
        if !added.is_empty() {
            latest.seeded_preset_ids.extend(proposed);
            latest.write_locked(path)?;
        }
        Ok(added)
    }

    pub(super) fn lock(path: &Path, timeout: Duration) -> io::Result<FileLock> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        let lock_path = path.with_extension("lock");
        #[cfg(unix)]
        {
            let parent = parent.unwrap_or_else(|| Path::new("."));
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            let dir = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(parent)?;
            let meta = dir.metadata()?;
            // SAFETY: geteuid takes no arguments and has no preconditions.
            let owner = unsafe { libc::geteuid() };
            if meta.uid() != owner || meta.mode() & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe UI settings directory",
                ));
            }
            match fs::symlink_metadata(&lock_path) {
                Ok(meta) if !meta.is_file() || meta.uid() != owner || meta.mode() & 0o077 != 0 => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "unsafe UI settings lock",
                    ));
                }
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
        }
        #[cfg(windows)]
        if let Some(parent) = parent {
            ensure_private_dir(parent)?;
        }
        if timeout.is_zero() {
            return FileLock::try_lock_exclusive(&lock_path);
        }
        let start = Instant::now();
        loop {
            match FileLock::try_lock_exclusive(&lock_path) {
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for UI settings lock",
                ));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    fn write_locked(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() > UI_PREFS_MAX_BYTES {
            return Err(io::Error::other("UI preferences exceed 64 KiB"));
        }
        write_atomic(path, &bytes)
    }
}
