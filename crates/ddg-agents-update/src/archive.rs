use crate::{UpdateError, UpdateErrorCode as Code};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization;

pub const MAX_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 2_048;

#[derive(Clone, Copy)]
pub struct ExtractPolicy {
    max_bytes: u64,
    max_entries: usize,
    plugin: bool,
}

impl ExtractPolicy {
    pub const fn updater() -> Self {
        Self {
            max_bytes: MAX_UNCOMPRESSED_BYTES,
            max_entries: MAX_ENTRIES,
            plugin: false,
        }
    }

    pub const fn plugin() -> Self {
        Self {
            max_bytes: 128 * 1024 * 1024,
            max_entries: 1024,
            plugin: true,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PackageTree {
    pub package_tree_sha256: String,
    pub metadata: PackageTreeMetadata,
}

/// Store outside the hashed tree in `meta/<package_tree_sha256>.json`.
/// The host adds source provenance and owns the write/permissions of that sidecar.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageTreeMetadata {
    pub file_count: usize,
    pub exec_bits: BTreeMap<String, bool>,
}

struct FileDigest {
    exec: bool,
    len: u64,
    sha256: [u8; 32],
}

fn package_tree(files: BTreeMap<String, FileDigest>) -> PackageTree {
    let mut digest = Sha256::new();
    let mut exec_bits = BTreeMap::new();
    for (name, file) in files {
        digest.update(b"F\0");
        digest.update(name.as_bytes());
        digest.update([0, if file.exec { b'1' } else { b'0' }, 0]);
        digest.update(file.len.to_be_bytes());
        digest.update(file.sha256);
        exec_bits.insert(name, file.exec);
    }
    PackageTree {
        package_tree_sha256: digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        metadata: PackageTreeMetadata {
            file_count: exec_bits.len(),
            exec_bits,
        },
    }
}

fn copy_and_hash(
    mut reader: impl Read,
    mut writer: impl Write,
    exec: bool,
) -> io::Result<FileDigest> {
    let mut hash = Sha256::new();
    let mut len = 0;
    let mut buf = [0; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(FileDigest {
                exec,
                len,
                sha256: hash.finalize().into(),
            });
        }
        writer.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
        len += n as u64;
    }
}

fn unsafe_archive(message: impl AsRef<str>) -> UpdateError {
    UpdateError::new(Code::ArchiveUnsafe, message)
}

fn archive_error(e: impl std::fmt::Display) -> UpdateError {
    unsafe_archive(e.to_string())
}

/// 'archive_size' is compressed size in bytes.
pub fn check_disk_space(dir: &Path, archive_size: u64) -> Result<(), UpdateError> {
    let available = available_bytes(dir)
        .map_err(|e| UpdateError::new(Code::InsufficientDiskSpace, e.to_string()))?;
    if available < u128::from(archive_size) * 3 {
        return Err(UpdateError::new(
            Code::InsufficientDiskSpace,
            "Need free space for three times the compressed archive size",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn available_bytes(dir: &Path) -> io::Result<u128> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let dir = CString::new(dir.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: dir is terminated, and stats is writable and read only on success.
    if unsafe { libc::statvfs(dir.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    Ok(u128::from(stats.f_bavail) * u128::from(stats.f_frsize))
}

#[cfg(windows)]
fn available_bytes(dir: &Path) -> io::Result<u128> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = fs::canonicalize(dir)?;
    let dir: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // SAFETY: dir is terminated, available is writable; other outputs are optional.
    if unsafe { GetDiskFreeSpaceExW(dir.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u128::from(available))
}

fn valid_component(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let device_number = base
        .strip_prefix("COM")
        .or_else(|| base.strip_prefix("LPT"));
    !name.is_empty()
        && name != ".."
        && !name.contains(['\\', ':', '\0', '<', '>', '"', '|', '?', '*'])
        && !name.ends_with(['.', ' '])
        && !name.eq_ignore_ascii_case("__MACOSX")
        && !name.starts_with("._")
        && !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !device_number.is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn archive_path(name: &str) -> Result<PathBuf, UpdateError> {
    if name.is_empty() || name.starts_with('/') {
        return Err(unsafe_archive("Empty or absolute archive entry path"));
    }
    let mut path = PathBuf::new();
    for part in name.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if !valid_component(part) {
            return Err(unsafe_archive("Disallowed archive path component"));
        }
        path.push(part);
    }
    Ok(path)
}

fn plugin_path(path: &Path) -> Result<String, UpdateError> {
    let mut name = String::new();
    for part in path {
        let part = part
            .to_str()
            .ok_or_else(|| unsafe_archive("Non-UTF-8 package path"))?;
        if !valid_component(part) || part.bytes().any(|b| b < 32) {
            return Err(unsafe_archive("Disallowed package path component"));
        }
        if !name.is_empty() {
            name.push('/');
        }
        name.push_str(part);
    }
    Ok(name)
}

fn index_package_path(
    names: &mut HashSet<String>,
    name: &str,
    limit: usize,
) -> Result<(), UpdateError> {
    if names.len() >= limit {
        return Err(unsafe_archive("Too many package entries"));
    }
    // Keep the original UTF-8 bytes for hashing; NFC and case fold detect aliases only.
    let nfc: String = name.nfc().collect();
    let folded = UniCase::unicode(nfc).to_folded_case().nfc().collect();
    if !names.insert(folded) {
        return Err(unsafe_archive(
            "Unicode normalization or case collision in package paths",
        ));
    }
    Ok(())
}

fn reject_special_mode(mode: u32) -> Result<(), UpdateError> {
    if mode & 0o7000 != 0 {
        return Err(unsafe_archive(
            "Special permission bits are disallowed in packages",
        ));
    }
    Ok(())
}

fn link_parts(target: &str) -> Result<VecDeque<&str>, UpdateError> {
    if target.is_empty() || target.starts_with('/') {
        return Err(unsafe_archive("Symlink target must be relative"));
    }
    target
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|part| {
            if matches!(part, "." | "..") || valid_component(part) {
                Ok(part)
            } else {
                Err(unsafe_archive("Disallowed symlink target component"))
            }
        })
        .collect()
}

enum Node {
    Directory,
    File,
    Link(String),
}

// Links are validated against the graph and created only after every regular
// entry is written, so archive paths never traverse a filesystem symlink.
struct Staging<'a> {
    dir: &'a Path,
    explicit: HashSet<PathBuf>,
    nodes: HashMap<PathBuf, Node>,
    policy: ExtractPolicy,
    names: HashSet<String>,
    files: BTreeMap<String, FileDigest>,
    complete: bool,
}

impl<'a> Staging<'a> {
    fn new(dir: &'a Path, policy: ExtractPolicy) -> Result<Self, UpdateError> {
        #[cfg(unix)]
        let created = fs::DirBuilder::new().mode(0o700).create(dir);
        #[cfg(not(unix))]
        let created = fs::create_dir(dir);
        created.map_err(|e| UpdateError::new(Code::InstallDirNotWritable, e.to_string()))?;
        Ok(Self {
            dir,
            explicit: HashSet::new(),
            nodes: HashMap::new(),
            policy,
            names: HashSet::new(),
            files: BTreeMap::new(),
            complete: false,
        })
    }

    fn add(&mut self, path: &Path, node: Node) -> Result<(), UpdateError> {
        if self.policy.plugin && matches!(node, Node::Link(_)) {
            return Err(unsafe_archive("Links are disallowed in packages"));
        }
        if self.explicit.len() >= self.policy.max_entries || !self.explicit.insert(path.to_owned())
        {
            return Err(unsafe_archive(
                "Too many archive entries or duplicate normalized path",
            ));
        }
        let Some(parent) = path.parent() else {
            return if matches!(node, Node::Directory) {
                Ok(())
            } else {
                Err(unsafe_archive("Archive entry cannot replace its root"))
            };
        };
        let mut prefix = PathBuf::new();
        for part in parent {
            prefix.push(part);
            self.directory(&prefix)?;
        }
        if matches!(node, Node::Directory) {
            self.directory(path)?;
        } else {
            if self.nodes.contains_key(path) {
                return Err(unsafe_archive("Conflicting archive paths"));
            }
            self.index(path)?;
            self.nodes.insert(path.to_owned(), node);
        }
        Ok(())
    }

    fn index(&mut self, path: &Path) -> Result<(), UpdateError> {
        if self.policy.plugin {
            index_package_path(
                &mut self.names,
                &plugin_path(path)?,
                self.policy.max_entries,
            )?;
        }
        Ok(())
    }

    fn directory(&mut self, path: &Path) -> Result<(), UpdateError> {
        match self.nodes.get(path) {
            Some(Node::Directory) => Ok(()),
            Some(_) => Err(unsafe_archive("Archive entry traverses a file or symlink")),
            None => {
                self.index(path)?;
                fs::create_dir(self.dir.join(path)).map_err(archive_error)?;
                self.nodes.insert(path.to_owned(), Node::Directory);
                Ok(())
            }
        }
    }

    fn file(&mut self, path: &Path, mode: u32, mut reader: impl Read) -> Result<u64, UpdateError> {
        self.add(path, Node::File)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(self.dir.join(path)).map_err(archive_error)?;
        let written = if self.policy.plugin {
            let digest =
                copy_and_hash(reader, &mut file, mode & 0o111 != 0).map_err(archive_error)?;
            let len = digest.len;
            self.files.insert(plugin_path(path)?, digest);
            len
        } else {
            io::copy(&mut reader, &mut file).map_err(archive_error)?
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Preserve executable bits, never special bits or group/world write.
            file.set_permissions(fs::Permissions::from_mode(0o600 | (mode & 0o155)))
                .map_err(archive_error)?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(written)
    }

    fn validate_link(&self, path: &Path, target: &str) -> Result<(), UpdateError> {
        let mut resolved = path.parent().unwrap().to_owned();
        let Some(bundle_depth) = resolved
            .iter()
            .position(|part| part.to_string_lossy().ends_with(".app"))
        else {
            return Err(unsafe_archive(
                "Symlinks are only allowed inside an app bundle",
            ));
        };
        let bundle: PathBuf = resolved.iter().take(bundle_depth + 1).collect();
        let mut pending = link_parts(target)?;
        let mut hops = 0;
        while let Some(part) = pending.pop_front() {
            match part {
                ".." => {
                    if resolved == bundle {
                        return Err(unsafe_archive("Symlink escapes its app bundle"));
                    }
                    resolved.pop();
                }
                "." => {}
                name => {
                    resolved.push(name);
                    match self.nodes.get(&resolved) {
                        Some(Node::Directory) => {}
                        Some(Node::File) if pending.is_empty() => {}
                        Some(Node::Link(next)) if hops < 40 => {
                            hops += 1;
                            resolved.pop();
                            for part in link_parts(next)?.into_iter().rev() {
                                pending.push_front(part);
                            }
                        }
                        _ => return Err(unsafe_archive("Unresolvable archive symlink")),
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Option<PackageTree>, UpdateError> {
        for (path, node) in &self.nodes {
            if let Node::Link(target) = node {
                self.validate_link(path, target)?;
            }
        }
        #[cfg(unix)]
        for (path, node) in &self.nodes {
            if let Node::Link(target) = node {
                std::os::unix::fs::symlink(target, self.dir.join(path)).map_err(archive_error)?;
            }
        }
        #[cfg(not(unix))]
        if self
            .nodes
            .values()
            .any(|node| matches!(node, Node::Link(_)))
        {
            return Err(unsafe_archive(
                "Archive symlinks are not supported on this platform",
            ));
        }
        self.complete = true;
        Ok(self
            .policy
            .plugin
            .then(|| package_tree(std::mem::take(&mut self.files))))
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if !self.complete {
            let _ = fs::remove_dir_all(self.dir);
        }
    }
}

struct Bounded<R> {
    reader: R,
    remaining: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = self.remaining.saturating_add(1).min(buffer.len() as u64) as usize;
        let len = self.reader.read(&mut buffer[..limit])?;
        self.remaining = self
            .remaining
            .checked_sub(len as u64)
            .ok_or_else(|| io::Error::other("Archive exceeds the uncompressed byte limit"))?;
        Ok(len)
    }
}

/// Extract into a nonexistent directory under a caller-owned private parent.
pub fn extract_zip(reader: impl Read + Seek, dir: &Path) -> Result<(), UpdateError> {
    extract_zip_with_policy(reader, dir, ExtractPolicy::updater()).map(|_| ())
}

/// Extract under a private parent. Plugin policy also returns the canonical tree and
/// sidecar metadata, computed from archive modes rather than the destination filesystem.
pub fn extract_zip_with_policy(
    reader: impl Read + Seek,
    dir: &Path,
    policy: ExtractPolicy,
) -> Result<Option<PackageTree>, UpdateError> {
    let mut remaining = policy.max_bytes;
    let mut archive = zip::ZipArchive::new(reader).map_err(archive_error)?;
    if archive.len() > policy.max_entries || archive.metadata().has_duplicate_names() {
        return Err(unsafe_archive(
            "Too many archive entries or duplicate ZIP names",
        ));
    }
    archive
        .validate_header_consistency()
        .map_err(archive_error)?;
    let mut staging = Staging::new(dir, policy)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(archive_error)?;
        let name = if policy.plugin {
            std::str::from_utf8(entry.name_raw())
                .map_err(archive_error)?
                .into()
        } else {
            entry.name().map_err(archive_error)?
        };
        let path = archive_path(&name)?;
        let mut mode = entry.unix_mode().unwrap_or_default();
        if policy.plugin {
            // zip::unix_mode masks special bits and can synthesize DOS permissions.
            let posix = entry.external_attributes() >> 16;
            reject_special_mode(posix)?;
            if posix != 0 {
                mode = posix;
            }
        }
        let is_dir = entry.is_dir();
        let mut input = Bounded {
            reader: &mut entry,
            remaining,
        };
        match mode & 0o170000 {
            0o120000 if !policy.plugin && !is_dir => {
                let mut target = String::new();
                (&mut input)
                    .take(4097)
                    .read_to_string(&mut target)
                    .map_err(archive_error)?;
                if target.len() > 4096 {
                    return Err(unsafe_archive("Archive symlink target is too long"));
                }
                staging.add(&path, Node::Link(target))?;
            }
            0 | 0o040000 if is_dir || mode & 0o170000 == 0o040000 => {
                if input.read(&mut [0]).map_err(archive_error)? != 0 {
                    return Err(unsafe_archive("Archive directory contains file data"));
                }
                staging.add(&path, Node::Directory)?;
            }
            0 | 0o100000 if !is_dir => {
                staging.file(&path, mode, &mut input)?;
            }
            _ => return Err(unsafe_archive("Disallowed ZIP entry type")),
        }
        let actual = remaining - input.remaining;
        remaining = input.remaining;
        if actual != entry.size() {
            return Err(unsafe_archive("ZIP entry length does not match its header"));
        }
    }
    staging.finish()
}

/// Extract into a nonexistent directory under a caller-owned private parent.
pub fn extract_tar_gz(reader: impl Read, dir: &Path) -> Result<(), UpdateError> {
    extract_tar_gz_with_policy(reader, dir, ExtractPolicy::updater()).map(|_| ())
}

/// Tar counterpart of [`extract_zip_with_policy`]. The byte cap includes tar framing.
pub fn extract_tar_gz_with_policy(
    reader: impl Read,
    dir: &Path,
    policy: ExtractPolicy,
) -> Result<Option<PackageTree>, UpdateError> {
    let mut staging = Staging::new(dir, policy)?;
    let gz = flate2::read::MultiGzDecoder::new(reader);
    let mut archive = tar::Archive::new(Bounded {
        reader: gz,
        remaining: policy.max_bytes,
    });
    // Read raw members so metadata entries cannot hide extra members from the cap.
    // shortcut: only direct tar headers; add bounded PAX/GNU extensions if release paths need them.
    for entry in archive.entries().map_err(archive_error)?.raw(true) {
        let mut entry = entry.map_err(archive_error)?;
        let name = entry.path_bytes();
        let path = archive_path(std::str::from_utf8(&name).map_err(archive_error)?)?;
        let kind = entry.header().entry_type();
        if policy.plugin {
            reject_special_mode(entry.header().mode().map_err(archive_error)?)?;
        }
        if kind.is_file() {
            let size = entry.size();
            let mode = entry.header().mode().map_err(archive_error)?;
            if staging.file(&path, mode, &mut entry)? != size {
                return Err(unsafe_archive("Truncated tar member"));
            }
        } else if kind.is_dir() && entry.size() == 0 {
            staging.add(&path, Node::Directory)?;
        } else if !policy.plugin && kind.is_symlink() && entry.size() == 0 {
            let target = entry
                .link_name_bytes()
                .ok_or_else(|| unsafe_archive("Missing symlink target"))?;
            let target = std::str::from_utf8(&target)
                .map_err(archive_error)?
                .to_owned();
            staging.add(&path, Node::Link(target))?;
        } else {
            return Err(unsafe_archive("Disallowed tar entry type"));
        }
    }
    // Drain through the same budget for CRC validation; accept only tar zero padding.
    let mut remaining = archive.into_inner();
    let mut buffer = [0; 8192];
    loop {
        let n = remaining.read(&mut buffer).map_err(archive_error)?;
        if n == 0 {
            break;
        }
        if buffer[..n].iter().any(|&byte| byte != 0) {
            return Err(unsafe_archive("Nonzero data after tar terminator"));
        }
    }
    staging.finish()
}

#[cfg(any(windows, test))]
fn windows_exec_bit(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["exe", "cmd", "bat", "ps1", "com"]
                .iter()
                .any(|x| ext.eq_ignore_ascii_case(x))
        })
}

fn validate_disk_entry(metadata: &fs::Metadata) -> Result<(), UpdateError> {
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(unsafe_archive("Package contains a link or special file"));
    }
    #[cfg(unix)]
    reject_special_mode(metadata.mode())?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unsafe_archive("Package contains a reparse point"));
        }
    }
    Ok(())
}

fn open_package_file(path: &Path) -> Result<(fs::File, fs::Metadata), UpdateError> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }
    .map_err(archive_error)?;
    #[cfg(windows)]
    let file = ddg_agents_os::fs::open_regular(path).map_err(archive_error)?;
    let metadata = file.metadata().map_err(archive_error)?;
    validate_disk_entry(&metadata)?;
    if !metadata.is_file() {
        return Err(unsafe_archive("Expected a regular package file"));
    }
    #[cfg(unix)]
    let links = metadata.nlink();
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file is open and info is writable, and is read only on success.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(archive_error(io::Error::last_os_error()));
        }
        info.nNumberOfLinks
    };
    if links != 1 {
        return Err(unsafe_archive("Hardlinks are disallowed in packages"));
    }
    Ok((file, metadata))
}

