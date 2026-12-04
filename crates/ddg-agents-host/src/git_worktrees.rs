use ddg_agents_proto::host::{
    AttachedRepoRecord, RepoWorktreesErrorCode as Code, RepoWorktreesResult, RepoWorktreesStatus,
    WorktreeBranchMode, WorktreeInfo,
};
use ddg_agents_proto::id::sanitize_display_text;
use ddg_agents_proto::rpc::{ErrorKind, RpcError};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

const READ: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(30);
// Leave room for JSON escaping when a list contains up to 16 repositories.
const STDOUT_LIMIT: usize = 128 * 1024;
const STDERR_LIMIT: usize = 16 * 1024;

type GitResult<T> = Result<T, Failure>;

#[derive(Debug)]
pub(super) struct Failure(Code, String);

impl From<Failure> for RpcError {
    fn from(Failure(code, message): Failure) -> Self {
        let (kind, code) = match code {
            Code::GitNotInstalled => (ErrorKind::Unavailable, "git_not_installed"),
            Code::NotAGitRepo => (ErrorKind::InvalidParams, "not_a_git_repo"),
            Code::PathMissing => (ErrorKind::NotFound, "path_missing"),
            Code::PermissionDenied => (ErrorKind::PermissionDenied, "permission_denied"),
            Code::GitCommandFailed => (ErrorKind::InvalidParams, "git_command_failed"),
        };
        RpcError::with_code(kind, code, message, None)
    }
}

fn failed(message: impl Into<String>) -> Failure {
    Failure(Code::GitCommandFailed, message.into())
}

fn fs_error(err: io::Error) -> Failure {
    match err.kind() {
        io::ErrorKind::NotFound => {
            Failure(Code::PathMissing, "Git directory does not exist".into())
        }
        io::ErrorKind::PermissionDenied => {
            Failure(Code::PermissionDenied, "Git path access denied".into())
        }
        _ => failed("could not access Git path"),
    }
}

async fn capture(reader: impl AsyncRead + Unpin, limit: usize) -> GitResult<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| failed("could not read Git output"))?;
    if bytes.len() > limit {
        return Err(failed("Git output exceeded its limit"));
    }
    Ok(bytes)
}

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn checked(self, path: Option<&str>) -> GitResult<Vec<u8>> {
        if self.status.success() {
            return Ok(self.stdout);
        }
        let stderr = std::str::from_utf8(&self.stderr).unwrap_or_default();
        if stderr.starts_with("fatal: not a git repository") {
            return Err(Failure(Code::NotAGitRepo, "not a Git repository".into()));
        }
        if stderr.contains("Permission denied")
            || stderr.starts_with("fatal: detected dubious ownership")
        {
            return Err(Failure(
                Code::PermissionDenied,
                "Git path access denied".into(),
            ));
        }
        // Git can run filters and its diagnostics may contain credentials. Expose only
        // known refusal text and paths the caller already supplied, never raw stderr.
        if let Some(path) = path {
            for suffix in [
                "is a main working tree",
                "contains modified or untracked files, use --force to delete it",
                "already exists",
            ] {
                let line = format!("fatal: '{path}' {suffix}");
                if stderr.starts_with(&format!("{line}\n")) {
                    return Err(failed(line));
                }
            }
        }
        if stderr.starts_with("fatal: cannot remove a locked working tree") {
            return Err(failed(
                "fatal: cannot remove a locked working tree\nuse 'remove -f -f' to override or unlock first",
            ));
        }
        Err(failed("Git worktree command failed"))
    }
}

