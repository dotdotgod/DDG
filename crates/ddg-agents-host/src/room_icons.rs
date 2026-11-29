//! Bounded, private room icon storage. Only this module turns a digest into a path.

use crate::paths;
use ddg_agents_proto::host::{Catalog, MAX_ROOM_ICON_BYTES, RoomIconMeta};
use ddg_agents_proto::id::decode_base64_bounded;
use ddg_agents_proto::room_icon::{is_room_icon_sha256, validate_canonical_png};
use ddg_agents_proto::rpc::{ErrorKind, RpcError};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use std::path::PathBuf;

const MAX_BLOBS: usize = 64;
const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;
const MIME: &str = "image/png";

pub(crate) fn storage_error(_: io::Error) -> RpcError {
    RpcError::new(
        ErrorKind::Unavailable,
        "room icon storage unavailable",
        None,
    )
}

pub(crate) fn missing() -> RpcError {
    RpcError::new(ErrorKind::NotFound, "room icon not found", None)
}

fn quota() -> RpcError {
    RpcError::room_icon_quota_exceeded("room icon quota exceeded")
}

fn metadata(bytes: &[u8]) -> Result<RoomIconMeta, RpcError> {
    let (width, height) = validate_canonical_png(bytes)
        .map_err(|_| RpcError::invalid_params("invalid canonical room icon PNG"))?;
    Ok(RoomIconMeta {
        sha256: format!("{:x}", Sha256::digest(bytes)),
        mime: MIME.into(),
        width,
        height,
        bytes: bytes.len() as u32,
    })
}

pub(crate) fn decode(mime: &str, encoded: &str) -> Result<(RoomIconMeta, Vec<u8>), RpcError> {
    if mime != MIME {
        return Err(RpcError::invalid_params("expected image/png"));
    }
    let bytes = decode_base64_bounded(encoded, MAX_ROOM_ICON_BYTES)
        .map_err(|_| RpcError::invalid_params("invalid room icon base64 or size"))?;
    Ok((metadata(&bytes)?, bytes))
}

fn icons(catalog: &Catalog) -> impl Iterator<Item = &RoomIconMeta> {
    catalog.rooms.iter().filter_map(|room| room.icon.as_ref())
}

pub(crate) fn refs(catalog: &Catalog) -> HashSet<String> {
    icons(catalog).map(|icon| icon.sha256.clone()).collect()
}

pub(crate) fn check_quota(catalog: &Catalog) -> Result<(), RpcError> {
    let mut unique = HashMap::new();
    for icon in icons(catalog) {
        let bytes = unique.entry(&icon.sha256).or_insert(0);
        *bytes = (*bytes).max(icon.bytes as usize);
    }
    if unique.len() > MAX_BLOBS || unique.values().sum::<usize>() > MAX_STORE_BYTES {
        return Err(quota());
    }
    Ok(())
}

pub(crate) fn sweep(state_dir: &Path, keep: &HashSet<String>, startup: bool) {
    if let Ok(dir) = PrivateDir::open(state_dir, false) {
        dir.sweep(keep, startup);
    }
}

pub(crate) struct PrivateDir {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    path: PathBuf,
    #[cfg(unix)]
    dir: File,
    #[cfg(windows)]
    _pins: (Option<File>, File),
}

fn png_name(hash: &str) -> io::Result<String> {
    if !is_room_icon_sha256(hash) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(format!("{hash}.png"))
}

