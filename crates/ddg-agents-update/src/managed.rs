//! Read-only package ownership preflight for local binary replacement.

use crate::{UpdateError, UpdateErrorCode};
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub const DAEMON_TARGETS: &[&str] = &["ddg.exe", "ddg-agents-host.exe", "ddg-terminal-server.exe"];
#[cfg(not(windows))]
pub const DAEMON_TARGETS: &[&str] = &["ddg", "ddg-agents-host", "ddg-terminal-server"];

#[derive(Debug, Eq, PartialEq)]
pub enum ManagedInstall {
    WindowsMsi { install_dir: PathBuf },
    DebianDpkg { package: String },
    Indeterminate { reason: String },
}

impl ManagedInstall {
    pub fn into_error(self) -> UpdateError {
        let message = match self {
            Self::WindowsMsi { install_dir } => format!(
                "DDG at {} is managed by Windows Installer. Close DDG and run the desired DDG Agents MSI.",
                install_dir.display()
            ),
            Self::DebianDpkg { package } => format!(
                "This destination is managed by dpkg ({package}). Upgrade with apt; for DDG use sudo apt install ./ddg-agents_<version>_<arch>.deb."
            ),
            Self::Indeterminate { reason } => format!(
                "Cannot verify that the update destination is unmanaged: {reason}. Use the package manager or installer, or run DDG from your own portable installation."
            ),
        };
        UpdateError::new(UpdateErrorCode::ManagedByPackageManager, message)
    }
}

