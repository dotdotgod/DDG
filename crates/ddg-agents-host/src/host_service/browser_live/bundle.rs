use super::{Path, PathBuf, RpcError, unavailable};

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
use ddg_agents_os::lock::FileLock;
#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
};

#[cfg(ddg_host_browser_embedded)]
include!(concat!(env!("OUT_DIR"), "/ddg-host-browser.rs"));

#[cfg(ddg_host_browser_embedded)]
unsafe extern "C" {
    #[link_name = "ddg_host_browser_archive"]
    static HOST_BROWSER_ARCHIVE: [u8; ARCHIVE_LEN];
}

#[cfg(ddg_host_browser_embedded)]
fn embedded_archive() -> &'static [u8] {
    // SAFETY: build.rs links a read-only object whose assembler checks this symbol's exact size.
    unsafe { &HOST_BROWSER_ARCHIVE }
}

#[derive(Default)]
pub(super) struct BrowserBundle {
    #[cfg(ddg_host_browser_embedded)]
    pending: Option<tokio::task::JoinHandle<io::Result<BundleDirectory>>>,
    #[cfg(ddg_host_browser_embedded)]
    ready: Option<BundleDirectory>,
}

impl BrowserBundle {
    pub(super) async fn resolve(
        &mut self,
        state_dir: &Path,
    ) -> Result<(PathBuf, PathBuf), RpcError> {
        #[cfg(ddg_host_browser_embedded)]
        {
            if self.ready.is_none() {
                let pending = self.pending.get_or_insert_with(|| {
                    let state_dir = state_dir.to_owned();
                    tokio::task::spawn_blocking(move || {
                        BundleDirectory::extract(&state_dir, embedded_archive())
                    })
                });
                // Keep the single extraction in flight if the waiting RPC times out.
                let result = pending.await;
                self.pending = None;
                self.ready = Some(
                    result
                        .map_err(|_| unavailable())?
                        .map_err(|_| unavailable())?,
                );
            }
            let root = self.ready.as_ref().unwrap().root();
            Ok((root.join("node"), root.join("host-browser.mjs")))
        }
        #[cfg(not(ddg_host_browser_embedded))]
        {
            let _ = state_dir;
            let (node, entry) = ddg_agents_transport::service_bridge::resolve_bundled_browser()
                .map_err(|_| unavailable())?;
            let entry = entry.with_file_name("host-browser.mjs");
            if !std::fs::symlink_metadata(&entry).is_ok_and(|m| m.is_file()) {
                return Err(unavailable());
            }
            Ok((node, entry))
        }
    }
}

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
struct BundleDirectory {
    dir: PathBuf,
    _lock: FileLock,
}

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
impl BundleDirectory {
    fn root(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    fn extract(state_dir: &Path, archive: &[u8]) -> io::Result<Self> {
        ddg_agents_os::fs::ensure_private_dir(state_dir)?;
        let parent = state_dir.join("host-browser-bundle");
        ddg_agents_os::fs::ensure_private_dir(&parent)?;
        let lock = FileLock::try_lock_exclusive(&parent.join("lock"))?;
        let previous = parent.join("previous");
        remove_previous(&parent, &previous)?;
        let name = format!("kit-{}", uuid::Uuid::new_v4().simple());
        // Record the name before creating the directory; read the marker without following it.
        symlink(&name, &previous)?;
        let dir = parent.join(name);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let bundle = Self { dir, _lock: lock };
        let root = bundle.root();
        ddg_agents_update::archive::extract_tar_gz(archive, &root).map_err(io::Error::other)?;
        verify_tree(&bundle.dir)?;
        if !fs::symlink_metadata(root.join("notices"))?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing browser bundle notices",
            ));
        }
        for (name, executable) in [
            ("node", true),
            ("host-browser.mjs", false),
            ("runtime.mjs", false),
            ("embedded.mjs", false),
            ("chromium/chromium", true),
        ] {
            let info = fs::symlink_metadata(root.join(name))?;
            if !info.is_file() || executable && info.permissions().mode() & 0o100 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid host browser bundle file",
                ));
            }
        }
        Ok(bundle)
    }
}

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
fn remove_previous(parent: &Path, marker: &Path) -> io::Result<()> {
    let name = match fs::read_link(marker) {
        Ok(name) => name,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !name
        .to_str()
        .and_then(|s| s.strip_prefix("kit-"))
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid browser bundle marker",
        ));
    }
    let dir = parent.join(name);
    match fs::symlink_metadata(&dir) {
        Ok(info) => {
            // SAFETY: geteuid has no preconditions.
            if !info.is_dir()
                || info.mode() & 0o7777 != 0o700
                || info.uid() != unsafe { libc::geteuid() }
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid stale browser bundle directory",
                ));
            }
            verify_tree(&dir)?;
            fs::remove_dir_all(dir)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::remove_file(marker)
}

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
fn verify_tree(dir: &Path) -> io::Result<()> {
    // Plus the extractor's runtime/ root. The updater accepts some links; the Host kit never does.
    let mut remaining = ddg_agents_update::archive::MAX_ENTRIES + 1;
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if remaining == 0 || !kind.is_dir() && !kind.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid host browser bundle tree",
                ));
            }
            remaining -= 1;
            if kind.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(any(ddg_host_browser_embedded, all(test, unix)))]