fn tmp_name(name: &str) -> bool {
    let Some((hash, tail)) = name.split_once(".tmp.") else {
        return false;
    };
    let Some((pid, nonce)) = tail.split_once('.') else {
        return false;
    };
    is_room_icon_sha256(hash)
        && !pid.is_empty()
        && pid.bytes().all(|c| c.is_ascii_digit())
        && matches!(nonce.len(), 24 | 32)
        && nonce
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

impl PrivateDir {
    fn open_state(path: &Path) -> io::Result<Self> {
        let dir = open_directory(path)?;
        Ok(Self {
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            path: path.to_owned(),
            #[cfg(unix)]
            dir,
            #[cfg(windows)]
            _pins: (None, dir),
        })
    }

    #[cfg(unix)]
    fn same_directory(&self, current: &Self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let current = current.dir.metadata()?;
        let pinned = self.dir.metadata()?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn open(state_dir: &Path, create: bool) -> io::Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let state = open_directory(state_dir)?;
        let name = c"room-icons";
        if create {
            // SAFETY: directory fd and NUL-terminated fixed name remain valid.
            if unsafe { libc::mkdirat(fd(&state), name.as_ptr(), 0o700) } != 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
        let dir = open_at(
            &state,
            name,
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_RDONLY,
            0,
        )?;
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if create && meta.mode() & 0o7777 != 0o700 {
            dir.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            path: state_dir.join("room-icons"),
            dir,
        })
    }

    #[cfg(windows)]
    pub(crate) fn open(state_dir: &Path, create: bool) -> io::Result<Self> {
        let state = open_directory(state_dir)?;
        let path = state_dir.join("room-icons");
        if create {
            ddg_agents_os::fs::ensure_private_dir(&path)?;
        }
        let dir = open_directory(&path)?;
        Ok(Self {
            path,
            _pins: (Some(state), dir),
        })
    }

    #[cfg(unix)]
    fn regular(&self, name: &str) -> io::Result<File> {
        if self.regular_size(name)?.is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let file = open_at(
            &self.dir,
            &c_name(name),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }

    #[cfg(windows)]
    fn regular(&self, name: &str) -> io::Result<File> {
        ddg_agents_os::fs::open_regular(&self.path.join(name))
    }

    #[cfg(unix)]
    fn regular_size(&self, name: &str) -> io::Result<Option<u64>> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: valid fd/name, and stat is initialized on success.
        if unsafe {
            libc::fstatat(
                fd(&self.dir),
                c_name(name).as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let stat = unsafe { stat.assume_init() };
        Ok((stat.st_mode & libc::S_IFMT == libc::S_IFREG).then_some(stat.st_size as u64))
    }

    #[cfg(windows)]
    fn regular_size(&self, name: &str) -> io::Result<Option<u64>> {
        use std::os::windows::fs::MetadataExt;
        let meta = fs::symlink_metadata(self.path.join(name))?;
        Ok((meta.is_file() && meta.file_attributes() & 0x400 == 0).then_some(meta.len()))
    }

    fn read(&self, name: &str, icon: &RoomIconMeta) -> io::Result<Option<Vec<u8>>> {
        let file = self.regular(name)?;
        let mut bytes = Vec::new();
        file.take(MAX_ROOM_ICON_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(
            (icon.bytes as usize == bytes.len() && metadata(&bytes).as_ref() == Ok(icon))
                .then_some(bytes),
        )
    }

    pub(crate) fn get(state_dir: &Path, icon: &RoomIconMeta) -> Result<Vec<u8>, RpcError> {
        Self::open(state_dir, false)
            .and_then(|dir| dir.read(&png_name(&icon.sha256)?, icon))
            .ok()
            .flatten()
            .ok_or_else(missing)
    }

    // The approved 65th .png is installed only after the catalog admission check.
    pub(crate) fn stage(self, icon: &RoomIconMeta, bytes: &[u8]) -> Result<StagedBlob, RpcError> {
        let name = png_name(&icon.sha256).map_err(storage_error)?;
        let needs_write = match self.read(&name, icon) {
            Ok(found) => found.is_none(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(e) => return Err(storage_error(e)),
        };
        let mut blob = StagedBlob {
            dir: self,
            name,
            temp: None,
        };
        if needs_write {
            let temp = format!(
                "{}.tmp.{}.{}",
                icon.sha256,
                std::process::id(),
                paths::random_hex()
            );
            blob.check_disk_quota(bytes.len() as u64)?;
            let mut file = blob.dir.create(&temp).map_err(storage_error)?;
            blob.temp = Some(temp);
            write_private(&mut file, bytes).map_err(storage_error)?;
        }
        Ok(blob)
    }

    #[cfg(unix)]
    fn create(&self, name: &str) -> io::Result<File> {
        open_at(
            &self.dir,
            &c_name(name),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )
    }

    #[cfg(windows)]
    fn create(&self, name: &str) -> io::Result<File> {
        ddg_agents_os::fs::create_private_file(&self.path.join(name))
    }

    fn check_replace(&self, from: &str, to: &str) -> io::Result<()> {
        if self.regular_size(from)?.is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match self.regular_size(to) {
            Ok(Some(_)) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(None) => Err(io::ErrorKind::PermissionDenied.into()),
            Err(e) => Err(e),
        }
    }

    #[cfg(unix)]
    fn replace(&self, from: &str, to: &str) -> io::Result<()> {
        let dir = fd(&self.dir);
        // SAFETY: both basenames are NUL-terminated and relative to the pinned directory.
        if unsafe { libc::renameat(dir, c_name(from).as_ptr(), dir, c_name(to).as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(windows)]
    fn replace(&self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.path.join(from), self.path.join(to))
    }

    fn remove_regular(&self, name: &str) {
        if !self.regular_size(name).is_ok_and(|size| size.is_some()) {
            return;
        }
        #[cfg(unix)]
        // SAFETY: relative basename, valid fd, and unlinkat never follows the leaf.
        unsafe {
            libc::unlinkat(fd(&self.dir), c_name(name).as_ptr(), 0);
        }
        #[cfg(windows)]
        let _ = fs::remove_file(self.path.join(name));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn visit_names(&self, mut visit: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let scan = open_at(&self.dir, c".", libc::O_DIRECTORY | libc::O_RDONLY, 0)?;
        // SAFETY: fdopendir takes ownership only on success; scan is a new fd.
        let ptr = unsafe { libc::fdopendir(scan.as_raw_fd()) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _ = scan.into_raw_fd();
        struct Scan(*mut libc::DIR);
        impl Drop for Scan {
            fn drop(&mut self) {
                // SAFETY: this non-null DIR is owned exclusively by Scan.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let scan = Scan(ptr);
        loop {
            // SAFETY: errno is thread-local; readdir uses the live DIR, and the
            // returned name is valid until the next readdir.
            let name = unsafe {
                #[cfg(target_os = "linux")]
                let errno = libc::__errno_location();
                #[cfg(target_os = "macos")]
                let errno = libc::__error();
                *errno = 0;
                let entry = libc::readdir(scan.0);
                if entry.is_null() {
                    return if *errno == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    };
                }
                std::ffi::CStr::from_ptr((*entry).d_name.as_ptr())
            };
            if let Ok(name) = name.to_str() {
                visit(name)?;
            }
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn visit_names(&self, mut visit: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        for entry in fs::read_dir(&self.path)? {
            if let Some(name) = entry?.file_name().to_str() {
                visit(name)?;
            }
        }
        Ok(())
    }

    fn sweep(&self, keep: &HashSet<String>, startup: bool) {
        let _ = self.visit_names(|name| {
            let orphan = name
                .strip_suffix(".png")
                .is_some_and(|hash| is_room_icon_sha256(hash) && !keep.contains(hash));
            if orphan || (startup && tmp_name(name)) {
                self.remove_regular(name);
            }
            Ok(())
        });
    }
}

pub(crate) struct StagedBlob {
    dir: PrivateDir,
    name: String,
    temp: Option<String>,
}

impl StagedBlob {
    fn check_disk_quota(&self, incoming_bytes: u64) -> Result<(), RpcError> {
        let mut count = 0;
        let mut bytes = incoming_bytes;
        self.dir
            .visit_names(|name| {
                if name.strip_suffix(".png").is_some_and(is_room_icon_sha256) || tmp_name(name) {
                    match self.dir.regular_size(name) {
                        Ok(Some(size)) => {
                            count += 1;
                            bytes = bytes.saturating_add(size);
                        }
                        Ok(None) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            })
            .map_err(storage_error)?;
        if count > MAX_BLOBS || bytes > (MAX_STORE_BYTES + MAX_ROOM_ICON_BYTES) as u64 {
            return Err(quota());
        }
        Ok(())
    }

    pub(crate) fn install(&mut self, _state_dir: &Path) -> Result<bool, RpcError> {
        #[cfg(unix)]
        self.dir
            .same_directory(&PrivateDir::open(_state_dir, false).map_err(storage_error)?)
            .map_err(storage_error)?;
        let Some(temp) = self.temp.as_deref() else {
            return Ok(false);
        };
        self.dir
            .check_replace(temp, &self.name)
            .map_err(storage_error)?;
        self.dir.replace(temp, &self.name).map_err(storage_error)?;
        self.temp = None;
        Ok(true)
    }

    pub(crate) fn rollback(&self) {
        self.dir.remove_regular(&self.name);
    }
}

impl Drop for StagedBlob {
    fn drop(&mut self) {
        if let Some(temp) = &self.temp {
            self.dir.remove_regular(temp);
        }
    }
}

#[cfg(unix)]
fn c_name(name: &str) -> std::ffi::CString {
    std::ffi::CString::new(name).expect("validated basename")
}

#[cfg(unix)]
fn fd(file: &File) -> std::os::fd::RawFd {
    use std::os::fd::AsRawFd;
    file.as_raw_fd()
}

#[cfg(unix)]
fn open_at(dir: &File, name: &std::ffi::CStr, flags: i32, mode: libc::c_uint) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: valid fd/name; include the variadic mode as a promoted integer.
    let raw = unsafe { libc::openat(fd(dir), name.as_ptr(), flags | libc::O_CLOEXEC, mode) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new, owned fd.
    Ok(unsafe { File::from_raw_fd(raw) })
}

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
fn open_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .read(true)
        // BACKUP_SEMANTICS | OPEN_REPARSE_POINT; deny deletion while pinned.
        .custom_flags(0x0220_0000)
        .share_mode(3)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn write_private(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

pub(crate) struct StagedCatalog {
    dir: PrivateDir,
    temp: String,
    name: String,
}

impl StagedCatalog {
    pub(crate) fn new(path: &Path, bytes: &[u8]) -> io::Result<Self> {
        let dir = PrivateDir::open_state(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        let temp = format!("catalog.tmp.{}.{}", std::process::id(), paths::random_hex());
        let mut file = dir.create(&temp)?;
        let staged = Self { dir, temp, name };
        write_private(&mut file, bytes)?;
        Ok(staged)
    }

    pub(crate) fn install(
        &self,
        _state_dir: &Path,
        check: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        #[cfg(unix)]
        self.dir
            .same_directory(&PrivateDir::open_state(_state_dir).map_err(storage_error)?)
            .map_err(storage_error)?;
        self.dir
            .check_replace(&self.temp, &self.name)
            .map_err(storage_error)?;
        // This check is the last step before the atomic catalog replacement.
        check()?;
        self.dir
            .replace(&self.temp, &self.name)
            .map_err(storage_error)
    }
}

impl Drop for StagedCatalog {
    fn drop(&mut self) {
        self.dir.remove_regular(&self.temp);
    }
}