pub fn check_managed_target(
    install_dir: &Path,
    target_files: &[&str],
) -> Result<Option<ManagedInstall>, UpdateError> {
    #[cfg(any(windows, target_os = "linux"))]
    {
        Ok(platform::check(install_dir, target_files)
            .unwrap_or_else(|reason| Some(ManagedInstall::Indeterminate { reason })))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (install_dir, target_files);
        Ok(None)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{
        collections::BTreeSet,
        fs, io,
        process::{Command, Output},
    };

    const QUERY: &str = "/usr/bin/dpkg-query";
    const DIVERT: &str = "/usr/bin/dpkg-divert";
    const DB: &str = "/var/lib/dpkg";
    const MERGE_DIRS: &[&str] = &["bin", "sbin", "lib", "lib32", "lib64", "libx32"];

    fn system_path(path: &Path) -> bool {
        path.starts_with("/usr")
            || MERGE_DIRS
                .iter()
                .any(|dir| path.starts_with(Path::new("/").join(dir)))
    }

    fn command(tool: &str, args: &[&str]) -> Result<Output, String> {
        Command::new(tool)
            .env_clear()
            .env("LC_ALL", "C.UTF-8")
            .arg(format!("--admindir={DB}"))
            .args(args)
            .output()
            .map_err(|err| format!("{tool}: {err}"))
    }

    fn text(output: &Output) -> Result<&str, String> {
        if !output.status.success() || !output.stderr.is_empty() {
            return Err("dpkg ownership data could not be read cleanly".into());
        }
        std::str::from_utf8(&output.stdout).map_err(|e| e.to_string())
    }

    fn add_aliases(path: &Path, paths: &mut BTreeSet<PathBuf>) {
        paths.insert(path.to_owned());
        for dir in MERGE_DIRS {
            let legacy = Path::new("/").join(dir);
            let usr = Path::new("/usr").join(dir);
            if let Some(alias) = path
                .strip_prefix(&legacy)
                .ok()
                .map(|p| usr.join(p))
                .or_else(|| path.strip_prefix(&usr).ok().map(|p| legacy.join(p)))
                && fs::canonicalize(&legacy).ok().is_some_and(|p| p == usr)
            {
                paths.insert(alias);
            }
        }
    }

    fn active_status(package: &str, line: &str) -> Result<bool, String> {
        let (name, status) = line
            .strip_suffix('\n')
            .and_then(|line| line.split_once('\t'))
            .ok_or("unexpected dpkg package status")?;
        if name != package {
            return Err("dpkg package identity changed during lookup".into());
        }
        match status {
            "installed" | "unpacked" | "half-installed" | "half-configured"
            | "triggers-awaited" | "triggers-pending" => Ok(true),
            "not-installed" | "config-files" => Ok(false),
            _ => Err("unexpected dpkg package status".into()),
        }
    }

    fn search_result<'a>(
        path: &str,
        contents: &'a str,
    ) -> Result<(Vec<&'a str>, Vec<&'a str>), String> {
        let mut owners = Vec::new();
        let mut diversions = Vec::new();
        for line in contents.lines() {
            let (who, file) = line
                .split_once(": ")
                .ok_or("unexpected dpkg ownership record")?;
            if who.starts_with("local diversion ") || who.starts_with("diversion by ") {
                if !Path::new(file).is_absolute() {
                    return Err("invalid dpkg diversion path".into());
                }
                diversions.push(file);
            } else if file == path {
                owners.extend(who.split(", "));
            } else {
                return Err("dpkg answered for a different destination".into());
            }
        }
        Ok((owners, diversions))
    }

    fn first_owner(
        mut paths: BTreeSet<PathBuf>,
        command: impl Fn(&str, &[&str]) -> Result<Output, String>,
    ) -> Result<Option<ManagedInstall>, String> {
        let mut checked = BTreeSet::new();
        let mut diverted = false;
        while let Some(path) = paths.pop_first() {
            if !checked.insert(path.clone()) {
                continue;
            }
            let path = path.to_str().ok_or("destination is not UTF-8")?;
            if path.contains(['\n', '\r']) {
                return Err("destination cannot be represented in dpkg output".into());
            }
            let pattern = path
                .replace('\\', "\\\\")
                .replace('*', "\\*")
                .replace('?', "\\?")
                .replace('[', "\\[");
            let search = command(QUERY, &["--search", "--", &pattern])?;
            if search.status.code() == Some(1)
                && search.stdout.is_empty()
                && search.stderr
                    == format!("dpkg-query: no path found matching pattern {pattern}\n").as_bytes()
            {
                continue;
            }
            let (owners, diversions) = search_result(path, text(&search)?)?;
            for package in owners {
                let status = command(
                    QUERY,
                    &[
                        "--showformat=${binary:Package}\t${db:Status-Status}\\n",
                        "--show",
                        "--",
                        package,
                    ],
                )?;
                if active_status(package, text(&status)?)? {
                    return Ok(Some(ManagedInstall::DebianDpkg {
                        package: package.into(),
                    }));
                }
            }
            if !diversions.is_empty() {
                diverted = true;
                // --search includes both the recorded (from) and actual (to) names,
                // including reverse lookups from a diverted destination.
                for name in diversions {
                    let true_name = command(DIVERT, &["--truename", "--", name])?;
                    let true_name = text(&true_name)?
                        .strip_suffix('\n')
                        .ok_or("invalid dpkg diversion")?;
                    if !Path::new(true_name).is_absolute() {
                        return Err("invalid dpkg diversion path".into());
                    }
                    add_aliases(Path::new(name), &mut paths);
                    add_aliases(Path::new(true_name), &mut paths);
                }
            }
        }
        if diverted {
            Err("destination has a dpkg diversion without a confirmed owning package".into())
        } else {
            Ok(None)
        }
    }

    pub(super) fn check(
        install: &Path,
        target_files: &[&str],
    ) -> Result<Option<ManagedInstall>, String> {
        let dir = fs::canonicalize(install).map_err(|e| format!("{}: {e}", install.display()))?;
        if !dir.is_dir() {
            return Err("installation path is not a directory".into());
        }
        let install = std::path::absolute(install).map_err(|e| e.to_string())?;
        let mut paths = BTreeSet::new();
        for name in target_files {
            let path = dir.join(name);
            add_aliases(&install.join(name), &mut paths);
            add_aliases(&path, &mut paths);
            match path.symlink_metadata() {
                Ok(meta) if meta.is_symlink() => {
                    let target =
                        fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    add_aliases(&target, &mut paths);
                }
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        let exists = |path: &str| {
            Path::new(path)
                .try_exists()
                .map_err(|e| format!("{path}: {e}"))
        };
        if !exists(DB)? {
            return if paths.iter().any(|p| system_path(p)) {
                Err("package ownership is unavailable for a system destination".into())
            } else {
                Ok(None)
            };
        }
        // dpkg can treat a missing status file as an empty database.
        let status = fs::File::open(Path::new(DB).join("status"))
            .map_err(|e| format!("dpkg status: {e}"))?;
        if status.metadata().map_err(|e| e.to_string())?.len() == 0
            && paths.iter().any(|p| system_path(p))
        {
            return Err("dpkg status database is empty".into());
        }
        first_owner(paths, command)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::process::ExitStatusExt;

        #[test]
        fn dpkg_follows_diversions_and_checks_exact_multiarch_status() {
            let paths = BTreeSet::from([PathBuf::from("/usr/bin/ddg.real")]);
            let lookup = |tool: &str, args: &[&str]| {
                let name = *args.last().unwrap();
                let stdout = match (tool, args[0], name) {
                    (QUERY, "--search", "/usr/bin/ddg.real" | "/bin/ddg.real") =>
                        "local diversion from: /usr/bin/ddg\nlocal diversion to: /usr/bin/ddg.real\n".into(),
                    (QUERY, "--search", "/usr/bin/ddg" | "/bin/ddg") =>
                        format!("ddg-agents:amd64, ddg-agents:arm64, ddg-agents-tools: {name}\n"),
                    (DIVERT, "--truename", "/usr/bin/ddg" | "/usr/bin/ddg.real") => "/usr/bin/ddg.real\n".into(),
                    (QUERY, _, "ddg-agents:amd64") => "ddg-agents:amd64\tconfig-files\n".into(),
                    (QUERY, _, "ddg-agents:arm64") => "ddg-agents:arm64\tunpacked\n".into(),
                    other => panic!("unexpected call: {other:?}"),
                };
                Ok(Output {
                    stdout: stdout.into_bytes(),
                    stderr: Vec::new(),
                    status: std::process::ExitStatus::from_raw(0),
                })
            };
            assert_eq!(
                first_owner(paths, lookup).unwrap(),
                Some(ManagedInstall::DebianDpkg {
                    package: "ddg-agents:arm64".into()
                })
            );
            for status in [
                "installed",
                "half-configured",
                "half-installed",
                "triggers-awaited",
                "triggers-pending",
            ] {
                // db:Status-Status deliberately ignores the selection (including hold).
                assert!(
                    active_status("ddg-agents:amd64", &format!("ddg-agents:amd64\t{status}\n"))
                        .unwrap()
                );
            }
            assert!(
                !active_status("ddg-agents:amd64", "ddg-agents:amd64\tnot-installed\n").unwrap()
            );
            assert!(active_status("ddg-agents:amd64", "ddg-agents:arm64\tinstalled\n").is_err());
            assert!(active_status("ddg-agents", "ddg-agents-tools\tinstalled\n").is_err());
        }

        #[test]
        fn usrmerge_aliases_and_dpkg_failures() {
            let mut paths = BTreeSet::new();
            add_aliases(Path::new("/usr/bin/ddg"), &mut paths);
            assert_eq!(
                paths.contains(Path::new("/bin/ddg")),
                Path::new("/bin").canonicalize().ok().as_deref() == Some(Path::new("/usr/bin"))
            );
            assert!(first_owner(paths.clone(), |_, _| Err("database unreadable".into())).is_err());
            assert_eq!(
                first_owner(paths, |_, args| Ok(Output {
                    stdout: Vec::new(),
                    stderr: format!(
                        "dpkg-query: no path found matching pattern {}\n",
                        args.last().unwrap()
                    )
                    .into_bytes(),
                    status: std::process::ExitStatus::from_raw(1 << 8),
                }))
                .unwrap(),
                None
            );
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::{OsStr, OsString},
        fs::OpenOptions,
        io,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr::null_mut,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, LocalFree},
        Globalization::{CSTR_EQUAL, CompareStringOrdinal},
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, READ_CONTROL},
        System::{
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    const MARKER: &str = ".ddg-msi-managed";
    const REGISTRY_KEY: &str = "Software\\DotDotGod\\DDG Agents";

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain([0]).collect()
    }

    fn registry_value(name: &str) -> Result<Option<OsString>, String> {
        let key = wide(REGISTRY_KEY.as_ref());
        let name = wide(name.as_ref());
        let get = |data, bytes| {
            // SAFETY: both strings are NUL-terminated; data is null for sizing or bytes-sized.
            unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                    null_mut(),
                    data,
                    bytes,
                )
            }
        };
        let mut bytes = 0;
        match get(null_mut(), &mut bytes) {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            0 => (),
            status => {
                return Err(format!(
                    "cannot read MSI registration (Windows error {status})"
                ));
            }
        }
        let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
        let status = get(value.as_mut_ptr().cast(), &mut bytes);
        if status != 0 || bytes % 2 != 0 || bytes < 2 {
            return Err("cannot read MSI registration value".into());
        }
        value.truncate(bytes as usize / 2);
        if value.pop() != Some(0) || value.contains(&0) || value.is_empty() {
            return Err("invalid MSI registration value".into());
        }
        Ok(Some(OsString::from_wide(&value)))
    }

    fn normalized(path: &Path) -> Vec<u16> {
        let path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|c| {
                if c == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    c
                }
            })
            .collect();
        let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
        let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
        let mut path = if let Some(share) = path.strip_prefix(unc.as_slice()) {
            [vec![u16::from(b'\\'); 2], share.to_vec()].concat()
        } else {
            path.strip_prefix(verbatim.as_slice())
                .unwrap_or(&path)
                .to_vec()
        };
        while path.last() == Some(&u16::from(b'\\')) {
            path.pop();
        }
        path
    }

    fn same_path(a: &Path, b: &Path) -> bool {
        let (a, b) = (normalized(a), normalized(b));
        // SAFETY: the lengths are in UTF-16 code units, and both buffers live through the call.
        unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
                == CSTR_EQUAL
        }
    }

    fn marker(dir: &Path) -> Result<bool, String> {
        match dir.join(MARKER).symlink_metadata() {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(format!("cannot read MSI destination marker: {err}")),
        }
    }

    fn registration(
        dir: &Path,
        method: Option<&OsStr>,
        registered: Option<&Path>,
    ) -> Result<bool, String> {
        let Some(registered) = registered else {
            return if method.is_some() {
                Err("MSI registration has no installation path".into())
            } else {
                Ok(false)
            };
        };
        if !registered.is_absolute() {
            return Err("MSI registration path is not absolute".into());
        }
        let matches = if same_path(dir, registered) {
            true
        } else {
            match registered.canonicalize() {
                Ok(registered) => same_path(dir, &registered),
                Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                Err(err) => {
                    return Err(format!("cannot resolve the registered MSI location: {err}"));
                }
            }
        };
        if matches && method != Some(OsStr::new("msi")) {
            return Err("destination MSI registration is incomplete or inconsistent".into());
        }
        Ok(matches)
    }

    fn current_user() -> io::Result<Vec<usize>> {
        // SAFETY: OpenProcessToken initializes the handle on success. The second token
        // query writes into an aligned buffer sized by the first call.
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token);
            let mut bytes = 0;
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut bytes);
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
                || (bytes as usize) < std::mem::size_of::<TOKEN_USER>()
            {
                return Err(err);
            }
            let mut user = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
            if GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(user)
        }
    }

    fn require_current_owner(path: &Path, user: &[usize]) -> Result<(), String> {
        let error = |detail| format!("cannot verify ownership of {}: {detail}", path.display());
        let handle = OpenOptions::new()
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(|err| error(err.to_string()))?;
        // SAFETY: GetSecurityInfo allocates the descriptor backing owner on success.
        // The token SID is backed by the aligned, live buffer from current_user().
        unsafe {
            let mut owner = null_mut();
            let mut descriptor = null_mut();
            let status = GetSecurityInfo(
                handle.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            );
            if status != 0 {
                return Err(error(format!("Windows error {status}")));
            }
            let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            let matches = !owner.is_null() && EqualSid(owner, sid) != 0;
            LocalFree(descriptor);
            if !matches {
                return Err(error(
                    "the destination is not owned by the current user".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn check(
        install: &Path,
        target_files: &[&str],
    ) -> Result<Option<ManagedInstall>, String> {
        let dir = install
            .canonicalize()
            .map_err(|err| format!("{}: {err}", install.display()))?;
        if !dir.is_dir() {
            return Err("installation path is not a directory".into());
        }
        if marker(&dir)? {
            return Ok(Some(ManagedInstall::WindowsMsi { install_dir: dir }));
        }
        let method = registry_value("InstallMethod")?;
        let registered = registry_value("InstallDir")?;
        if registration(
            &dir,
            method.as_deref(),
            registered.as_deref().map(Path::new),
        )? {
            return Ok(Some(ManagedInstall::WindowsMsi { install_dir: dir }));
        }
        let user = current_user()
            .map_err(|err| format!("cannot identify the current Windows user: {err}"))?;
        require_current_owner(&dir, &user)?;
        for name in target_files {
            let path = dir.join(name);
            match path.symlink_metadata() {
                Ok(meta) if !meta.is_file() || meta.is_symlink() => {
                    return Err(format!(
                        "{} is not a regular executable destination",
                        path.display()
                    ));
                }
                Ok(_) => require_current_owner(&path, &user)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(err) => return Err(format!("{}: {err}", path.display())),
            }
        }
        Ok(None)
    }

    #[cfg(all(test, feature = "network"))]
    mod tests {
        use super::*;
        use std::fs;

        #[test]
        fn registry_and_marker_are_destination_scoped() {
            let msi_dir = Path::new(r"C:\Users\Example\AppData\Local\Programs\DDG Agents");
            let alias = Path::new(r"\\?\c:\USERS\example\APPDATA\LOCAL\PROGRAMS\ddg agents\");
            let method = Some(OsStr::new("msi"));
            assert!(same_path(msi_dir, alias));
            assert!(registration(msi_dir, method, Some(alias)).unwrap());
            assert!(registration(msi_dir, None, Some(alias)).is_err());
            assert!(registration(msi_dir, method, None).is_err());

            let root = tempfile::tempdir().unwrap();
            let msi = root.path().join("DDG Agents");
            let portable = root.path().join("portable");
            fs::create_dir(&msi).unwrap();
            fs::create_dir(&portable).unwrap();
            fs::write(msi.join(MARKER), []).unwrap();
            assert!(matches!(
                check_managed_target(&msi, DAEMON_TARGETS).unwrap(),
                Some(ManagedInstall::WindowsMsi { .. })
            ));
            assert!(marker(&msi).unwrap());
            assert!(!marker(&portable).unwrap());
            assert!(!registration(&portable.canonicalize().unwrap(), method, Some(&msi)).unwrap());
            let user = current_user().unwrap();
            assert!(require_current_owner(&root.path().join("unreadable"), &user).is_err());
        }
    }
}
