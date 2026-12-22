use crate::{Error, Result, origin::Audience};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs::File, path::PathBuf, sync::Arc, time::Duration};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("OS keyring is unavailable")]
    KeyringUnavailable,
    #[error("OS keyring is locked, denied or inaccessible")]
    KeyringLockedOrDenied,
    #[error("secret directory, file or lock is unsafe")]
    UnsafePath,
    #[error("secret storage operation failed")]
    Io,
    #[error("invalid secret storage record")]
    Record,
}
type SResult<T> = std::result::Result<T, StoreError>;

/// Backend selection is fixed for the lifetime of this handle. I/O failures on
/// the selected backend never cause a runtime downgrade.
#[derive(Clone)]
pub struct Store {
    backend: Backend,
    #[cfg(test)]
    read_count: Arc<AtomicUsize>,
    #[cfg(any(test, feature = "test-store"))]
    before_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Clone)]
enum Backend {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Keyring(PathBuf),
    #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
    File(PathBuf),
}

impl Store {
    /// `state_dir` is used solely for Linux headless fallback. It cannot
    /// redirect locks for the platform keyring.
    pub async fn platform(state_dir: PathBuf) -> Result<Self> {
        blocking(move || {
            #[cfg(target_os = "linux")]
            {
                let headless = ["DISPLAY", "WAYLAND_DISPLAY"]
                    .iter()
                    .all(|name| std::env::var_os(name).is_none_or(|s| s.is_empty()));
                select_linux(linux_keyring(), headless, state_dir)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = state_dir;
                platform_backend()
            }
        })
        .await
    }

    #[cfg(all(unix, any(test, feature = "test-store")))]
    pub fn fixture(dir: PathBuf) -> Self {
        Self {
            backend: Backend::File(dir),
            #[cfg(test)]
            read_count: Arc::default(),
            before_write: None,
        }
    }

    #[cfg(all(unix, any(test, feature = "test-store")))]
    pub fn with_write_hook(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        assert!(matches!(self.backend, Backend::File(_)));
        self.before_write = Some(Arc::new(hook));
        self
    }

    #[cfg(test)]
    pub(crate) fn read_count(&self) -> usize {
        self.read_count.load(Ordering::Relaxed)
    }

    pub(crate) async fn lock(&self, audience: &Audience) -> Result<Locked> {
        let store = self.clone();
        let name = item_name(audience);
        let domain = blocking(move || Ok(Domain::open(store, &format!("{name}.lock"))?)).await?;
        loop {
            match domain.lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(_) => return Err(StoreError::Io.into()),
            }
        }
        Ok(Locked {
            domain: Arc::new(domain),
            audience: audience.clone(),
            operation: None,
            #[cfg(any(test, feature = "test-store"))]
            before_write: self.before_write.clone(),
        })
    }
}

fn item_name(a: &Audience) -> String {
    // ':' is not portable in filenames. The envelope still carries the exact audience.
    use sha2::{Digest, Sha256};
    format!(
        "{}__{:x}",
        a.service(),
        Sha256::digest(a.account().as_bytes())
    )
}

