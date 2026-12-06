use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum DropInstallOutcome {
    Installed,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    UnsupportedPlatform,
    NotMainThread,
    WindowClassUnavailable,
    Failed,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum PlatformDropEvent {
    Hover {
        x: f32,
        y: f32,
    },
    Exited,
    Started {
        drop_id: u64,
        x: f32,
        y: f32,
    },
    Completed {
        drop_id: u64,
        paths: Vec<PathBuf>,
        staged_dir: StagedDropDir,
    },
    Cancelled {
        drop_id: u64,
    },
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn install_outcome(code: u8) -> DropInstallOutcome {
    use DropInstallOutcome::*;
    match code {
        0 => Installed,
        1 => NotMainThread,
        2 => WindowClassUnavailable,
        _ => Failed,
    }
}

pub(crate) fn install() -> (
    DropInstallOutcome,
    mpsc::UnboundedReceiver<PlatformDropEvent>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    #[cfg(target_os = "macos")]
    let outcome = macos::install(tx);
    #[cfg(not(target_os = "macos"))]
    let outcome = {
        drop(tx);
        DropInstallOutcome::UnsupportedPlatform
    };
    (outcome, rx)
}

pub(crate) struct StagedDropDir(Option<PathBuf>);

impl StagedDropDir {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self(dir)
    }

    pub(crate) fn commit(&mut self) -> bool {
        self.0.take().is_some()
    }
}

impl Drop for StagedDropDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            cleanup(&dir);
        }
    }
}

pub(crate) fn cleanup(staged_dir: &Path) {
    #[cfg(target_os = "macos")]
    if let Some(root) = macos::staging_root() {
        staging::cleanup(&root, staged_dir);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = staged_dir;
}

pub(crate) fn prune() {
    #[cfg(target_os = "macos")]
    if let Some(root) = macos::staging_root() {
        staging::prune(&root);
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) mod staging {
    use std::{
        fs,
        path::Path,
        time::{Duration, SystemTime},
    };

    fn batch(root: &Path, dir: &Path) -> Option<fs::Metadata> {
        if dir.parent()? != root || !dir.file_name()?.as_encoded_bytes().starts_with(b"drop-") {
            return None;
        }
        let meta = dir.symlink_metadata().ok()?;
        (meta.is_dir() && dir.canonicalize().ok()? == dir).then_some(meta)
    }

    fn valid_root(root: &Path) -> bool {
        root.symlink_metadata().is_ok_and(|m| m.is_dir())
            && root.canonicalize().is_ok_and(|p| p == root)
    }

    pub(in crate::file_drop) fn cleanup(root: &Path, dir: &Path) {
        if valid_root(root) && batch(root, dir).is_some() {
            // remove_dir_all unlinks, rather than traverses, symlinks inside the batch.
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub(in crate::file_drop) fn prune(root: &Path) {
        const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
        if !valid_root(root) {
            return;
        }
        let Ok(entries) = root.read_dir() else { return };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let dir = entry.path();
            if batch(root, &dir)
                .and_then(|m| m.modified().ok())
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age > RETENTION)
            {
                cleanup(root, &dir);
            }
        }
    }
}

#[cfg(all(target_os = "macos", test))]
pub(crate) fn test_batch() -> tempfile::TempDir {
    use std::os::unix::fs::DirBuilderExt;
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let root = temp.join("ddg-file-drops");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .unwrap();
    assert_eq!(macos::staging_root().as_ref(), Some(&root));
    tempfile::Builder::new()
        .prefix("drop-test-")
        .tempdir_in(root)
        .unwrap()
}

#[cfg(target_os = "macos")]
pub(super) mod macos {
    use super::{
        DropInstallOutcome, PathBuf, PlatformDropEvent, StagedDropDir, cleanup, install_outcome,
        mpsc,
    };
    use std::{
        ffi::{CStr, OsStr, c_char},
        os::unix::ffi::OsStrExt,
        sync::Mutex,
    };

    pub(in crate::file_drop) type Emit =
        unsafe extern "C" fn(u8, u64, f32, f32, *const *const c_char, usize, *const c_char);
    static EVENTS: Mutex<Option<mpsc::UnboundedSender<PlatformDropEvent>>> = Mutex::new(None);

    unsafe extern "C" {
        fn ddg_file_drop_install(emit: Emit) -> u8;
        fn ddg_file_drop_root(path: *mut c_char) -> bool;
    }

    pub(super) fn install(tx: mpsc::UnboundedSender<PlatformDropEvent>) -> DropInstallOutcome {
        // SAFETY: the native installer rejects non-main calls before changing methods.
        let outcome = install_outcome(unsafe { ddg_file_drop_install(emit) });
        if outcome == DropInstallOutcome::Installed {
            *EVENTS.lock().unwrap() = Some(tx);
        }
        outcome
    }

    pub(super) fn staging_root() -> Option<PathBuf> {
        let mut path = [0; libc::PATH_MAX as usize];
        // SAFETY: caller provides PATH_MAX writable bytes; on success native NUL-terminates.
        unsafe { ddg_file_drop_root(path.as_mut_ptr()).then(|| copy_path(path.as_ptr())) }
    }

    pub(in crate::file_drop) unsafe fn copy_path(path: *const c_char) -> PathBuf {
        // SAFETY: caller guarantees a live NUL-terminated C string.
        PathBuf::from(OsStr::from_bytes(
            unsafe { CStr::from_ptr(path) }.to_bytes(),
        ))
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn ddg_file_drop_cleanup(dir: *const c_char) {
        let _ = std::panic::catch_unwind(|| cleanup(&unsafe { copy_path(dir) }));
    }

    unsafe extern "C" fn emit(
        kind: u8,
        drop_id: u64,
        x: f32,
        y: f32,
        paths: *const *const c_char,
        count: usize,
        staged_dir: *const c_char,
    ) {
        let _ = std::panic::catch_unwind(|| {
            let event = match kind {
                0 => PlatformDropEvent::Hover { x, y },
                1 => PlatformDropEvent::Exited,
                2 => PlatformDropEvent::Started { drop_id, x, y },
                3 => PlatformDropEvent::Completed {
                    drop_id,
                    // SAFETY: native provides a nonempty array of live C strings for Completed.
                    paths: unsafe { std::slice::from_raw_parts(paths, count) }
                        .iter()
                        .map(|p| unsafe { copy_path(*p) })
                        .collect(),
                    staged_dir: StagedDropDir::new(
                        (!staged_dir.is_null()).then(|| unsafe { copy_path(staged_dir) }),
                    ),
                },
                4 => PlatformDropEvent::Cancelled { drop_id },
                _ => return,
            };
            let tx = EVENTS.lock().unwrap().clone();
            if let Some(tx) = tx {
                // Dropping an unsent event also drops its staging guard.
                let _ = tx.send(event);
            }
        });
    }
}