impl Drop for BundleDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn browser_live_bundle_requires_regular_executables_and_cleans_owned_staging() {
        let state = tempfile::tempdir().unwrap();
        let payload = tempfile::tempdir().unwrap();
        for dir in ["chromium", "notices"] {
            fs::create_dir(payload.path().join(dir)).unwrap();
        }
        let files = [
            "node",
            "host-browser.mjs",
            "runtime.mjs",
            "embedded.mjs",
            "chromium/chromium",
        ];
        for file in files {
            fs::write(payload.path().join(file), b"test").unwrap();
        }
        let archive_path = state.path().join("test.tar.gz");
        let package = || {
            let output = std::process::Command::new("tar")
                .arg("-czf")
                .arg(&archive_path)
                .args(["--format=ustar", "-C"])
                .arg(payload.path())
                .args([
                    "node",
                    "host-browser.mjs",
                    "runtime.mjs",
                    "embedded.mjs",
                    "chromium",
                    "notices",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            fs::read(&archive_path).unwrap()
        };
        let parent = state.path().join("host-browser-bundle");
        assert!(BundleDirectory::extract(state.path(), &package()).is_err());
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 2); // lock and marker, no partial tree
        for file in ["node", "chromium/chromium"] {
            fs::set_permissions(payload.path().join(file), fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let archive = package();
        let first = BundleDirectory::extract(state.path(), &archive).unwrap();
        let old_dir = first.dir.clone();
        assert_eq!(fs::metadata(&old_dir).unwrap().mode() & 0o777, 0o700);
        assert!(BundleDirectory::extract(state.path(), &archive).is_err());
        assert!(first.root().join("node").is_file());

        drop(first);
        assert!(!old_dir.exists());
        // Simulate a previous process exiting with the recorded directory still present.
        fs::DirBuilder::new().mode(0o700).create(&old_dir).unwrap();
        fs::write(old_dir.join("partial"), b"stale").unwrap();
        let second = BundleDirectory::extract(state.path(), &archive).unwrap();
        let new_dir = second.dir.clone();
        assert_ne!(old_dir, new_dir);
        assert!(!old_dir.exists());
        drop(second);
        assert!(!new_dir.exists());

        // A forged target must not make cleanup follow a link out of the private staging area.
        symlink(payload.path(), &new_dir).unwrap();
        assert!(BundleDirectory::extract(state.path(), &archive).is_err());
        assert!(payload.path().join("node").is_file());
    }
}