fn platform_backend() -> Result<Store> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        Ok(Store {
            backend: Backend::Keyring(keyring_lock_root()?),
            #[cfg(test)]
            read_count: Arc::default(),
            #[cfg(any(test, feature = "test-store"))]
            before_write: None,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(StoreError::KeyringUnavailable.into())
    }
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn select_linux(probe: SResult<()>, headless: bool, state_dir: PathBuf) -> Result<Store> {
    match probe {
        Ok(()) => platform_backend(),
        Err(StoreError::KeyringUnavailable) if headless => Ok(Store {
            backend: Backend::File(private::linux_root(
                &state_dir,
                std::env::var_os("HOME")
                    .as_deref()
                    .map(std::path::Path::new),
            )?),
            #[cfg(test)]
            read_count: Arc::default(),
            #[cfg(any(test, feature = "test-store"))]
            before_write: None,
        }),
        Err(err) => Err(err.into()),
    }
}

#[cfg(target_os = "linux")]
fn linux_keyring() -> SResult<()> {
    use zbus::{
        blocking::{Connection, fdo::DBusProxy},
        names::BusName,
    };
    let connection = Connection::session().map_err(|error| match error {
        // A missing/refused default socket is affirmative absence, unlike an
        // inaccessible or misconfigured explicitly supplied session bus.
        zbus::Error::InputOutput(e)
            if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
                && matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
        {
            StoreError::KeyringUnavailable
        }
        _ => StoreError::KeyringLockedOrDenied,
    })?;
    let bus = DBusProxy::new(&connection).map_err(|_| StoreError::KeyringLockedOrDenied)?;
    let denied = |_| StoreError::KeyringLockedOrDenied;
    let service = BusName::from_static_str("org.freedesktop.secrets").expect("static D-Bus name");
    if bus.name_has_owner(service.clone()).map_err(denied)?
        || bus
            .list_activatable_names()
            .map_err(denied)?
            .iter()
            .any(|s| s.as_str() == service.as_str())
    {
        Ok(())
    } else {
        Err(StoreError::KeyringUnavailable)
    }
}

#[cfg(unix)]
fn keyring_lock_root() -> SResult<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt,
    };
    // HOME, XDG_CACHE_HOME and DDG_STATE_DIR can differ between processes
    // using the same keychain. Use the OS account's home, not the environment.
    let home = (|| {
        let mut passwd = MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        let mut buf = vec![0u8; 16384];
        // SAFETY: passwd, buffer and result pointer are valid for the call.
        let status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                passwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found,
            )
        };
        if status != 0 || found.is_null() {
            return Err(StoreError::Io);
        }
        // SAFETY: non-null result means passwd and its strings were initialized.
        let dir = unsafe { CStr::from_ptr(passwd.assume_init().pw_dir) };
        Ok(PathBuf::from(OsStr::from_bytes(dir.to_bytes())))
    })()?;
    let home = home.canonicalize().map_err(|_| StoreError::UnsafePath)?;
    Ok(if cfg!(target_os = "macos") {
        home.join("Library/Caches/ddg-cloud-locks")
    } else {
        home.join(".cache/ddg-cloud-locks")
    })
}

#[cfg(windows)]
fn keyring_lock_root() -> SResult<PathBuf> {
    Ok(dirs::cache_dir()
        .ok_or(StoreError::Io)?
        .join("ddg-cloud-locks"))
}

struct Domain {
    backend: Backend,
    #[cfg(test)]
    read_count: Arc<AtomicUsize>,
    #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
    dir: File,
    lock: File,
}