async fn run(dir: &Path, common_dir: bool, args: &[&str], budget: Duration) -> GitResult<Output> {
    let mut cmd = Command::new("git");
    // Inherited Git variables can redirect a command to a different repository.
    // The child also does not need session tokens, cloud credentials, or tracing.
    cmd.env_clear();
    for key in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "XDG_CONFIG_HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(dir);
    if common_dir {
        cmd.arg("--git-dir=.");
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|err| match err.kind() {
        io::ErrorKind::NotFound => Failure(
            Code::GitNotInstalled,
            "Git is not installed on this host".into(),
        ),
        io::ErrorKind::PermissionDenied => {
            Failure(Code::PermissionDenied, "could not execute Git".into())
        }
        _ => failed("could not execute Git"),
    })?;
    #[cfg(unix)]
    let pid = child.id();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let result = timeout(budget, async {
        // Don't reap the process before draining the pipes; on timeout its
        // reserved PID still identifies only the process group spawned above.
        let (stdout, stderr) =
            tokio::try_join!(capture(stdout, STDOUT_LIMIT), capture(stderr, STDERR_LIMIT),)?;
        let status = child
            .wait()
            .await
            .map_err(|_| failed("could not wait for Git"))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
    .await
    .unwrap_or_else(|_| Err(failed("Git command timed out")));
    if result.is_err() {
        #[cfg(unix)]
        if let Some(pid) = pid {
            // Kill Git's process group as filters can keep the pipes open after Git exits.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
        let _ = child.kill().await;
    }
    result
}

fn absolute(path: &str) -> Result<&Path, RpcError> {
    let p = Path::new(path);
    if !p.is_absolute() || path.contains('\0') {
        return Err(RpcError::invalid_params(
            "Git path must be absolute and contain no NUL bytes",
        ));
    }
    Ok(p)
}

fn directory(path: &Path) -> GitResult<()> {
    if !path.metadata().map_err(fs_error)?.is_dir() {
        return Err(Failure(
            Code::PathMissing,
            "Git path is not a directory".into(),
        ));
    }
    Ok(())
}

// Keep the spelling accepted by Git and by the terminal backend on Windows.
fn canonical(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    #[cfg(windows)]
    if let Some(path) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        return Ok(if let Some(path) = path.strip_prefix(r"UNC\") {
            PathBuf::from(format!(r"\\{path}"))
        } else {
            PathBuf::from(path)
        });
    }
    Ok(path)
}

fn path_text(path: &Path) -> GitResult<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| failed("Git path is not UTF-8"))
}

pub(super) async fn attach(
    path: &str,
    label: Option<&str>,
) -> Result<AttachedRepoRecord, RpcError> {
    resolve_repo(absolute(path)?, label).await.map_err(|err| err.failure.into())
}

pub(super) enum AutoProbeOutcome {
    Repo(AttachedRepoRecord),
    NotGitRepo,
    TransientError(Code, String),
}

pub(super) async fn probe_auto_attach(path: &str) -> AutoProbeOutcome {
    let path = match absolute(path) {
        Ok(path) => path,
        Err(err) => return AutoProbeOutcome::TransientError(Code::GitCommandFailed, err.message),
    };
    match resolve_repo(path, None).await {
        Ok(repo) => AutoProbeOutcome::Repo(repo),
        Err(ResolveError { confirmed_non_git: true, .. }) => AutoProbeOutcome::NotGitRepo,
        Err(ResolveError { failure: Failure(code, msg), .. }) => {
            AutoProbeOutcome::TransientError(code, msg)
        }
    }
}

struct ResolveError {
    confirmed_non_git: bool,
    failure: Failure,
}

impl From<Failure> for ResolveError {
    fn from(failure: Failure) -> Self {
        Self { confirmed_non_git: false, failure }
    }
}

async fn resolve_repo(path: &Path, label: Option<&str>) -> Result<AttachedRepoRecord, ResolveError> {
    directory(path)?;
    let output = run(
        path,
        false,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        READ,
    )
    .await?
    .checked(None)
    .map_err(|failure| ResolveError {
        confirmed_non_git: matches!(failure, Failure(Code::NotAGitRepo, _)),
        failure,
    })?;
    let output = output.strip_suffix(b"\n").ok_or_else(bad_inventory)?;
    #[cfg(windows)]
    let output = output.strip_suffix(b"\r").unwrap_or(output);
    let common_dir = Path::new(utf8(output)?);
    if !common_dir.is_absolute() {
        return Err(failed("Git did not return an absolute common directory").into());
    }
    let common_dir = path_text(&canonical(common_dir).map_err(fs_error)?)?;
    let items = inventory(&common_dir).await?;
    let default = Path::new(&items[0].path)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("Git repository");
    let label = label
        .map(|v| sanitize_display_text(v, 80))
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| sanitize_display_text(default, 80));
    let digest = format!("{:x}", Sha256::digest(common_dir.as_bytes()));
    Ok(AttachedRepoRecord {
        id: format!("repo_{}", &digest[..16]),
        common_dir,
        label,
    })
}