fn walk_package(
    root: &Path,
    mut visit: impl FnMut(&Path, String, bool) -> Result<(), UpdateError>,
) -> Result<(), UpdateError> {
    let root: PathBuf = root.components().collect();
    let metadata = fs::symlink_metadata(&root).map_err(archive_error)?;
    validate_disk_entry(&metadata)?;
    if !metadata.is_dir() {
        return Err(unsafe_archive("Expected a package directory"));
    }
    let mut dirs = vec![PathBuf::new()];
    let mut names = HashSet::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(root.join(&dir)).map_err(archive_error)? {
            let entry = entry.map_err(archive_error)?;
            let path = dir.join(entry.file_name());
            let name = plugin_path(&path)?;
            index_package_path(&mut names, &name, ExtractPolicy::plugin().max_entries)?;
            let metadata = entry.metadata().map_err(archive_error)?;
            validate_disk_entry(&metadata)?;
            let directory = metadata.is_dir();
            visit(&path, name, directory)?;
            if directory {
                dirs.push(path);
            }
        }
    }
    Ok(())
}

/// Freeze a manual package without following links. The caller owns the private
/// parent of the nonexistent `dest`, which must be outside `source`. The caller
/// also owns the trust boundary: this is not isolation from another same-UID writer.
pub fn copy_manual_snapshot(source: &Path, dest: &Path) -> Result<PackageTree, UpdateError> {
    let policy = ExtractPolicy::plugin();
    let mut stage = Staging::new(dest, policy)?;
    let mut remaining = policy.max_bytes;
    walk_package(source, |path, _, directory| {
        if directory {
            return stage.add(path, Node::Directory);
        }
        let (file, _metadata) = open_package_file(&source.join(path))?;
        #[cfg(unix)]
        let mode = _metadata.mode();
        #[cfg(windows)]
        let mode = if windows_exec_bit(path) { 0o111 } else { 0 };
        let mut input = Bounded {
            reader: file,
            remaining,
        };
        stage.file(path, mode, &mut input)?;
        remaining = input.remaining;
        Ok(())
    })?;
    // Manual snapshots always use plugin policy, so they always collect a tree.
    Ok(stage
        .finish()?
        .expect("plugin policy collects package metadata"))
}