impl Domain {
    fn open(store: Store, lock_name: &str) -> SResult<Self> {
        let backend = store.backend;
        #[allow(clippy::infallible_destructuring_match)]
        // some targets have only the platform backend
        let root = match &backend {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Backend::Keyring(root) => root,
            #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
            Backend::File(root) => root,
        };
        #[cfg(unix)]
        {
            let dir = private::directory(root)?;
            let lock =
                private::open(&dir, lock_name, private::Open::Lock)?.ok_or(StoreError::Io)?;
            Ok(Self {
                backend,
                #[cfg(test)]
                read_count: store.read_count,
                #[cfg(any(target_os = "linux", test, feature = "test-store"))]
                dir,
                lock,
            })
        }
        #[cfg(windows)]
        {
            std::fs::create_dir_all(root).map_err(|_| StoreError::Io)?;
            let lock = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join(lock_name))
                .map_err(|_| StoreError::Io)?;
            Ok(Self {
                backend,
                #[cfg(test)]
                read_count: store.read_count,
                lock,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (root, lock_name);
            Err(StoreError::KeyringUnavailable)
        }
    }

    fn read(&self, a: &Audience) -> SResult<Option<Zeroizing<Vec<u8>>>> {
        #[cfg(test)]
        self.read_count.fetch_add(1, Ordering::Relaxed);
        match self.backend {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Backend::Keyring(_) => match entry(a)?.get_secret() {
                Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(_) => Err(StoreError::KeyringLockedOrDenied),
            },
            #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
            Backend::File(_) => private::read(&self.dir, &secret_name(a)),
        }
    }

    fn write(&self, a: &Audience, bytes: &[u8]) -> SResult<()> {
        match self.backend {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Backend::Keyring(_) => entry(a)?
                .set_secret(bytes)
                .map_err(|_| StoreError::KeyringLockedOrDenied),
            #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
            Backend::File(_) => private::write(&self.dir, &secret_name(a), bytes),
        }
    }

    fn clear(&self, a: &Audience) -> SResult<()> {
        match self.backend {
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Backend::Keyring(_) => entry(a)?
                .delete_credential()
                .map_err(|_| StoreError::KeyringLockedOrDenied),
            #[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
            Backend::File(_) => private::remove(&self.dir, &secret_name(a)),
        }
    }
}

#[cfg(any(target_os = "linux", all(unix, any(test, feature = "test-store"))))]
fn secret_name(a: &Audience) -> String {
    format!("{}.secret", item_name(a))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn entry(a: &Audience) -> SResult<keyring::Entry> {
    #[cfg(target_os = "macos")]
    use keyring::macos::MacCredential as Credential;
    #[cfg(target_os = "linux")]
    use keyring::secret_service::SsCredential as Credential;
    #[cfg(windows)]
    use keyring::windows::WinCredential as Credential;
    // Windows generic targets are case-insensitive; encode the account to
    // avoid aliasing between two differently cased host IDs.
    let account = if cfg!(windows) {
        item_name(a)
    } else {
        a.account()
    };
    let credential = Credential::new_with_target(None, a.service(), &account)
        .map_err(|_| StoreError::KeyringLockedOrDenied)?;
    Ok(keyring::Entry::new_with_credential(Box::new(credential)))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| StoreError::Io)?
}

pub(crate) struct Locked {
    domain: Arc<Domain>,
    audience: Audience,
    operation: Option<crate::control::Operation>,
    #[cfg(any(test, feature = "test-store"))]
    before_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored<T> {
    schema_version: u8,
    purpose: String,
    origin: String,
    host_id: Option<String>,
    record: T,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a, T> {
    schema_version: u8,
    purpose: &'a str,
    origin: &'a str,
    host_id: Option<&'a str>,
    record: T,
}

impl Locked {
    pub(crate) fn control(&mut self, operation: Option<crate::control::Operation>) {
        self.operation = operation;
    }

    async fn mutate(
        &self,
        op: impl FnOnce(&Domain, &Audience) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let writer = self
            .operation
            .as_ref()
            .map(|op| op.begin_write())
            .transpose()?;
        #[cfg(any(test, feature = "test-store"))]
        let before_write = self.before_write.clone();
        self.run(move |d, a| {
            let _writer = writer;
            #[cfg(any(test, feature = "test-store"))]
            if let Some(hook) = before_write {
                hook();
            }
            op(d, a)
        })
        .await
    }

    fn decode<T: DeserializeOwned>(bytes: &[u8], a: &Audience) -> Result<T> {
        let env: Stored<T> = serde_json::from_slice(bytes).map_err(|_| StoreError::Record)?;
        if env.schema_version != 1 {
            return Err(StoreError::Record.into());
        }
        if env.origin != a.origin().as_str()
            || env.purpose != a.purpose_name()
            || env.host_id.as_deref() != a.host_id()
        {
            return Err(Error::Audience);
        }
        Ok(env.record)
    }

    async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Domain, &Audience) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let domain = self.domain.clone();
        let audience = self.audience.clone();
        // Cancellation of the awaiting future cannot release the lock while
        // a blocking operation is still touching this item.
        blocking(move || op(&domain, &audience)).await
    }

    pub(crate) async fn read<T: DeserializeOwned + Send + 'static>(&self) -> Result<Option<T>> {
        let read = self.run(|d, a| d.read(a)?.map(|bytes| Self::decode(&bytes, a)).transpose());
        match &self.operation {
            Some(op) => op.cancellable(read).await,
            None => read.await,
        }
    }