pub(super) async fn inventory(common_dir: &str) -> GitResult<Vec<WorktreeInfo>> {
    let dir = Path::new(common_dir);
    directory(dir)?;
    let deadline = tokio::time::Instant::now() + READ;
    let result = run(dir, true, &["worktree", "list", "--porcelain", "-z"], READ).await?;
    let stderr = &result.stderr;
    let legacy = !result.status.success()
        && (stderr.starts_with(b"error: unknown switch `z'")
            || stderr.starts_with(b"error: unknown option `z'"));
    let result = if legacy {
        run(
            dir,
            true,
            &["worktree", "list", "--porcelain"],
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await?
    } else {
        result
    };
    let items = parse_inventory(&result.checked(None)?, !legacy)?;
    // Git can silently skip unreadable admin entries; in legacy output a path
    // can also look like an extra record. Neither can prove a checkout is absent.
    let registered = match std::fs::read_dir(dir.join("worktrees")) {
        Ok(mut entries) => entries
            .try_fold(1, |count, entry| {
                Ok::<_, io::Error>(count + usize::from(entry?.file_type()?.is_dir()))
            })
            .map_err(fs_error)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => 1,
        Err(err) => return Err(fs_error(err)),
    };
    if items.len() != registered {
        return Err(bad_inventory());
    }
    Ok(items)
}

pub(super) async fn status(repo: &AttachedRepoRecord) -> RepoWorktreesResult {
    let status = match inventory(&repo.common_dir).await {
        Ok(items) => RepoWorktreesStatus::Ok { items },
        Err(Failure(code, message)) => RepoWorktreesStatus::Error { code, message },
    };
    RepoWorktreesResult {
        repo_id: repo.id.clone(),
        status,
    }
}

fn bad_inventory() -> Failure {
    failed("invalid or incomplete Git worktree output")
}

fn utf8(bytes: &[u8]) -> GitResult<&str> {
    std::str::from_utf8(bytes).map_err(|_| bad_inventory())
}

fn parse_inventory(bytes: &[u8], nul: bool) -> GitResult<Vec<WorktreeInfo>> {
    let sep = if nul { 0 } else { b'\n' };
    // A record ends with an empty field, even for the last worktree.
    let bytes = bytes.strip_suffix(&[sep]).ok_or_else(bad_inventory)?;
    let mut items = Vec::new();
    let mut current: Option<WorktreeInfo> = None;
    let mut lines = bytes.split(|b| *b == sep).peekable();
    while let Some(line) = lines.next() {
        if line.is_empty() {
            let item = current.take().ok_or_else(bad_inventory)?;
            if (item.bare
                && (!item.is_main
                    || item.head_sha.is_some()
                    || item.branch.is_some()
                    || item.detached))
                || (!item.bare
                    && (item.head_sha.is_none() || item.branch.is_some() == item.detached))
            {
                return Err(bad_inventory());
            }
            items.push(item);
            continue;
        }
        let key_end = line.iter().position(|b| *b == b' ').unwrap_or(line.len());
        let key = &line[..key_end];
        let value = line.get(key_end + 1..).unwrap_or_default();
        if key == b"worktree" && current.is_none() {
            let mut path = unquote(value, nul)?;
            if !nul && !value.starts_with(b"\"") {
                // Git normally emits this field literally, including line breaks.
                while let Some(line) =
                    lines.next_if(|line| !line.starts_with(b"HEAD ") && *line != b"bare")
                {
                    path.push('\n');
                    path.push_str(utf8(line)?);
                }
            }
            #[cfg(windows)]
            let path = path.replace('/', "\\");
            absolute(&path).map_err(|_| bad_inventory())?;
            current = Some(WorktreeInfo {
                path,
                is_main: items.is_empty(),
                head_sha: None,
                branch: None,
                detached: false,
                bare: false,
                locked: None,
                prunable: None,
            });
            continue;
        }
        let item = current.as_mut().ok_or_else(bad_inventory)?;
        match key {
            b"HEAD"
                if item.head_sha.is_none()
                    && matches!(value.len(), 40 | 64)
                    && value.iter().all(u8::is_ascii_hexdigit) =>
            {
                item.head_sha = Some(utf8(value)?.into())
            }
            b"branch" if item.branch.is_none() => {
                item.branch = Some(
                    utf8(value)?
                        .strip_prefix("refs/heads/")
                        .filter(|b| !b.is_empty())
                        .ok_or_else(bad_inventory)?
                        .into(),
                )
            }
            b"detached" if value.is_empty() && !item.detached => item.detached = true,
            b"bare" if value.is_empty() && !item.bare => item.bare = true,
            b"locked" if item.locked.is_none() => item.locked = Some(unquote(value, nul)?),
            b"prunable" if item.prunable.is_none() => item.prunable = Some(unquote(value, nul)?),
            _ => return Err(bad_inventory()),
        }
    }
    if current.is_some() || items.is_empty() {
        return Err(bad_inventory());
    }
    Ok(items)
}

// Old Git's porcelain format C-quotes control characters and may octal-quote UTF-8.
fn unquote(value: &[u8], nul: bool) -> GitResult<String> {
    if nul || !value.starts_with(b"\"") {
        return Ok(utf8(value)?.into());
    }
    let value = value[1..].strip_suffix(b"\"").ok_or_else(bad_inventory)?;
    let mut bytes = Vec::new();
    let mut iter = value.iter().copied();
    while let Some(byte) = iter.next() {
        bytes.push(match byte {
            b'"' => return Err(bad_inventory()),
            b'\\' => match iter.next().ok_or_else(bad_inventory)? {
                b'\\' => b'\\',
                b'"' => b'"',
                b'a' => 7,
                b'b' => 8,
                b't' => 9,
                b'n' => 10,
                b'v' => 11,
                b'f' => 12,
                b'r' => 13,
                n @ b'0'..=b'3' => {
                    let mut number = n - b'0';
                    for _ in 0..2 {
                        let digit = iter
                            .next()
                            .filter(|b| (b'0'..=b'7').contains(b))
                            .ok_or_else(bad_inventory)?;
                        number = number * 8 + (digit - b'0');
                    }
                    number
                }
                _ => return Err(bad_inventory()),
            },
            _ => byte,
        });
    }
    Ok(utf8(&bytes)?.into())
}

pub(super) fn worktree_path(path: &str) -> Result<String, RpcError> {
    absolute(path)?;
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    Ok(path.to_owned())
}

pub(super) fn live_worktree(path: &str) -> bool {
    let path = Path::new(path);
    path.is_dir() && canonical(path).is_ok_and(|real| real == path)
}

pub(super) fn mutation_path(common_dir: &str, path: &str) -> Result<String, RpcError> {
    let path = absolute(path)?;
    let safe = |path: &Path| {
        !path.components().any(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(".git")),
            _ => false,
        })
    };
    if !safe(path) {
        return Err(RpcError::invalid_params(
            "worktree path cannot contain a .git component",
        ));
    }
    // Resolve symlinks even when the destination does not exist yet.
    for ancestor in path.ancestors() {
        match canonical(ancestor) {
            Ok(base) => {
                let tail = path.strip_prefix(ancestor).expect("ancestor");
                if tail.components().any(|c| c == Component::ParentDir) {
                    return Err(RpcError::invalid_params(
                        "worktree path has an unresolved parent component",
                    ));
                }
                let canonical = if tail.as_os_str().is_empty() {
                    base
                } else {
                    base.join(tail)
                };
                if !safe(&canonical) || canonical.starts_with(common_dir) {
                    return Err(RpcError::invalid_params(
                        "worktree path cannot be inside Git metadata",
                    ));
                }
                return Ok(path_text(&canonical)?);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // Do not treat a dangling symlink as a missing directory.
                if ancestor.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                    return Err(RpcError::invalid_params(
                        "worktree path traverses a dangling symlink",
                    ));
                }
            }
            Err(err) => return Err(fs_error(err).into()),
        }
    }
    Err(RpcError::invalid_params(
        "worktree path has no accessible parent",
    ))
}

