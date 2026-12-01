//! Open each directory without following symlinks and operate relative to its fd.
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

pub(super) const LIMIT: u64 = 1 << 20;
fn fd(file: &File) -> i32 {
    file.as_raw_fd()
}
fn io_rc(rc: i32) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
pub(super) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn private(file: &File) -> io::Result<std::fs::Metadata> {
    let m = file.metadata()?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    Ok(m)
}
fn open(dir: &File, name: &CStr, flags: i32, mode: libc::mode_t) -> io::Result<File> {
    let raw = unsafe {
        libc::openat(
            fd(dir),
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            mode as libc::c_uint,
        )
    };
    io_rc(raw)?;
    Ok(unsafe { File::from_raw_fd(raw) })
}

struct Lock<'a>(&'a File);
impl<'a> Lock<'a> {
    fn take(file: &'a File) -> io::Result<Self> {
        io_rc(unsafe { libc::flock(fd(file), libc::LOCK_EX | libc::LOCK_NB) })?;
        Ok(Self(file))
    }
}
impl Drop for Lock<'_> {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(fd(self.0), libc::LOCK_UN) };
    }
}

pub(super) struct Location<'a> {
    dir: File,
    name: CString,
    path: &'a Path,
}
pub(super) struct Snapshot {
    file: File,
    bytes: Vec<u8>,
    stamp: Stamp,
}
#[derive(PartialEq, Eq)]
struct Stamp(u64, u64, i64, i64, i64, i64, u32);
impl Snapshot {
    fn stamp(m: &std::fs::Metadata) -> Stamp {
        Stamp(
            m.dev(),
            m.ino(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
            m.mode(),
        )
    }
    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub(super) fn mode(&self) -> u32 {
        self.stamp.6 & 0o7777
    }
}

impl<'a> Location<'a> {
    pub(super) fn new(path: &'a Path, create: bool) -> io::Result<Self> {
        let name = CString::new(path.file_name().ok_or_else(invalid)?.as_bytes())?;
        let parent = path.parent().ok_or_else(invalid)?;
        let mut parts = parent.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(invalid());
        }
        let mut dir = File::open("/")?;
        for part in parts {
            let Component::Normal(part) = part else {
                return Err(invalid());
            };
            let part = CString::new(part.as_bytes())?;
            let flags = libc::O_RDONLY | libc::O_DIRECTORY;
            dir = match open(&dir, &part, flags, 0) {
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    private(&dir)?;
                    io_rc(unsafe { libc::mkdirat(fd(&dir), part.as_ptr(), 0o700) })?;
                    open(&dir, &part, flags, 0)?
                }
                value => value?,
            };
        }
        private(&dir)?;
        Ok(Self { dir, name, path })
    }

    pub(super) fn snapshot(&self) -> io::Result<Option<Snapshot>> {
        let file = match open(&self.dir, &self.name, libc::O_RDONLY, 0) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = private(&file)?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT {
            return Err(invalid());
        }
        let stamp = Snapshot::stamp(&meta);
        let mut bytes = Vec::new();
        (&file).take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT || stamp != Snapshot::stamp(&file.metadata()?) {
            return Err(invalid());
        }
        Ok(Some(Snapshot { file, bytes, stamp }))
    }

    pub(super) fn commit(
        &self,
        old: Option<&Snapshot>,
        next: Option<&[u8]>,
        mode: u32,
        backup: bool,
    ) -> io::Result<()> {
        if next.is_some_and(|bytes| bytes.len() as u64 > LIMIT) {
            return Err(invalid());
        }
        let _directory_lock = Lock::take(&self.dir)?;
        // Also lock the original inode; standard editors need not honor either lock.
        let _file_lock = old.map(|old| Lock::take(&old.file)).transpose()?;
        let recheck = || {
            let parent = Self::new(self.path, false)?;
            let a = self.dir.metadata()?;
            let b = parent.dir.metadata()?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Err(invalid());
            }
            let current = self.snapshot()?;
            match (old, current) {
                (None, None) => Ok(()),
                (Some(a), Some(b)) if a.stamp == b.stamp && a.bytes == b.bytes => Ok(()),
                _ => Err(invalid()),
            }
        };
        recheck()?;
        if backup && let Some(old) = old {
            let name = CString::new(format!(
                "{}.ddg-resume.{}.bak",
                self.name.to_string_lossy(),
                crate::paths::random_hex()
            ))?;
            self.write_new(&name, old.bytes(), 0o600)?;
        }
        let Some(bytes) = next else {
            recheck()?;
            return self.unlink(&self.name);
        };
        let tmp = CString::new(format!(".ddg-resume-{}.tmp", crate::paths::random_hex()))?;
        self.write_new(&tmp, bytes, mode)?;
        let result = recheck().and_then(|()| {
            if old.is_none() {
                // Publish new files without clobbering a concurrently created path.
                io_rc(unsafe {
                    libc::linkat(
                        fd(&self.dir),
                        tmp.as_ptr(),
                        fd(&self.dir),
                        self.name.as_ptr(),
                        0,
                    )
                })?;
                return self.unlink(&tmp);
            }
            io_rc(unsafe {
                libc::renameat(
                    fd(&self.dir),
                    tmp.as_ptr(),
                    fd(&self.dir),
                    self.name.as_ptr(),
                )
            })
        });
        if result.is_err() {
            let _ = self.unlink(&tmp);
        }
        result
    }

    fn unlink(&self, name: &CStr) -> io::Result<()> {
        io_rc(unsafe { libc::unlinkat(fd(&self.dir), name.as_ptr(), 0) })
    }
    fn write_new(&self, name: &CStr, bytes: &[u8], mode: u32) -> io::Result<()> {
        let mut file = open(
            &self.dir,
            name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let result = io_rc(unsafe { libc::fchmod(fd(&file), mode as libc::mode_t) })
            .and_then(|()| file.write_all(bytes))
            .and_then(|()| file.sync_all());
        if result.is_err() {
            let _ = self.unlink(name);
        }
        result
    }
}