    pub(crate) async fn write<T: Serialize + Send + 'static>(&self, record: T) -> Result<()> {
        self.mutate(move |d, a| {
            if let Some(old) = d.read(a)? {
                Self::decode::<serde::de::IgnoredAny>(&old, a)?;
            }
            let bytes = Zeroizing::new(
                serde_json::to_vec(&Envelope {
                    schema_version: 1,
                    purpose: a.purpose_name(),
                    origin: a.origin().as_str(),
                    host_id: a.host_id(),
                    record,
                })
                .map_err(|_| StoreError::Record)?,
            );
            d.write(a, &bytes)?;
            Ok(())
        })
        .await
    }

    // Callers needing conditional deletion must read & compare the record
    // (including machine/session ID) while holding this very same lock.
    pub(crate) async fn clear(&self) -> Result<()> {
        self.mutate(|d, a| {
            if let Some(old) = d.read(a)? {
                Self::decode::<serde::de::IgnoredAny>(&old, a)?;
                d.clear(a)?;
            }
            Ok(())
        })
        .await
    }
}

#[cfg(unix)]
mod private {
    use super::{SResult, StoreError};
    use rustix::{
        fs::{self, CWD, Mode, OFlags},
        io::Errno,
        process::geteuid,
    };
    #[cfg(any(target_os = "linux", test, feature = "test-store"))]
    use std::io::{Read, Write};
    use std::{
        fs::File,
        path::{Component, Path},
    };
    #[cfg(any(target_os = "linux", test, feature = "test-store"))]
    use zeroize::Zeroizing;

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE: OFlags = OFlags::NOFOLLOW
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC);
    const OWNER_DIR: Mode = Mode::from_raw_mode(0o700);
    const OWNER_FILE: Mode = Mode::from_raw_mode(0o600);

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn linux_root(state: &Path, home: Option<&Path>) -> SResult<std::path::PathBuf> {
        let original = state.join("cloud-secrets");
        let Some(home) = home.filter(|h| h.is_absolute() && state == h.join(".local/state/ddg"))
        else {
            return Ok(original);
        };
        let alternate = home.join(".ddg-cloud-secrets");
        let pinned = match alternate.symlink_metadata() {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(StoreError::UnsafePath),
        };
        // Probe for conflicts without following links or creating anything under .local.
        let mut parent = None;
        for name in [".local", "state", "ddg", "cloud-secrets"] {
            let next = match &parent {
                None => fs::openat(CWD, home.join(name), DIR, Mode::empty()),
                Some(dir) => fs::openat(dir, name, DIR, Mode::empty()),
            };
            let dir = match next {
                Ok(fd) => File::from(fd),
                Err(Errno::NOENT) if parent.is_none() && !pinned => return Ok(original),
                Err(Errno::NOENT) => break,
                Err(_) => return Err(StoreError::UnsafePath),
            };
            if name == ".local" {
                let st = fs::fstat(&dir).map_err(|_| StoreError::Io)?;
                if !pinned && (st.st_mode & 0o022 == 0 || st.st_mode & 0o1000 != 0) {
                    return Ok(original);
                }
                if st.st_uid != geteuid().as_raw() {
                    return Err(StoreError::UnsafePath);
                }
            } else if name == "cloud-secrets" {
                return Err(StoreError::UnsafePath);
            }
            parent = Some(dir);
        }
        // The private directory itself pins the selection across permission changes.
        directory(&alternate)?;
        Ok(alternate)
    }

    pub(super) fn directory(path: &Path) -> SResult<File> {
        if !path.is_absolute() {
            return Err(StoreError::UnsafePath);
        }
        let mut dir = File::from(
            fs::openat(CWD, "/", DIR, Mode::empty()).map_err(|_| StoreError::UnsafePath)?,
        );
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let name = match part {
                Component::RootDir => continue,
                Component::Normal(name) => name,
                _ => return Err(StoreError::UnsafePath),
            };
            // For existing ancestors, a foreign unprivileged writer must not
            // be able to replace the private directory or split its locks.
            let st = fs::fstat(&dir).map_err(|_| StoreError::Io)?;
            if (st.st_uid != 0 && st.st_uid != geteuid().as_raw())
                || (st.st_mode & 0o022 != 0 && st.st_mode & 0o1000 == 0)
            {
                return Err(StoreError::UnsafePath);
            }
            dir = File::from(
                match fs::openat(&dir, name, DIR, Mode::empty()) {
                    Err(Errno::NOENT) => {
                        match fs::mkdirat(&dir, name, OWNER_DIR) {
                            Ok(()) | Err(Errno::EXIST) => (),
                            Err(_) => return Err(StoreError::Io),
                        }
                        dir.sync_all().map_err(|_| StoreError::Io)?;
                        fs::openat(&dir, name, DIR, Mode::empty())
                    }
                    other => other,
                }
                .map_err(|_| StoreError::UnsafePath)?,
            );
            if parts.peek().is_none() {
                let st = fs::fstat(&dir).map_err(|_| StoreError::Io)?;
                check(st.st_uid, st.st_mode.into(), 0o700)?;
                return Ok(dir);
            }
        }
        Err(StoreError::UnsafePath)
    }

    pub(super) enum Open {
        Lock,
        #[cfg(any(target_os = "linux", test, feature = "test-store"))]
        Read,
        #[cfg(any(target_os = "linux", test, feature = "test-store"))]
        Temp,
    }

    pub(super) fn open(dir: &File, name: &str, mode: Open) -> SResult<Option<File>> {
        let flags = match mode {
            Open::Lock => OFlags::RDWR | OFlags::CREATE,
            #[cfg(any(target_os = "linux", test, feature = "test-store"))]
            Open::Read => OFlags::RDONLY,
            #[cfg(any(target_os = "linux", test, feature = "test-store"))]
            Open::Temp => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        };
        match fs::openat(dir, name, FILE | flags, OWNER_FILE) {
            Ok(fd) => {
                let st = fs::fstat(&fd).map_err(|_| StoreError::Io)?;
                if fs::FileType::from_raw_mode(st.st_mode) != fs::FileType::RegularFile
                    || st.st_nlink != 1
                {
                    return Err(StoreError::UnsafePath);
                }
                check(st.st_uid, st.st_mode.into(), 0o600)?;
                Ok(Some(fd.into()))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(StoreError::UnsafePath),
        }
    }

    pub(super) fn check(uid: u32, mode: u32, expected: u32) -> SResult<()> {
        if uid == geteuid().as_raw() && mode & 0o7777 == expected {
            Ok(())
        } else {
            Err(StoreError::UnsafePath)
        }
    }

    #[cfg(any(target_os = "linux", test, feature = "test-store"))]
    pub(super) fn read(dir: &File, name: &str) -> SResult<Option<Zeroizing<Vec<u8>>>> {
        let Some(mut file) = open(dir, name, Open::Read)? else {
            return Ok(None);
        };
        let mut bytes = Zeroizing::new(Vec::new());
        file.read_to_end(&mut bytes).map_err(|_| StoreError::Io)?;
        Ok(Some(bytes))
    }

    #[cfg(any(target_os = "linux", test, feature = "test-store"))]
    pub(super) fn write(dir: &File, name: &str, bytes: &[u8]) -> SResult<()> {
        let temp = format!(
            ".{}.tmp",
            crate::Secret::random("").map_err(|_| StoreError::Io)?.raw()
        );
        let mut file = open(dir, &temp, Open::Temp)?.ok_or(StoreError::Io)?;
        let result = (|| {
            file.write_all(bytes).map_err(|_| StoreError::Io)?;
            file.sync_all().map_err(|_| StoreError::Io)?;
            fs::renameat(dir, temp.as_str(), dir, name).map_err(|_| StoreError::Io)?;
            dir.sync_all().map_err(|_| StoreError::Io)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(dir, temp.as_str(), fs::AtFlags::empty());
        }
        result
    }

    #[cfg(any(target_os = "linux", test, feature = "test-store"))]
    pub(super) fn remove(dir: &File, name: &str) -> SResult<()> {
        fs::unlinkat(dir, name, fs::AtFlags::empty()).map_err(|_| StoreError::Io)?;
        dir.sync_all().map_err(|_| StoreError::Io)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        origin::{OperatorKind, Origin},
        tests::fixture_store,
    };
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn audience() -> Audience {
        Audience::operator(
            Origin::parse("https://a.example").unwrap(),
            OperatorKind::Cli,
        )
    }

    #[test]
    fn only_affirmative_headless_absence_selects_files() {
        let (dir, _) = fixture_store();
        for headless in [false, true] {
            assert!(matches!(
                select_linux(
                    Err(StoreError::KeyringLockedOrDenied),
                    headless,
                    dir.path().into()
                ),
                Err(Error::Store(StoreError::KeyringLockedOrDenied))
            ));
        }
        assert!(matches!(
            select_linux(
                Err(StoreError::KeyringUnavailable),
                false,
                dir.path().into()
            ),
            Err(Error::Store(StoreError::KeyringUnavailable))
        ));
        let store =
            select_linux(Err(StoreError::KeyringUnavailable), true, dir.path().into()).unwrap();
        assert!(
            matches!(store.backend, Backend::File(root) if root == dir.path().join("cloud-secrets"))
        );
        let (other, _) = fixture_store();
        let first = select_linux(Ok(()), true, dir.path().into()).unwrap();
        let second = select_linux(Ok(()), true, other.path().into()).unwrap();
        assert!(
            matches!((first.backend, second.backend), (Backend::Keyring(a), Backend::Keyring(b)) if a == b)
        );
        assert!(!dir.path().join("cloud-secrets").exists());
    }

    #[tokio::test]
    async fn fallback_rejects_loose_modes_and_symlinks_without_repair() {
        let (scratch, _) = fixture_store();
        let base = scratch.path().canonicalize().unwrap();
        let root = base.join("secrets");
        let a = audience();
        let store = Store::fixture(root.clone());
        let lock = store.lock(&a).await.unwrap();
        lock.write(7u32).await.unwrap();
        drop(lock);
        let file = root.join(secret_name(&a));
        let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&file), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let lock = store.lock(&a).await.unwrap();
        assert_eq!(
            lock.read::<u32>().await.unwrap_err(),
            Error::Store(StoreError::UnsafePath)
        );
        assert_eq!(
            lock.clear().await.unwrap_err(),
            Error::Store(StoreError::UnsafePath)
        );
        assert_eq!(mode(&file), 0o644);
        std::fs::rename(&file, base.join("original")).unwrap();
        symlink(base.join("original"), &file).unwrap();
        assert_eq!(
            lock.write(8u32).await.unwrap_err(),
            Error::Store(StoreError::UnsafePath)
        );
        assert!(file.symlink_metadata().unwrap().is_symlink());
        drop(lock);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            store.lock(&a).await.err(),
            Some(Error::Store(StoreError::UnsafePath))
        );
        assert_eq!(mode(&root), 0o755);
        symlink(&root, base.join("alias")).unwrap();
        assert_eq!(
            Store::fixture(base.join("alias")).lock(&a).await.err(),
            Some(Error::Store(StoreError::UnsafePath))
        );
    }

    #[tokio::test]
    async fn shared_local_uses_a_stable_private_root_only_for_default_state() {
        let (scratch, _) = fixture_store();
        let home = scratch.path().canonicalize().unwrap();
        let local = home.join(".local");
        let state = local.join("state/ddg");
        std::fs::create_dir_all(&state).unwrap();
        let chmod =
            |mode| std::fs::set_permissions(&local, std::fs::Permissions::from_mode(mode)).unwrap();
        chmod(0o775);
        let select = || private::linux_root(&state, Some(&home));
        let root = select().unwrap();
        assert_eq!(root, home.join(".ddg-cloud-secrets"));
        let a = audience();
        Store::fixture(root.clone())
            .lock(&a)
            .await
            .unwrap()
            .write(7u32)
            .await
            .unwrap();
        assert!(!state.join("cloud-secrets").exists());
        assert_eq!(
            local.metadata().unwrap().permissions().mode() & 0o777,
            0o775
        );
        let custom = local.join("other");
        let other = private::linux_root(&custom, Some(&home)).unwrap();
        assert_eq!(other, custom.join("cloud-secrets"));
        assert_eq!(
            private::directory(&other).unwrap_err(),
            StoreError::UnsafePath
        );
        chmod(0o755);
        let store = Store::fixture(select().unwrap());
        assert_eq!(
            store.lock(&a).await.unwrap().read::<u32>().await.unwrap(),
            Some(7)
        );
        std::fs::create_dir(state.join("cloud-secrets")).unwrap();
        assert_eq!(select(), Err(StoreError::UnsafePath));
    }

    #[test]
    fn shared_local_never_bypasses_an_existing_store_or_symlink() {
        let (scratch, _) = fixture_store();
        let home = scratch.path().canonicalize().unwrap();
        let local = home.join(".local");
        let state = local.join("state/ddg");
        let select = || private::linux_root(&state, Some(&home));
        let original = state.join("cloud-secrets");
        private::directory(&original).unwrap();
        assert_eq!(select().unwrap(), original);
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(select(), Err(StoreError::UnsafePath));
        assert!(!home.join(".ddg-cloud-secrets").exists());
        std::fs::remove_dir(&original).unwrap();
        symlink("missing", &original).unwrap();
        assert_eq!(select(), Err(StoreError::UnsafePath));
        std::fs::remove_file(&original).unwrap();
        symlink("missing", home.join(".ddg-cloud-secrets")).unwrap();
        assert_eq!(select(), Err(StoreError::UnsafePath));
    }

    #[test]
    fn ownership_guard_rejects_foreign_uid_even_with_exact_mode() {
        let other = rustix::process::geteuid().as_raw().wrapping_add(1);
        assert_eq!(
            private::check(other, 0o700, 0o700),
            Err(StoreError::UnsafePath)
        );
        assert_eq!(
            private::check(other, 0o600, 0o600),
            Err(StoreError::UnsafePath)
        );
    }

    #[tokio::test]
    async fn copied_envelope_is_not_read_written_or_cleared_by_other_audience() {
        let (dir, store) = fixture_store();
        let a = audience();
        let https_b = Origin::parse("https://b.example:443").unwrap();
        let local = Origin::parse("http://127.0.0.1:8084").unwrap();
        let lock = store.lock(&a).await.unwrap();
        lock.write(7u32).await.unwrap();
        drop(lock);
        for b in [
            Audience::operator(https_b, OperatorKind::Cli),
            Audience::operator(local, OperatorKind::Cli),
            Audience::operator(a.origin().clone(), OperatorKind::Native),
        ] {
            let foreign = dir.path().join(secret_name(&b));
            std::fs::copy(dir.path().join(secret_name(&a)), &foreign).unwrap();
            let b = store.lock(&b).await.unwrap();
            assert_eq!(b.read::<u32>().await.unwrap_err(), Error::Audience);
            assert_eq!(b.write(8u32).await.unwrap_err(), Error::Audience);
            assert_eq!(b.clear().await.unwrap_err(), Error::Audience);
            assert!(foreign.exists());
        }
        assert_eq!(
            store.lock(&a).await.unwrap().read::<u32>().await.unwrap(),
            Some(7)
        );
    }

    #[tokio::test]
    async fn file_domain_locks_same_item_only_and_isolates_stores() {
        let (dir, first) = fixture_store();
        let second = Store::fixture(dir.path().canonicalize().unwrap());
        let (_isolated_dir, isolated) = fixture_store();
        let a = audience();
        let lock = first.lock(&a).await.unwrap();
        let _other = isolated.lock(&a).await.unwrap();
        let native = Audience::operator(a.origin().clone(), OperatorKind::Native);
        let _native = second.lock(&native).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(60), second.lock(&a))
                .await
                .is_err()
        );
        drop(lock);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), second.lock(&a))
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_linux_absence_uses_secure_files_when_no_bus_is_present() {
        // Other Linux runners can have a real session bus. Never touch their keyring.
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
            || linux_keyring() != Err(StoreError::KeyringUnavailable)
            || ["DISPLAY", "WAYLAND_DISPLAY"]
                .iter()
                .any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()))
        {
            return;
        }
        let (scratch, _) = fixture_store();
        let store = Store::platform(scratch.path().into()).await.unwrap();
        assert!(matches!(store.backend, Backend::File(_)));
        let a = audience();
        let lock = store.lock(&a).await.unwrap();
        lock.write(7u32).await.unwrap();
        assert_eq!(lock.read::<u32>().await.unwrap(), Some(7));
    }
}
