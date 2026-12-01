//! Default-shell launch policy and per-consumer login PATH discovery.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
pub use unix::{DefaultShellLaunch, resolve_default_shell};

/// Import a login PATH on eligible Unix accounts; otherwise return the inherited PATH unchanged.
pub fn resolve_login_path() -> Option<OsString> {
    #[cfg(unix)]
    return unix::resolve(|key| std::env::var_os(key));
    #[cfg(windows)]
    return std::env::var_os("PATH");
}

/// Resolve at most once per process without changing its environment.
pub fn cached_login_path() -> Option<&'static OsStr> {
    static PATH: OnceLock<Option<OsString>> = OnceLock::new();
    PATH.get_or_init(resolve_login_path).as_deref()
}

/// Look for a program name in absolute PATH entries, without executing it.
pub fn find_executable_in_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    let name_path = Path::new(name);
    if !matches!(name_path.components().next(), Some(Component::Normal(part)) if part == OsStr::new(name))
    {
        return None;
    }
    for dir in std::env::split_paths(path?).filter(|dir| dir.is_absolute()) {
        let candidate = dir.join(name);
        #[cfg(unix)]
        if unix::is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            if candidate.is_file() {
                return Some(candidate);
            }
            for suffix in [".exe", ".cmd", ".bat"] {
                let candidate = dir.join(format!("{name}{suffix}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const DISABLE: &str = "DDG_DISABLE_LOGIN_PATH_IMPORT";
    const ACTIVE: &str = "DDG_LOGIN_PATH_PROBE_ACTIVE";
    const BOOTSTRAP_ENV: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PATH",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "ZDOTDIR",
        "TMPDIR",
    ];
    const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
    const STDOUT_LIMIT: usize = 64 * 1024;
    const PATH_LIMIT: usize = 32 * 1024;
    const ENTRY_LIMIT: usize = 512;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DefaultShellLaunch {
        pub program: String,
        pub arg0: Option<String>,
        pub args: Vec<String>,
    }

    pub fn resolve_default_shell(shell_env: Option<&str>) -> DefaultShellLaunch {
        let program = shell_env
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("/bin/sh");
        let (arg0, args) = match Path::new(program).file_name().and_then(OsStr::to_str) {
            Some("zsh" | "bash" | "fish" | "nu") => (None, vec!["-l".into()]),
            Some(name @ ("sh" | "dash" | "ash" | "ksh" | "ksh93" | "mksh" | "tcsh" | "csh")) => {
                (Some(format!("-{name}")), Vec::new())
            }
            _ => (None, Vec::new()),
        };
        DefaultShellLaunch {
            program: program.into(),
            arg0,
            args,
        }
    }

    pub(super) fn is_executable(path: &Path) -> bool {
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: c_path is a live, NUL-terminated C string.
        path.is_file() && unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }

    pub(super) fn resolve(env: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
        let inherited = env("PATH");
        // SAFETY: The ID queries have no preconditions.
        let elevated =
            unsafe { libc::geteuid() != libc::getuid() || libc::getegid() != libc::getgid() };
        if elevated
            || [DISABLE, ACTIVE]
                .iter()
                .any(|key| env(key).as_deref() == Some(OsStr::new("1")))
        {
            return inherited;
        }
        probe(&env, inherited.as_deref()).or(inherited)
    }

    fn probe(
        env: &impl Fn(&str) -> Option<OsString>,
        inherited: Option<&OsStr>,
    ) -> Option<OsString> {
        let shell = PathBuf::from(env("SHELL")?);
        if !shell.is_absolute() {
            return None;
        }
        let mut command = Command::new(&shell);
        match shell.file_name()?.to_str()? {
            "fish" => command.args([
                "-l",
                "-c",
                "printf '%s%s%s' \"$DDG_PATH_START\" (string join : -- $PATH) \"$DDG_PATH_END\"",
            ]),
            name @ ("zsh" | "bash" | "sh" | "dash" | "ash" | "ksh" | "ksh93" | "mksh") => {
                command.arg0(format!("-{name}")).args([
                    "-c",
                    "printf '%s%s%s' \"$DDG_PATH_START\" \"$PATH\" \"$DDG_PATH_END\"",
                ])
            }
            _ => return None,
        };
        if !is_executable(&shell) {
            return None;
        }

        let mut nonce = [0; 16];
        File::open("/dev/urandom")
            .ok()?
            .read_exact(&mut nonce)
            .ok()?;
        let nonce = u128::from_ne_bytes(nonce);
        let start = format!("<DDG-PATH-{nonce:032x}>");
        let end = format!("</DDG-PATH-{nonce:032x}>");
        let home = env("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.is_dir());
        command
            .current_dir(home.as_deref().unwrap_or(Path::new("/")))
            .env_clear()
            .envs(
                BOOTSTRAP_ENV
                    .iter()
                    .filter_map(|&key| env(key).map(|value| (key, value))),
            )
            .env(ACTIVE, "1")
            .env("DDG_PATH_START", &start)
            .env("DDG_PATH_END", &end)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let mut child = command.spawn().ok()?;
        match capture(&mut child, deadline) {
            Ok(Some(stdout)) => {
                parse_and_merge_path(&stdout, start.as_bytes(), end.as_bytes(), inherited)
            }
            Ok(None) => None, // Nonzero status; already reaped.
            Err(_) => {
                // Don't reap the leader until after the signal: descendants may hold stdout open.
                // SAFETY: process_group(0) made the child's positive PID its process group ID.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                None
            }
        }
    }

    fn capture(child: &mut Child, deadline: Instant) -> io::Result<Option<Vec<u8>>> {
        let stdout = child.stdout.as_mut().expect("piped probe stdout");
        let fd = stdout.as_raw_fd();
        // SAFETY: fd is the live read end of the probe's private pipe.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut output = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let remaining = time_left(deadline)?;
            // SAFETY: pollfd points to one initialized pollfd with a live fd.
            let result = unsafe {
                libc::poll(
                    &mut pollfd,
                    1,
                    remaining.as_nanos().div_ceil(1_000_000) as libc::c_int,
                )
            };
            if result < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if result == 0 {
                continue;
            }
            // Read even on POLLHUP, since the pipe may still contain buffered bytes.
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if output.len() + n <= STDOUT_LIMIT => output.extend_from_slice(&buf[..n]),
                Ok(_) => return Err(io::Error::other("login PATH probe stdout limit")),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        // EOF does not imply exit. Keep the same deadline while waiting for the leader.
        loop {
            let remaining = time_left(deadline)?;
            if let Some(status) = child.try_wait()? {
                return Ok(status.success().then_some(output));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }

    fn time_left(deadline: Instant) -> io::Result<Duration> {
        deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }

    fn parse_and_merge_path(
        stdout: &[u8],
        start: &[u8],
        end: &[u8],
        inherited: Option<&OsStr>,
    ) -> Option<OsString> {
        fn single_position(bytes: &[u8], marker: &[u8]) -> Option<usize> {
            let mut hits = bytes
                .windows(marker.len())
                .enumerate()
                .filter(|(_, slice)| *slice == marker);
            let (first, _) = hits.next()?;
            hits.next().is_none().then_some(first)
        }
        let payload = stdout
            .get(single_position(stdout, start)? + start.len()..single_position(stdout, end)?)?;
        let entries = |b: &u8| *b == b':';
        if payload.len() > PATH_LIMIT
            || payload.iter().any(u8::is_ascii_control)
            || payload.split(entries).count() > ENTRY_LIMIT
        {
            return None;
        }
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        let inherited = inherited.map_or(&[][..], OsStr::as_bytes);
        for entry in payload.split(entries).chain(inherited.split(entries)) {
            if entry.starts_with(b"/")
                && !entry.iter().any(u8::is_ascii_control)
                && seen.insert(entry)
            {
                if !merged.is_empty() {
                    merged.push(b':');
                }
                merged.extend_from_slice(entry);
            }
        }
        Some(OsString::from_vec(merged))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::sync::Mutex;

        // Concurrent macOS script spawns can contend with each other's one-second deadline.
        static PROBE: Mutex<()> = Mutex::new(());

        struct Fixture(PathBuf);

        impl Fixture {
            fn new() -> Self {
                let mut template = *b"/tmp/ddg-login-path.XXXXXX\0";
                // SAFETY: mkdtemp takes a writable NUL-terminated template.
                assert!(!unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null());
                Self(PathBuf::from(OsStr::from_bytes(
                    &template[..template.len() - 1],
                )))
            }

            fn executable(&self, name: &str, body: &str) -> PathBuf {
                let path = self.0.join(name);
                // The interpreter starts non-login and HOME comes from the fixture.
                fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
                path
            }

            fn resolve(&self, shell: &Path, extra: &[(&str, &str)]) -> Option<OsString> {
                resolve(|key| {
                    if let Some((_, value)) = extra.iter().find(|(name, _)| *name == key) {
                        return Some((*value).into());
                    }
                    match key {
                        "SHELL" => Some(shell.as_os_str().to_owned()),
                        "HOME" | "ZDOTDIR" => Some(self.0.as_os_str().to_owned()),
                        "PATH" => Some(INHERITED.into()),
                        _ => None,
                    }
                })
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        const INHERITED: &str = "relative::/inherited:/shared";
        const PRINT_PATH: &str = r#"printf '%s' "$DDG_PATH_START/login:/shared$DDG_PATH_END""#;

        #[test]
        fn default_shell_login_policy() {
            for shell in ["zsh", "bash", "fish", "nu"] {
                let program = format!("/path with spaces/{shell}");
                assert_eq!(
                    resolve_default_shell(Some(&program)),
                    DefaultShellLaunch {
                        program,
                        arg0: None,
                        args: vec!["-l".into()],
                    }
                );
            }
            for shell in ["sh", "dash", "ash", "ksh", "ksh93", "mksh", "tcsh", "csh"] {
                assert_eq!(
                    resolve_default_shell(Some(shell)),
                    DefaultShellLaunch {
                        program: shell.into(),
                        arg0: Some(format!("-{shell}")),
                        args: vec![],
                    }
                );
            }
            assert_eq!(
                resolve_default_shell(Some("/opt/wrapper")),
                DefaultShellLaunch {
                    program: "/opt/wrapper".into(),
                    arg0: None,
                    args: vec![],
                }
            );
            for blank in [None, Some(""), Some("  \t")] {
                assert_eq!(
                    resolve_default_shell(blank),
                    resolve_default_shell(Some("/bin/sh"))
                );
            }
        }

        #[test]
        fn default_shell_uses_invoked_symlink_name() {
            let fixture = Fixture::new();
            let link = fixture.0.join("sh");
            symlink(fixture.executable("bash", "exit 0"), &link).unwrap();
            let launch = resolve_default_shell(link.to_str());
            assert_eq!(Path::new(&launch.program), link);
            assert_eq!(launch.arg0.as_deref(), Some("-sh"));
            assert!(launch.args.is_empty());
        }

        #[test]
        fn parses_raw_paths_and_merges_in_order() {
            let inherited = OsStr::from_bytes(b".:/base:/shared:/bad\x7f:/base::/last");
            let parse =
                |stdout| parse_and_merge_path(stdout, b"<start>", b"<end>", Some(inherited));
            assert_eq!(
                parse(b"<start>/clean<end>").unwrap(),
                "/clean:/base:/shared:/last"
            );
            assert_eq!(
                parse(b"banner\n<start>:/space here:.:relative:/shared:/\xff:/shared<end>\nfooter")
                    .unwrap()
                    .as_bytes(),
                b"/space here:/shared:/\xff:/base:/last"
            );
            assert_eq!(parse(b"<start><end>").unwrap(), "/base:/shared:/last");
            assert_eq!(
                parse_and_merge_path(b"<start><end>", b"<start>", b"<end>", None).unwrap(),
                ""
            );
        }

        #[test]
        fn rejects_invalid_frames_and_controls() {
            for stdout in [
                "unframed",
                "<start>/path",
                "/path<end>",
                "<end>/path<start>",
                "<start><start>/path<end>",
                "<start>/path<end><end>",
                "<start>/nul\0<end>",
                "<start>/tab\t<end>",
                "<start>/del\x7f<end>",
            ] {
                assert!(
                    parse_and_merge_path(stdout.as_bytes(), b"<start>", b"<end>", None).is_none(),
                    "{stdout:?}"
                );
            }
        }

        #[test]
        fn enforces_payload_and_entry_limits() {
            let parse = |payload: &str| {
                parse_and_merge_path(
                    format!("<start>{payload}<end>").as_bytes(),
                    b"<start>",
                    b"<end>",
                    None,
                )
            };
            let entry = format!("/{}", "x".repeat(PATH_LIMIT - 1));
            assert_eq!(parse(&entry).unwrap(), entry.as_str());
            assert!(parse(&format!("{entry}x")).is_none());
            let entries = format!("{}/last", "/dup:".repeat(ENTRY_LIMIT - 1));
            assert_eq!(parse(&entries).unwrap(), "/dup:/last");
            assert!(parse(&format!("{entries}:")).is_none());
        }

        #[test]
        fn probe_imports_only_from_successful_exit() {
            let _lock = PROBE.lock().unwrap();
            let fixture = Fixture::new();
            let shell = fixture.executable("bash", PRINT_PATH);
            assert_eq!(
                fixture.resolve(&shell, &[]),
                Some("/login:/shared:/inherited".into())
            );
            let shell = fixture.executable("bash", &format!("{PRINT_PATH}\nexit 7"));
            assert_eq!(fixture.resolve(&shell, &[]), Some(INHERITED.into()));
        }

        #[test]
        fn probe_opt_out_and_recursion_guard_do_not_start_shell() {
            for guard in [DISABLE, ACTIVE] {
                let inherited = resolve(|key| match key {
                    "PATH" => Some(INHERITED.into()),
                    key if key == guard => Some("1".into()),
                    "SHELL" => panic!("guard did not skip the probe"),
                    _ => None,
                });
                assert_eq!(inherited, Some(INHERITED.into()));
            }
        }

        #[test]
        fn probe_rejects_ineligible_shells() {
            let fixture = Fixture::new();
            let non_executable = fixture.0.join("dash");
            fs::write(&non_executable, "not executable").unwrap();
            let directory = fixture.0.join("fish");
            fs::create_dir(&directory).unwrap();
            for shell in [
                PathBuf::from("bin/bash"),
                fixture.0.join("missing/bash"),
                fixture.0.join("nul\0/bash"),
                non_executable,
                directory,
                fixture.executable("tcsh", PRINT_PATH),
                fixture.executable("nu", PRINT_PATH),
                fixture.executable("wrapper", PRINT_PATH),
            ] {
                assert_eq!(fixture.resolve(&shell, &[]), Some(INHERITED.into()));
            }
            assert_eq!(
                resolve(|key| (key == "PATH").then(|| INHERITED.into())),
                Some(INHERITED.into())
            );
        }

        #[test]
        fn probe_clears_secrets_and_loader_variables_and_uses_home() {
            let _lock = PROBE.lock().unwrap();
            let fixture = Fixture::new();
            let shell = fixture.executable("fish", &format!(r#"
                test "$1" = -l && test "$2" = -c || exit 1
                test . -ef "$HOME" && test "$ZDOTDIR" = "$HOME" || exit 1
                test "$DDG_LOGIN_PATH_PROBE_ACTIVE" = 1 || exit 1
                test -z "${{DDG_SESSION_TOKEN+x}}${{LD_PRELOAD+x}}${{LD_LIBRARY_PATH+x}}${{DYLD_INSERT_LIBRARIES+x}}${{DYLD_LIBRARY_PATH+x}}" || exit 1
                if read -r line; then exit 1; fi
                {PRINT_PATH}
            "#));
            let extra = [
                ("DDG_SESSION_TOKEN", "dummy"),
                ("LD_PRELOAD", "dummy"),
                ("LD_LIBRARY_PATH", "dummy"),
                ("DYLD_INSERT_LIBRARIES", "dummy"),
                ("DYLD_LIBRARY_PATH", "dummy"),
            ];
            assert_eq!(
                fixture.resolve(&shell, &extra),
                Some("/login:/shared:/inherited".into())
            );
        }

        #[test]
        fn probe_rejects_stdout_flood_even_with_valid_frame() {
            let _lock = PROBE.lock().unwrap();
            let fixture = Fixture::new();
            // Stream a finite flood larger than the cap, then sleep so a timeout would be distinguishable.
            let shell = fixture.executable(
                "bash",
                &format!("{PRINT_PATH}\n/bin/dd if=/dev/zero bs=65536 count=2\nexec /bin/sleep 10"),
            );
            let start = Instant::now();
            assert_eq!(fixture.resolve(&shell, &[]), Some(INHERITED.into()));
            assert!(start.elapsed() < PROBE_TIMEOUT);
        }

        #[test]
        fn probe_deadline_applies_after_stdout_closes() {
            let _lock = PROBE.lock().unwrap();
            let fixture = Fixture::new();
            let shell = fixture.executable(
                "bash",
                &format!("{PRINT_PATH}\nexec 1>&-\nexec /bin/sleep 10"),
            );
            assert_times_out(&fixture, &shell);
        }

        #[test]
        fn probe_kills_group_when_descendant_keeps_stdout_open() {
            let _lock = PROBE.lock().unwrap();
            let fixture = Fixture::new();
            let shell = fixture.executable(
                "bash",
                &format!("{PRINT_PATH}\n(/bin/sleep 2; : > survived) &\nexit 0"),
            );
            let start = Instant::now();
            assert_times_out(&fixture, &shell);
            // If only the leader was killed, the descendant would write into the fixture.
            std::thread::sleep(Duration::from_millis(2300).saturating_sub(start.elapsed()));
            assert!(!fixture.0.join("survived").exists());
        }

        fn assert_times_out(fixture: &Fixture, shell: &Path) {
            let start = Instant::now();
            assert_eq!(fixture.resolve(shell, &[]), Some(INHERITED.into()));
            // Allow scheduling and post-deadline kill/reap overhead.
            assert!(
                (PROBE_TIMEOUT..PROBE_TIMEOUT + Duration::from_millis(250))
                    .contains(&start.elapsed())
            );
        }

        #[test]
        fn executable_lookup_skips_non_files_and_non_executables() {
            let fixture = Fixture::new();
            fs::create_dir(fixture.0.join("first")).unwrap();
            fs::create_dir(fixture.0.join("second")).unwrap();
            fs::create_dir(fixture.0.join("first/tool")).unwrap();
            fs::write(fixture.0.join("second/tool"), "not executable").unwrap();
            let target = fixture.executable("real-tool", "exit 99");
            let link = fixture.0.join("tool");
            symlink(&target, &link).unwrap();
            let path = std::env::join_paths([
                PathBuf::from("."),
                fixture.0.join("first"),
                fixture.0.join("second"),
                fixture.0.clone(),
            ])
            .unwrap();
            assert_eq!(find_executable_in_path("tool", Some(&path)), Some(link));
            assert_eq!(
                find_executable_in_path("tool", Some(OsStr::new(":.:relative"))),
                None
            );
            assert_eq!(find_executable_in_path("missing", Some(&path)), None);
            assert_eq!(
                find_executable_in_path(target.to_str().unwrap(), Some(&path)),
                None
            );
            assert_eq!(find_executable_in_path("tool", None), None);
        }
    }
}
