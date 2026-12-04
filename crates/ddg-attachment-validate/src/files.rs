use crate::Error;
use std::{fs::File, path::Path};

#[cfg(unix)]
pub(super) fn open_regular(path: &Path) -> Result<File, Error> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };
    let path = path.as_os_str().as_bytes();
    let suffix = path.strip_prefix(b"/").ok_or(Error::UnsafePath)?;
    if suffix.ends_with(b"/") {
        return Err(Error::UnsafePath);
    }
    let mut parts = suffix
        .split(|&b| b == b'/')
        .filter(|p| !p.is_empty())
        .peekable();
    let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_RDONLY;
    let mut dir = File::open("/").map_err(|_| Error::FileAccess)?;
    while let Some(part) = parts.next() {
        if part == b"." || part == b".." {
            return Err(Error::UnsafePath);
        }
        let final_part = parts.peek().is_none();
        let part = CString::new(part).map_err(|_| Error::UnsafePath)?;
        // Use a pinned directory and never resolve a symlink, including at the leaf.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                part.as_ptr(),
                flags
                    | if final_part {
                        libc::O_NONBLOCK | libc::O_NOCTTY
                    } else {
                        libc::O_DIRECTORY
                    },
            )
        };
        if fd < 0 {
            return Err(match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ELOOP) | Some(libc::ENOTDIR) => Error::UnsafePath,
                _ => Error::FileAccess,
            });
        }
        // SAFETY: successful openat returned a new owned descriptor.
        dir = unsafe { File::from_raw_fd(fd) };
        #[cfg(target_os = "macos")]
        {
            let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: valid descriptor and writable statfs; output is initialized on success.
            if unsafe { libc::fstatfs(dir.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
                return Err(Error::FileAccess);
            }
            if unsafe { stat.assume_init() }.f_flags & libc::MNT_LOCAL as u32 == 0 {
                return Err(Error::UnsafePath);
            }
        }
        if final_part {
            return if dir.metadata().map_err(|_| Error::FileAccess)?.is_file() {
                Ok(dir)
            } else {
                Err(Error::UnsafePath)
            };
        }
    }
    Err(Error::UnsafePath)
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        fs::OpenOptions,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle},
        },
    };
    use windows_sys::{
        Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem::*},
        Win32::{Foundation::*, Storage::FileSystem::*, System::IO::IO_STATUS_BLOCK},
    };

    pub(super) fn split_local_path(path: &Path) -> Result<(Vec<u16>, Vec<Vec<u16>>), Error> {
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        let sep = |c| c == u16::from(b'\\') || c == u16::from(b'/');
        if units.len() < 4
            || !matches!(units[0], 65..=90 | 97..=122)
            || units[1] != 58
            || !sep(units[2])
        {
            return Err(Error::UnsafePath);
        }
        let mut parts = Vec::new();
        for part in units[3..].split(|&c| sep(c)) {
            if part.is_empty()
                || matches!(part.last(), Some(32 | 46))
                || part
                    .iter()
                    .any(|&c| matches!(c, 0..=31 | 34 | 42 | 58 | 60 | 62 | 63 | 124))
            {
                return Err(Error::UnsafePath);
            }
            let stem = part.split(|&c| c == 46).next().unwrap();
            let stem = String::from_utf16_lossy(stem)
                .trim_end_matches(' ')
                .to_ascii_uppercase();
            if matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix).is_some_and(|n| {
                    matches!(
                        n,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
            }) {
                return Err(Error::UnsafePath);
            }
            parts.push(part.to_vec());
        }
        Ok((vec![units[0], 58, 92], parts))
    }

    pub(super) fn open(path: &Path) -> Result<File, Error> {
        let (root, parts) = split_local_path(path)?;
        let mut root_z = root.clone();
        root_z.push(0);
        // Reject remote, unknown and virtual device drive types before opening the root.
        // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK.
        if !matches!(unsafe { GetDriveTypeW(root_z.as_ptr()) }, 2 | 3 | 5 | 6) {
            return Err(Error::UnsafePath);
        }
        let mut dir = OpenOptions::new()
            .access_mode(FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(std::ffi::OsString::from_wide(&root))
            .map_err(|_| Error::FileAccess)?;
        check_handle(&dir, true)?;
        // Recheck the actual opened volume rather than trusting a drive-letter preflight.
        // FileFsDeviceInformation returns two ULONGs: DeviceType and Characteristics.
        let mut volume = [0u32; 2];
        let mut io = IO_STATUS_BLOCK::default();
        let status = unsafe {
            NtQueryVolumeInformationFile(
                dir.as_raw_handle(),
                &mut io,
                volume.as_mut_ptr().cast(),
                8,
                FileFsDeviceInformation,
            )
        };
        const FILE_REMOTE_DEVICE: u32 = 0x10;
        if status != 0 || volume[1] & FILE_REMOTE_DEVICE != 0 {
            return Err(Error::UnsafePath);
        }
        let count = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            let directory = i + 1 < count;
            dir = open_relative(&dir, part, directory)?;
            check_handle(&dir, directory)?;
        }
        Ok(dir)
    }

    fn open_relative(dir: &File, mut part: Vec<u16>, directory: bool) -> Result<File, Error> {
        let len = u16::try_from(part.len() * 2).map_err(|_| Error::UnsafePath)?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: part.as_mut_ptr(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: dir.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            ..Default::default()
        };
        let mut io = IO_STATUS_BLOCK::default();
        let mut handle = std::ptr::null_mut();
        let access = FILE_READ_ATTRIBUTES
            | SYNCHRONIZE
            | if directory {
                FILE_TRAVERSE
            } else {
                FILE_READ_DATA
            };
        let options = FILE_OPEN_REPARSE_POINT
            | FILE_SYNCHRONOUS_IO_NONALERT
            | if directory {
                FILE_DIRECTORY_FILE
            } else {
                FILE_NON_DIRECTORY_FILE
            };
        // A single component relative to the opened parent closes the check/open race of
        // repeatedly opening absolute prefixes. No path-based fallback on failure.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attrs,
                &mut io,
                std::ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                options,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 || handle.is_null() {
            return Err(Error::FileAccess);
        }
        // SAFETY: successful NtCreateFile returned a new owned handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn check_handle(file: &File, directory: bool) -> Result<(), Error> {
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(Error::UnsafePath);
        }
        let meta = file.metadata().map_err(|_| Error::FileAccess)?;
        if meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0
            || if directory {
                !meta.is_dir()
            } else {
                !meta.is_file()
            }
        {
            return Err(Error::UnsafePath);
        }
        Ok(())
    }

    #[test]
    fn rejects_windows_namespaces_and_nonlocal_syntax() {
        for path in [
            r"\\server\share\pixel.png",
            r"\\?\C:\pixel.png",
            r"\\.\NUL.png",
            r"C:pixel.png",
            r"\pixel.png",
            r"C:\..\pixel.png",
            r"C:\dir\pixel.png:ads",
            r"C:\dir\NUL.png",
            r"C:\LPT²\pixel.png",
            r"C:\dir.\pixel.png",
        ] {
            assert!(split_local_path(Path::new(path)).is_err(), "{path}");
        }
        assert!(split_local_path(Path::new(r"C:\Users\pixel.png")).is_ok());
    }
}

#[cfg(windows)]
pub(super) fn open_regular(path: &Path) -> Result<File, Error> {
    windows::open(path)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn open_regular(_: &Path) -> Result<File, Error> {
    Err(Error::UnsafePath)
}