/// Rehash the stored regular files with the sidecar's canonical exec bits and
/// compare to the approved digest. Only Unix can cross-check the POSIX mode.
pub fn verify_package_tree(
    root: &Path,
    expected_sha256: &str,
    metadata: &PackageTreeMetadata,
) -> Result<(), UpdateError> {
    let mismatch = || {
        UpdateError::new(
            Code::ChecksumMismatch,
            "Package does not match approved tree metadata or digest",
        )
    };
    if metadata.file_count != metadata.exec_bits.len() {
        return Err(mismatch());
    }
    let mut files = BTreeMap::new();
    let mut remaining = ExtractPolicy::plugin().max_bytes;
    walk_package(root, |path, name, directory| {
        if directory {
            return Ok(());
        }
        let exec = *metadata.exec_bits.get(&name).ok_or_else(mismatch)?;
        let (file, _metadata) = open_package_file(&root.join(path))?;
        #[cfg(unix)]
        if exec != (_metadata.mode() & 0o111 != 0) {
            return Err(mismatch());
        }
        let mut input = Bounded {
            reader: file,
            remaining,
        };
        let file = copy_and_hash(&mut input, io::sink(), exec).map_err(archive_error)?;
        remaining = input.remaining;
        files.insert(name, file);
        Ok(())
    })?;
    if files.len() != metadata.file_count
        || package_tree(files).package_tree_sha256 != expected_sha256
    {
        return Err(mismatch());
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests_archive.rs"]
mod tests;
