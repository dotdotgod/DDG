//! Managed directories are opened without following links. Recursive deletion
//! never traverses a link and publication never replaces a directory.
use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) fn local_absolute(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    #[cfg(windows)]
    let path = {
        let s = path.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let s = s.strip_prefix(r"\\?\").unwrap_or(s);
        if !matches!(s.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        PathBuf::from(s)
    };
    if path
        .to_str()
        .is_none_or(|s| s.chars().any(char::is_control))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(path)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::{
        ffi::{CStr, CString},
        fs::{File, OpenOptions, Permissions},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::OpenOptionsExt,
            unix::fs::PermissionsExt,
        },
    };

    pub(crate) struct Dir(File);
    const DIR: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    fn name(s: &str) -> io::Result<CString> {
        if s.is_empty() || s == "." || s == ".." || s.contains('/') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        CString::new(s).map_err(io::Error::other)
    }
    fn check(code: libc::c_int) -> io::Result<()> {
        if code < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    fn file(fd: libc::c_int) -> io::Result<File> {
        check(fd)?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }
    struct Scan(*mut libc::DIR);
    impl Drop for Scan {
        fn drop(&mut self) {
            unsafe { libc::closedir(self.0) };
        }
    }
    #[cfg(target_os = "linux")]
    use libc::__errno_location as errno;
    #[cfg(target_os = "macos")]
    use libc::__error as errno;

    impl Dir {
        pub fn root(path: &Path) -> io::Result<Self> {
            ddg_agents_os::fs::ensure_private_dir(path)?;
            Ok(Self(
                OpenOptions::new().read(true).custom_flags(DIR).open(path)?,
            ))
        }
        fn open(&self, s: &str, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
            let s = name(s)?;
            file(unsafe {
                libc::openat(
                    self.0.as_raw_fd(),
                    s.as_ptr(),
                    flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    mode as libc::c_uint,
                )
            })
        }
        pub fn child(&self, s: &str) -> io::Result<Self> {
            self.open(s, DIR, 0).map(Self)
        }
        pub fn ensure(&self, s: &str) -> io::Result<Self> {
            match self.create(s) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let dir = self.child(s)?;
                    dir.0.set_permissions(Permissions::from_mode(0o700))?;
                    Ok(dir)
                }
                result => result,
            }
        }
        pub fn create(&self, s: &str) -> io::Result<Self> {
            let n = name(s)?;
            check(unsafe { libc::mkdirat(self.0.as_raw_fd(), n.as_ptr(), 0o700) })?;
            let dir = self.child(s)?;
            dir.0.set_permissions(Permissions::from_mode(0o700))?;
            Ok(dir)
        }
        pub fn create_file(&self, s: &str) -> io::Result<File> {
            let file = self.open(s, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
            file.set_permissions(Permissions::from_mode(0o600))?;
            Ok(file)
        }
        pub fn open_file(&self, s: &str) -> io::Result<File> {
            let file = self.open(s, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(file)
        }
        pub fn file_len(&self, s: &str) -> io::Result<u64> {
            Ok(self.open_file(s)?.metadata()?.len())
        }
        pub fn names(&self) -> io::Result<Vec<String>> {
            // Open an independent file description; dup would share the scan offset.
            let fd = unsafe { libc::openat(self.0.as_raw_fd(), c".".as_ptr(), DIR) };
            check(fd)?;
            let ptr = unsafe { libc::fdopendir(fd) };
            if ptr.is_null() {
                let e = io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(e);
            }
            let scan = Scan(ptr);
            let mut out = Vec::new();
            loop {
                unsafe { *errno() = 0 };
                let entry = unsafe { libc::readdir(scan.0) };
                if entry.is_null() {
                    return if unsafe { *errno() } == 0 {
                        Ok(out)
                    } else {
                        Err(io::Error::last_os_error())
                    };
                }
                let s = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                    .to_str()
                    .map_err(io::Error::other)?;
                if s != "." && s != ".." {
                    out.push(s.to_owned());
                }
            }
        }
        pub fn remove(&self, s: &str) -> io::Result<()> {
            let n = name(s)?;
            let flags = match self.child(s) {
                Ok(dir) => {
                    for item in dir.names()? {
                        dir.remove(&item)?;
                    }
                    libc::AT_REMOVEDIR
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                // For a link or a file, unlink the entry itself, never its target.
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => 0,
                Err(e) => return Err(e),
            };
            check(unsafe { libc::unlinkat(self.0.as_raw_fd(), n.as_ptr(), flags) })
        }
        pub fn move_child(&self, from: &str, to: &Self, dest: &str) -> io::Result<()> {
            let (from, dest) = (name(from)?, name(dest)?);
            let (srcfd, dstfd) = (self.0.as_raw_fd(), to.0.as_raw_fd());
            #[cfg(target_os = "linux")]
            let result = unsafe {
                libc::renameat2(
                    srcfd,
                    from.as_ptr(),
                    dstfd,
                    dest.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            #[cfg(target_os = "macos")]
            let result = unsafe {
                libc::renameatx_np(
                    srcfd,
                    from.as_ptr(),
                    dstfd,
                    dest.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            check(result)
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        fs::{self, File, OpenOptions},
        os::windows::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        sync::Arc,
    };
    use windows_sys::Win32::Storage::FileSystem::*;

    // An open handle denying delete sharing pins each ancestor during every
    // pathname operation. Handles open the reparse point itself, not its target.
    pub(crate) struct Dir(Arc<Pinned>);
    struct Pinned {
        path: PathBuf,
        _file: File,
        _parent: Option<Arc<Pinned>>,
    }
    const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;
    fn reparse(meta: &fs::Metadata) -> bool {
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    fn open(path: &Path, access: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }
    impl Dir {
        fn pinned(path: PathBuf, parent: Option<Arc<Pinned>>) -> io::Result<Self> {
            let file = open(&path, FILE_READ_ATTRIBUTES)?;
            let meta = file.metadata()?;
            if !meta.is_dir() || reparse(&meta) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self(Arc::new(Pinned {
                path,
                _file: file,
                _parent: parent,
            })))
        }
        pub fn root(path: &Path) -> io::Result<Self> {
            ddg_agents_os::fs::ensure_private_dir(path)?;
            Self::pinned(path.to_owned(), None)
        }
        fn path(&self, s: &str) -> io::Result<PathBuf> {
            if s.is_empty() || matches!(s, "." | "..") || s.contains(['\\', '/', ':', '\0']) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(self.0.path.join(s))
        }
        pub fn child(&self, s: &str) -> io::Result<Self> {
            Self::pinned(self.path(s)?, Some(self.0.clone()))
        }
        pub fn ensure(&self, s: &str) -> io::Result<Self> {
            let path = self.path(s)?;
            ddg_agents_os::fs::ensure_private_dir(&path)?;
            Self::pinned(path, Some(self.0.clone()))
        }
        pub fn create(&self, s: &str) -> io::Result<Self> {
            // The protected DACL of the pinned parent is inheritable at creation.
            let path = self.path(s)?;
            fs::create_dir(&path)?;
            Self::pinned(path, Some(self.0.clone()))
        }
        pub fn create_file(&self, s: &str) -> io::Result<File> {
            ddg_agents_os::fs::create_private_file(&self.path(s)?)
        }
        pub fn open_file(&self, s: &str) -> io::Result<File> {
            let file = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path(s)?)?;
            let meta = file.metadata()?;
            if !meta.is_file() || reparse(&meta) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(file)
        }
        pub fn file_len(&self, s: &str) -> io::Result<u64> {
            Ok(self.open_file(s)?.metadata()?.len())
        }
        pub fn names(&self) -> io::Result<Vec<String>> {
            fs::read_dir(&self.0.path)?
                .map(|e| {
                    e?.file_name()
                        .into_string()
                        .map_err(|_| io::ErrorKind::InvalidData.into())
                })
                .collect()
        }
        pub fn remove(&self, s: &str) -> io::Result<()> {
            let path = self.path(s)?;
            let file = match open(&path, DELETE | FILE_READ_ATTRIBUTES) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                result => result?,
            };
            let meta = file.metadata()?;
            if meta.is_dir() && !reparse(&meta) {
                // Reuse the already-pinned directory; opening it again without
                // sharing DELETE would conflict with this handle.
                let dir = Dir(Arc::new(Pinned {
                    path,
                    _file: file.try_clone()?,
                    _parent: Some(self.0.clone()),
                }));
                for name in dir.names()? {
                    dir.remove(&name)?;
                }
            }
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        pub fn move_child(&self, from: &str, to: &Self, dest: &str) -> io::Result<()> {
            let from = wide(&self.path(from)?);
            let dest = wide(&to.path(dest)?);
            // No MOVEFILE_REPLACE_EXISTING and no copy fallback.
            if unsafe { MoveFileExW(from.as_ptr(), dest.as_ptr(), 0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

pub(super) use platform::Dir;

#[cfg(test)]
#[test]
fn publication_does_not_replace_existing_batch() -> io::Result<()> {
    let root = std::env::temp_dir().join(crate::paths::random_hex());
    let result = (|| {
        let dir = Dir::root(&root)?;
        let staging = dir.create("staging")?;
        let live = dir.create("live")?;
        staging.create("upload")?.create_file("01.png")?;
        live.create("batch")?;
        assert!(staging.move_child("upload", &live, "batch").is_err());
        assert!(staging.child("upload")?.open_file("01.png").is_ok());
        assert!(live.child("batch")?.names()?.is_empty());
        Ok(())
    })();
    std::fs::remove_dir_all(&root)?;
    result
}