fn checked_ref(value: &str) -> Result<&str, RpcError> {
    if value.is_empty() || value.starts_with('-') || value.contains('\0') {
        return Err(RpcError::invalid_params(
            "Git ref must be nonempty and cannot start with '-' or contain NUL",
        ));
    }
    Ok(value)
}

pub(super) async fn add(
    common_dir: &str,
    path: &str,
    mode: &WorktreeBranchMode,
) -> Result<(), RpcError> {
    let dir = Path::new(common_dir);
    directory(dir)?;
    let mut args = vec!["worktree", "add", "--no-guess-remote"];
    match mode {
        WorktreeBranchMode::ExistingBranch { branch } => {
            let branch = checked_ref(branch)?;
            let full_ref = format!("refs/heads/{branch}");
            let output = run(
                dir,
                true,
                &["show-ref", "--verify", "--quiet", "--", &full_ref],
                READ,
            )
            .await?;
            if output.status.code() == Some(1) {
                return Err(RpcError::not_found("local Git branch does not exist"));
            }
            output.checked(None)?;
            args.extend(["--", path, branch]);
        }
        WorktreeBranchMode::NewBranch {
            branch,
            start_point,
        } => {
            args.extend(["-b", checked_ref(branch)?, "--", path]);
            if let Some(start) = start_point {
                args.push(checked_ref(start)?);
            }
        }
        WorktreeBranchMode::Detached { target } => {
            args.extend(["--detach", "--", path, checked_ref(target)?])
        }
    }
    run(dir, true, &args, WRITE).await?.checked(Some(path))?;
    Ok(())
}

pub(super) async fn remove(common_dir: &str, path: &str, force: u8) -> Result<(), RpcError> {
    let mut args = vec!["worktree", "remove"];
    match force {
        0 => (),
        1 => args.push("-f"),
        2 => args.extend(["-f", "-f"]),
        _ => return Err(RpcError::invalid_params("force_level must be 0, 1, or 2")),
    }
    args.extend(["--", path]);
    run(Path::new(common_dir), true, &args, WRITE)
        .await?
        .checked(Some(path))?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
