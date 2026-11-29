//! Explicit SSH bootstrap and pinned upgrades for DDG hosts.

use crate::{
    AGENT_ACTIVITY_V1, BuildPhase, BuildStage, ByteProgressTracker, InstallProgress,
    InstallProgressDetail, InstallStep, TransferItem, canonical_platform_slug,
};
use crate::dial::{
    DialError, DialErrorKind, DialPolicy, build_ssh_command, classify_ssh_stderr,
    dial_and_handshake, dial_with_policy,
};
use crate::profile::{HostProfile, HostTransport};
use ddg_agents_os::fs::ensure_private_dir;
use ddg_agents_update::integrity::verify_sha256;
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

pub(crate) const HOST_BIN: &str = "ddg-agents-host";
pub(crate) const TERMINAL_BIN: &str = "ddg-terminal-server";
pub(crate) const PROBE_COMMAND: &str =
    r#"sh -c 'printf "DDG_UNAME:%s:%s\n" "$(uname -s)" "$(uname -m)"'"#;

// POSIX sh; do not take a PID from shell expansions or signal the PTY holder.
const RESTART_SERVICES: &str = r#"
set -eu
export LC_ALL=C
if [ "${DDG_RUN_DIR+x}" = x ]; then
    run_dir=$DDG_RUN_DIR
elif [ "${XDG_RUNTIME_DIR+x}" = x ]; then
    run_dir=$XDG_RUNTIME_DIR/ddg
else
    run_dir=${DDG_STATE_DIR-${XDG_STATE_HOME-$HOME/.local/state}/ddg}
fi
case "$run_dir" in /*) ;; *) run_dir=./$run_dir ;; esac
uid=$(id -u)
owner=$(id -un)

list_args() {
    if listing=$(ps -ww -u "$uid" -o pid=,args= 2>/dev/null) || listing=$(ps -u "$uid" -o pid=,args= 2>/dev/null); then
        printf '%s\n' "$listing"
        return
    fi
    # BusyBox ps may not implement -u or keyword= headings.
    if ! listing=$(ps -ww -o pid,user,args 2>/dev/null); then
        listing=$(ps -o pid,user,args) || return 1
    fi
    printf '%s\n' "$listing" | awk -v owner="$owner" '$2 == owner { sub(/^[[:space:]]*/, ""); sub(/[[:space:]]+[^[:space:]]+/, ""); print }'
}

service_pids() {
    listing=$(list_args) || return 1
    printf '%s\n' "$listing" | awk -v self="$$" -v bin="$1" -v mode="$2" '
        $1 ~ /^[1-9][0-9]*$/ && $1+0 > 1 && $1+0 <= 2147483647 && $1 != self {
            i = ($2 == "{" bin "}" ? 3 : 2)
            exe = $i
            sub(/^.*\//, "", exe)
            if (NF == i+1 && exe == bin && $(i+1) == mode) print $1
        }'
}

check_comm() {
    if ! comm=$(ps -p "$1" -o comm= 2>/dev/null); then
        listing=$(ps -o pid,user,comm) || return 1
        comm=$(printf '%s\n' "$listing" | awk -v pid="$1" -v owner="$owner" '$1 == pid && $2 == owner { print $3 }')
    fi
    comm=$(printf '%s\n' "$comm" | awk 'NR != 1 || NF != 1 { exit 1 } { print $1 }') || return 1
    [ "${comm##*/}" = "$2" ] || { [ "$2" = ddg-terminal-server ] && [ "$comm" = ddg-terminal-se ]; }
}

find_service() {
    f=$run_dir/$1.pid
    candidates=$(service_pids "$2" "$3") || return 1
    if [ -e "$f" ] || [ -L "$f" ]; then
        [ ! -L "$f" ] && [ -f "$f" ] || return 1
        # Some awk versions truncate NUL in text records. Read raw bytes instead.
        bytes=$(od -An -v -tu1 -N 12 "$f") || return 1
        pid=$(printf '%s\n' "$bytes" | awk '
            { for (i=1; i<=NF; ++i) {
                if (eol || length(pid)>10) exit 1
                if ($i == 10) eol = 1
                else if ($i >= 48 && $i <= 57) pid = pid sprintf("%c", $i)
                else exit 1
            } }
            END { if (pid !~ /^[1-9][0-9]*$/ || pid+0 <= 1 || pid+0 > 2147483647) exit 1; print pid }') || return 1
        printf '%s\n' "$candidates" | grep -Fxq "$pid" || return 1
    else
        # Legacy hosts have no PID file. Do not guess when several instances match.
        case "$candidates" in
            '') return 0 ;;
            *'
'*) return 1 ;;
            *) pid=$candidates ;;
        esac
    fi
    [ "$pid" != "$$" ] && check_comm "$pid" "$2" || return 1
    printf '%s\n' "$pid"
}

stop_service() {
    pid=$1
    if [ -n "$pid" ]; then
        candidates=$(service_pids "$2" "$3") || return 1
        printf '%s\n' "$candidates" | grep -Fxq "$pid" && check_comm "$pid" "$2" || return 1
        kill -TERM "$pid" || return 1
    fi
    attempts=0
    while :; do
        candidates=$(service_pids "$2" "$3") || return 1
        if [ ! -S "$run_dir/$4" ] && ! printf '%s\n' "$candidates" | grep -Fxq "${pid:-0}"; then
            return 0
        fi
        attempts=$((attempts + 1))
        [ "$attempts" -lt 50 ] || return 1
        sleep 0.1
    done
}

host=$(find_service host ddg-agents-host serve) || { echo 'cannot verify host PID' >&2; exit 1; }
core=$(find_service core ddg-terminal-server core) || { echo 'cannot verify core PID' >&2; exit 1; }
stop_service "$host" ddg-agents-host serve host.sock || { echo 'host did not stop safely' >&2; exit 1; }
stop_service "$core" ddg-terminal-server core terminal.sock || { echo 'core did not stop safely' >&2; exit 1; }
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemotePlatform {
    DarwinArm64,
    DarwinX86_64,
    LinuxX86_64,
    LinuxArm64,
}

impl RemotePlatform {
    pub fn is_darwin(&self) -> bool {
        matches!(self, Self::DarwinArm64 | Self::DarwinX86_64)
    }

    fn requires_verified_release(self) -> bool {
        self.is_darwin() && Some(self) != Self::current()
    }

    pub fn slug(&self) -> &'static str {
        match self {
            Self::DarwinArm64 => "darwin-arm64",
            Self::DarwinX86_64 => "darwin-x86_64",
            Self::LinuxX86_64 => "linux-x86_64",
            Self::LinuxArm64 => "linux-aarch64",
        }
    }

    pub fn docker_platform(&self) -> Option<&'static str> {
        match self {
            Self::LinuxX86_64 => Some("linux/amd64"),
            Self::LinuxArm64 => Some("linux/arm64"),
            Self::DarwinArm64 | Self::DarwinX86_64 => None,
        }
    }

    pub fn current() -> Option<Self> {
        match std::env::consts::OS {
            "macos" => platform_for("Darwin", std::env::consts::ARCH),
            "linux" => platform_for("Linux", std::env::consts::ARCH),
            _ => None,
        }
    }
}

fn platform_for(sysname: &str, machine: &str) -> Option<RemotePlatform> {
    match (sysname, machine) {
        ("Darwin", "arm64" | "aarch64") => Some(RemotePlatform::DarwinArm64),
        ("Darwin", "x86_64") => Some(RemotePlatform::DarwinX86_64),
        ("Linux", "x86_64" | "amd64") => Some(RemotePlatform::LinuxX86_64),
        ("Linux", "aarch64" | "arm64") => Some(RemotePlatform::LinuxArm64),
        _ => None,
    }
}

pub fn parse_uname_output(output: &str) -> Result<RemotePlatform, String> {
    let parts = match output
        .lines()
        .find_map(|line| line.trim().strip_prefix("DDG_UNAME:"))
    {
        Some(line) => line.split(':').collect::<Vec<_>>(),
        None => output.split_whitespace().collect(),
    };
    if let [sysname, machine] = parts.as_slice() {
        platform_for(sysname.trim(), machine.trim())
            .ok_or_else(|| format!("unsupported remote OS or architecture: {sysname} {machine}"))
    } else {
        Err("could not read remote OS and architecture from uname".into())
    }
}

#[derive(Debug)]
pub struct RemoteInstallInfo {
    pub host_id: String,
    pub platform: RemotePlatform,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedBinaries {
    pub host_bin: PathBuf,
    pub terminal_server_bin: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedDaemonPair {
    pub host_bin: PathBuf,
    pub host_sha256: String,
    pub terminal_server_bin: PathBuf,
    pub terminal_server_sha256: String,
}

impl From<ddg_agents_update::UpdateError> for DialError {
    fn from(error: ddg_agents_update::UpdateError) -> Self {
        use ddg_agents_update::UpdateErrorCode as Code;
        let kind = match error.code {
            Code::CodesignInvalid
            | Code::NotarizationInvalid
            | Code::ChecksumMismatch
            | Code::SignatureInvalid
            | Code::SignatureMissing
            | Code::ArchiveUnsafe
            | Code::DisallowedUrlOrHost
            | Code::HostSecurityBlocked
            | Code::ManifestInvalid
            | Code::ProtocolIncompatible
            | Code::RedirectLimitExceeded => DialErrorKind::SecurityBlocked,
            _ => DialErrorKind::Unavailable,
        };
        DialError::new(kind, error.to_string())
    }
}

impl ResolvedBinaries {
    fn if_present(host_bin: PathBuf, terminal_server_bin: PathBuf) -> Option<Self> {
        (host_bin.is_file() && terminal_server_bin.is_file()).then_some(Self {
            host_bin,
            terminal_server_bin,
        })
    }

    fn cached_in(dir: &Path) -> Option<Self> {
        if [HOST_BIN, TERMINAL_BIN]
            .iter()
            .all(|name| dir.join(format!("{name}.sha256")).is_file())
        {
            Self::in_dir(dir)
        } else {
            None
        }
    }

    fn in_dir(dir: &Path) -> Option<Self> {
        Self::if_present(dir.join(HOST_BIN), dir.join(TERMINAL_BIN))
    }
}

pub fn default_dist_dir() -> Option<PathBuf> {
    ddg_agents_os::paths::dist_dir().ok()
}

pub fn find_workspace_root() -> Option<PathBuf> {
    let is_workspace =
        |dir: &Path| dir.join("docker/Dockerfile").is_file() && dir.join("Cargo.toml").is_file();
    std::env::var_os("DDG_WORKSPACE_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .filter(|dir| is_workspace(dir))
        .or_else(|| std::env::current_dir().ok().filter(|dir| is_workspace(dir)))
        .or_else(|| {
            let exe = std::env::current_exe().ok()?;
            exe.parent()?
                .ancestors()
                .find(|dir| is_workspace(dir))
                .map(Path::to_path_buf)
        })
}

pub fn resolve_cached_or_local_binaries_in(
    platform: RemotePlatform,
    dist_dir: Option<&Path>,
    workspace_root: Option<&Path>,
) -> Option<ResolvedBinaries> {
    if platform.requires_verified_release() {
        return None;
    }
    if Some(platform) == RemotePlatform::current() {
        let overrides = || {
            ResolvedBinaries::if_present(
                std::env::var_os("DDG_AGENTS_HOST_BIN")?.into(),
                std::env::var_os("DDG_TERMINAL_SERVER_BIN")?.into(),
            )
        };
        let siblings = || ResolvedBinaries::in_dir(std::env::current_exe().ok()?.parent()?);
        if let Some(bins) = overrides().or_else(siblings) {
            return Some(bins);
        }
        for dir in ["target/release", "target/debug"] {
            if let Some(bins) =
                workspace_root.and_then(|root| ResolvedBinaries::in_dir(&root.join(dir)))
            {
                return Some(bins);
            }
        }
    }
    ResolvedBinaries::cached_in(&dist_dir?.join(platform.slug()))
}

pub fn resolve_cached_or_local_binaries(platform: RemotePlatform) -> Option<ResolvedBinaries> {
    resolve_cached_or_local_binaries_in(
        platform,
        default_dist_dir().as_deref(),
        find_workspace_root().as_deref(),
    )
}

fn unavailable(message: impl Into<String>) -> DialError {
    DialError::new(DialErrorKind::Unavailable, message)
}

fn emit(progress: Option<&mpsc::UnboundedSender<InstallProgress>>, event: InstallProgress) {
    if let Some(tx) = progress {
        let _ = tx.send(event);
    }
}

async fn forward_full_progress(
    mut rx: mpsc::UnboundedReceiver<InstallProgress>,
    tx: &mpsc::UnboundedSender<String>,
) {
    while let Some(event) = rx.recv().await {
        let _ = tx.send(event.format_full());
    }
}

fn build_progress(phase: BuildPhase) -> InstallProgressDetail {
    InstallProgressDetail::BuildKit {
        stage: None,
        step: None,
        phase,
    }
}

#[derive(Default)]
struct BuildKitPlainParser {
    stage: Option<(u8, Option<u16>)>,
    metadata: bool,
    exporting: bool,
}

impl BuildKitPlainParser {
    fn parse(&mut self, line: &[u8]) -> Option<InstallProgressDetail> {
        if self.exporting {
            return None;
        }
        let line = std::str::from_utf8(line.trim_ascii_end())
            .ok()?
            .strip_prefix('#')?;
        let (vertex, header) = line.split_once(' ')?;
        if vertex.is_empty() || !vertex.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if header
            .get(..10)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("exporting "))
        {
            self.exporting = true;
            return Some(build_progress(BuildPhase::Exporting));
        }
        let (bracket, _) = header.strip_prefix('[')?.split_once(']')?;
        let stage = bracket
            .split_ascii_whitespace()
            .find_map(|token| match token {
                "vt-builder" => Some((1, BuildStage::VtBuilder)),
                "rust-builder" => Some((2, BuildStage::RustBuilder)),
                "binaries" => Some((3, BuildStage::Binaries)),
                _ => None,
            });
        let Some((rank, stage)) = stage else {
            if bracket == "internal" && self.stage.is_none() && !self.metadata {
                self.metadata = true;
                return Some(build_progress(BuildPhase::LoadingMetadata));
            }
            return None;
        };
        let step = bracket.split_ascii_whitespace().find_map(|token| {
            let (i, n) = token.split_once('/')?;
            let ordinal = |s: &str| {
                s.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| s.parse::<u16>().ok())
                    .flatten()
            };
            let (i, n) = (ordinal(i)?, ordinal(n)?);
            (1 <= i && i <= n && n <= 999).then_some((i, n))
        });
        let key = (rank, step.map(|(i, _)| i));
        if self.stage.is_some_and(|prior| key <= prior) {
            return None;
        }
        self.stage = Some(key);
        Some(InstallProgressDetail::BuildKit {
            stage: Some(stage),
            step,
            phase: BuildPhase::BuildingStage,
        })
    }
}

async fn drain_buildkit(
    mut stderr: impl AsyncRead + Unpin,
    mut observe: impl FnMut(InstallProgressDetail),
) -> io::Result<Vec<u8>> {
    const TAIL_LIMIT: usize = 4096;
    const LINE_LIMIT: usize = 8192;
    let mut tail = Vec::with_capacity(TAIL_LIMIT);
    let mut line = Vec::with_capacity(LINE_LIMIT);
    let mut chunk = [0; TAIL_LIMIT];
    let mut oversized = false;
    let mut parser = BuildKitPlainParser::default();
    loop {
        let read = stderr.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        tail.drain(..(tail.len() + read).saturating_sub(TAIL_LIMIT));
        tail.extend_from_slice(&chunk[..read]);
        for &byte in &chunk[..read] {
            if byte == b'\n' {
                if !oversized && let Some(detail) = parser.parse(&line) {
                    observe(detail);
                }
                line.clear();
                oversized = false;
            } else if line.len() == LINE_LIMIT {
                oversized = true;
            } else {
                line.push(byte);
            }
        }
    }
    if !oversized && let Some(detail) = parser.parse(&line) {
        observe(detail);
    }
    Ok(tail)
}

fn stderr_tail(stderr: &[u8]) -> String {
    let stderr = stderr.trim_ascii_end();
    String::from_utf8_lossy(&stderr[stderr.len().saturating_sub(1024)..])
        .trim()
        .to_owned()
}

/// Explicit bootstrap uses local binaries or a BuildKit export, not the automatic update checker.
pub async fn resolve_or_build_binaries(
    platform: RemotePlatform,
    progress: Option<&mpsc::UnboundedSender<String>>,
) -> Result<ResolvedBinaries, DialError> {
    let Some(progress) = progress else {
        return resolve_or_build_binaries_with_progress(platform, 3, None, None).await;
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let (result, ()) = tokio::join!(
        async move { resolve_or_build_binaries_with_progress(platform, 3, None, Some(&tx)).await },
        forward_full_progress(rx, progress),
    );
    result
}

pub async fn resolve_or_build_binaries_with_progress(
    platform: RemotePlatform,
    step_index: u8,
    total_steps: Option<u8>,
    progress: Option<&mpsc::UnboundedSender<InstallProgress>>,
) -> Result<ResolvedBinaries, DialError> {
    let notify = |detail| {
        emit(
            progress,
            InstallProgress {
                step: InstallStep::ResolvingBinaries,
                step_index,
                total_steps,
                platform: canonical_platform_slug(platform.slug()),
                detail,
            },
        )
    };
    if platform.requires_verified_release() {
        return Err(unavailable(
            "cross-architecture macOS remote install requires a verified release resolver",
        ));
    }
    notify(InstallProgressDetail::None);
    if let Some(bins) = resolve_cached_or_local_binaries(platform) {
        return Ok(bins);
    }
    let dist_dir = default_dist_dir()
        .ok_or_else(|| unavailable("cannot locate binary cache: set DDG_DIST_DIR or HOME"))?;
    let destination = dist_dir.join(platform.slug());
    let Some(docker_platform) = platform.docker_platform() else {
        return Err(unavailable(format!(
            "place prebuilt {HOST_BIN} and {TERMINAL_BIN} in {}",
            destination.display()
        )));
    };
    let workspace = find_workspace_root().ok_or_else(|| unavailable(format!(
        "cannot find workspace for Docker BuildKit: set DDG_WORKSPACE_DIR or place prebuilt binaries in {}",
        destination.display()
    )))?;

    notify(build_progress(BuildPhase::Starting));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = dist_dir.join(format!(
        ".staging-{}-{}-{nanos}",
        platform.slug(),
        std::process::id()
    ));
    ensure_private_dir(&dist_dir).map_err(|e| unavailable(format!("secure binary cache: {e}")))?;
    ensure_private_dir(&staging)
        .map_err(|e| unavailable(format!("secure binary build staging directory: {e}")))?;
    let result = async {
        let dest_field = format!("dest={}", staging.display());
        let dest_field = if dest_field.contains([',', '"', '\r', '\n']) {
            format!("\"{}\"", dest_field.replace('"', "\"\""))
        } else {
            dest_field
        };
        let mut child = Command::new("docker")
            .args([
                "buildx",
                "build",
                "--progress=plain",
                "--platform",
                docker_platform,
                "--target",
                "binaries",
                "--output",
            ])
            .arg(format!("type=local,{dest_field}"))
            .arg("-f")
            .arg(workspace.join("docker/Dockerfile"))
            .arg(&workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| unavailable(format!("run docker buildx: {e}")))?;
        let stderr = child.stderr.take().expect("BuildKit stderr is piped");
        let (status, tail) = tokio::try_join!(child.wait(), drain_buildkit(stderr, notify))
            .map_err(|e| unavailable(format!("run docker buildx: {e}")))?;
        if !status.success() {
            return Err(unavailable(format!(
                "docker buildx failed ({status}): {}",
                stderr_tail(&tail)
            )));
        }
        notify(build_progress(BuildPhase::Caching));
        publish_binaries(&staging, &destination)
            .await
            .map_err(|e| unavailable(format!("cache built binaries: {e}")))
    }
    .await;
    let _ = fs::remove_dir_all(&staging).await;
    result
}

async fn publish_binaries(staging: &Path, destination: &Path) -> io::Result<ResolvedBinaries> {
    let bins = ResolvedBinaries::in_dir(staging)
        .ok_or_else(|| io::Error::other("Docker export is missing one or both DDG binaries"))?;
    #[cfg(unix)]
    for bin in [&bins.terminal_server_bin, &bins.host_bin] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).await?;
    }

    for (name, path) in [
        (HOST_BIN, &bins.host_bin),
        (TERMINAL_BIN, &bins.terminal_server_bin),
    ] {
        let digest = sha256_hex(&fs::read(path).await?);
        ddg_agents_os::fs::write_atomic(
            &staging.join(format!("{name}.sha256")),
            digest.as_bytes(),
        )?;
    }

    if let Err(err) = fs::rename(staging, destination).await {
        if let Some(cached) = ResolvedBinaries::cached_in(destination) {
            return Ok(cached);
        }
        if !destination.is_dir() {
            return Err(err);
        }
        // Preserve unrelated entries in a partial cache.
        ensure_private_dir(destination)?;
        for name in [HOST_BIN, TERMINAL_BIN] {
            fs::rename(staging.join(name), destination.join(name)).await?;
            let checksum = format!("{name}.sha256");
            fs::rename(staging.join(&checksum), destination.join(&checksum)).await?;
        }
    }
    ResolvedBinaries::cached_in(destination)
        .ok_or_else(|| io::Error::other("binary cache is incomplete"))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn verified_install_payload(
    path: &Path,
    cache: Option<&Path>,
    name: &str,
) -> Result<(Vec<u8>, String), DialError> {
    let bytes = fs::read(path)
        .await
        .map_err(|e| unavailable(format!("read {name}: {e}")))?;
    if bytes.is_empty() {
        return Err(unavailable(format!("{name} is empty")));
    }
    let digest = if let Some(cache) = cache {
        // BuildKit writes these at export; manually supplied cache entries need an independent digest.
        let digest = fs::read_to_string(cache.join(format!("{name}.sha256")))
            .await
            .map_err(|e| unavailable(format!("read cached {name} SHA-256: {e}")))?;
        verify_sha256(bytes.as_slice(), digest.trim()).map_err(|e| {
            DialError::new(
                DialErrorKind::SecurityBlocked,
                format!("cached {name}: {e}"),
            )
        })?;
        digest.trim().to_ascii_lowercase()
    } else {
        // Workspace and explicit development binaries are locally trusted sources.
        sha256_hex(&bytes)
    };
    Ok((bytes, digest))
}

pub fn build_atomic_upload_script(bin_name: &str) -> Result<String, String> {
    atomic_upload_script(bin_name, None)
}

// Hash stdin so the tool's output is independent of the uploaded filename.
// A present but failing or malformed tool must not be masked by fallback.
pub(crate) const REMOTE_SHA256: &str = r#"
verify_sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        line=$(sha256sum < "$1") || return 1
        style=sum
    elif command -v shasum >/dev/null 2>&1; then
        line=$(shasum -a 256 < "$1") || return 1
        style=sum
    elif command -v openssl >/dev/null 2>&1; then
        line=$(openssl dgst -sha256 < "$1") || return 1
        style=openssl
    else
        return 1
    fi
    hash=$(printf '%s\n' "$line" | awk -v style="$style" '
        NR == 1 && NF == 2 && style == "sum" && $2 == "-" {hash=$1}
        NR == 1 && NF == 2 && style == "openssl" && ($1 == "SHA256(stdin)=" || $1 == "SHA2-256(stdin)=" || $1 == "(stdin)=") {hash=$2}
        END {if (NR != 1 || length(hash) != 64 || hash ~ /[^0-9a-fA-F]/) exit 1; print tolower(hash)}
    ') || return 1
    [ "$hash" = "$2" ]
}
"#;

pub(crate) fn sh_command(script: &str) -> String {
    format!("sh -c '{}'", script.replace('\'', "'\\''"))
}

fn atomic_upload_script_with_hash(
    bin_name: &str,
    len: usize,
    sha256: &str,
) -> Result<String, String> {
    upload_script(bin_name, Some(len), Some(sha256))
}

fn atomic_upload_script(bin_name: &str, expected_len: Option<usize>) -> Result<String, String> {
    upload_script(bin_name, expected_len, None)
}

fn upload_script(
    bin_name: &str,
    expected_len: Option<usize>,
    sha256: Option<&str>,
) -> Result<String, String> {
    if bin_name.is_empty()
        || !bin_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err("invalid binary name".into());
    }
    // An interrupted SSH stream can look like EOF remotely; never publish a short upload.
    let check = expected_len.map_or_else(String::new, |len| {
        format!(
            r#"[ "$(wc -c < "$tmp")" -eq {len} ] && [ ! -d "$HOME/.local/bin/{bin_name}" ] && "#
        )
    });
    let hash_check = sha256.map_or_else(String::new, |sha| {
        format!(r#"verify_sha256 "$tmp" '{sha}' && "#)
    });
    let hash_fn = if sha256.is_some() { REMOTE_SHA256 } else { "" };
    Ok(sh_command(&format!(
        r#"{hash_fn}
umask 077 && mkdir -p "$HOME/.local/bin" && tmp="$HOME/.local/bin/.{bin_name}.tmp.$$" && trap 'rm -f "$tmp"' EXIT && trap 'exit 1' INT TERM && (set -C; cat > "$tmp") && {check}{hash_check}chmod 755 "$tmp" && mv -f "$tmp" "$HOME/.local/bin/{bin_name}" && trap - EXIT INT TERM"#
    )))
}

async fn read_ssh_output(
    pipe: Option<impl AsyncRead + Unpin>,
    buf: &mut Vec<u8>,
) -> io::Result<()> {
    if let Some(pipe) = pipe {
        const LIMIT: usize = 64 * 1024;
        pipe.take((LIMIT + 1) as u64).read_to_end(buf).await?;
        if buf.len() > LIMIT {
            return Err(io::Error::other("SSH output exceeds 64 KiB"));
        }
    }
    Ok(())
}

pub(crate) struct SshFailure {
    pub error: DialError,
    pub stderr: Vec<u8>,
}

pub(crate) async fn run_ssh(
    cmd: Command,
    payload: Option<&[u8]>,
    timeout: Duration,
    step: &str,
) -> Result<Vec<u8>, DialError> {
    run_ssh_with_stderr(cmd, payload, timeout, step)
        .await
        .map_err(|failure| failure.error)
}

pub(crate) async fn run_ssh_with_stderr(
    cmd: Command,
    payload: Option<&[u8]>,
    timeout: Duration,
    step: &str,
) -> Result<Vec<u8>, SshFailure> {
    run_ssh_with_stderr_progress(cmd, payload, timeout, step, None).await
}

const SSH_UPLOAD_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UploadEvent {
    Written(u64),
    Flushed,
}

async fn run_ssh_with_stderr_progress(
    mut cmd: Command,
    payload: Option<&[u8]>,
    timeout: Duration,
    step: &str,
    mut on_upload: Option<&mut (dyn FnMut(UploadEvent) + Send)>,
) -> Result<Vec<u8>, SshFailure> {
    if payload.is_none() {
        cmd.stdin(Stdio::null());
    } else {
        cmd.stdout(Stdio::null());
    }
    let mut child = cmd.spawn().map_err(|e| SshFailure {
        error: unavailable(format!("{step}: {e}")),
        stderr: Vec::new(),
    })?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let send = async move {
        if let Some(payload) = payload {
            let mut stdin = stdin.ok_or_else(|| io::Error::other("missing SSH stdin"))?;
            let mut written = 0u64;
            for chunk in payload.chunks(SSH_UPLOAD_CHUNK_BYTES) {
                stdin.write_all(chunk).await?;
                written += chunk.len() as u64;
                if let Some(notify) = on_upload.as_deref_mut() {
                    notify(UploadEvent::Written(written));
                }
            }
            if let Some(notify) = on_upload.as_deref_mut() {
                notify(UploadEvent::Flushed);
            }
            stdin.shutdown().await?;
        }
        Ok::<_, io::Error>(())
    };
    let outcome = tokio::time::timeout(timeout, async {
        let (status, stdout, stderr, sent) = tokio::join!(
            child.wait(),
            read_ssh_output(stdout, &mut out),
            read_ssh_output(stderr, &mut err),
            send,
        );
        let status = status.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(status.to_string());
        }
        stdout.and(stderr).and(sent).map_err(|e| e.to_string())
    })
    .await;
    let reason = match outcome {
        Ok(Ok(())) => return Ok(out),
        Ok(Err(reason)) => reason,
        Err(_) => format!("timed out after {}s", timeout.as_secs()),
    };
    let kind =
        classify_ssh_stderr(&String::from_utf8_lossy(&err)).unwrap_or(DialErrorKind::Unavailable);
    let tail = stderr_tail(&err);
    let mut message = format!("{step}: {reason}");
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(&tail);
    }
    Err(SshFailure {
        error: DialError::new(kind, message),
        stderr: err,
    })
}

/// Returns whether this is an upgrade. Only an unpinned, missing host can bootstrap.
async fn verify_install_target(profile: &HostProfile) -> Result<bool, DialError> {
    if profile.expected_host_id.is_some() {
        dial_with_policy(
            profile,
            "ddg-install-preflight",
            DialPolicy::RequirePinnedHostId,
        )
        .await?;
        return Ok(true);
    }
    match dial_and_handshake(profile, "ddg-install-preflight").await {
        Err(error) if error.kind == DialErrorKind::HostNotInstalled => Ok(false),
        Err(error) => Err(error),
        Ok(_) => Err(DialError::new(
            DialErrorKind::SecurityBlocked,
            "a pinned expected_host_id is required to upgrade an existing host",
        )),
    }
}

async fn verify_installed_host(profile: &HostProfile) -> Result<String, DialError> {
    let transport = dial_and_handshake(profile, "ddg-native-install-verify").await?;
    if transport
        .hello
        .features
        .iter()
        .any(|feature| feature == AGENT_ACTIVITY_V1)
    {
        Ok(transport.hello.host_id)
    } else {
        Err(unavailable(
            "installed host does not advertise agent_activity_v1",
        ))
    }
}

async fn release_payload(path: &Path, digest: String) -> Result<(Vec<u8>, String), DialError> {
    let blocked = |e: io::Error| DialError::new(DialErrorKind::SecurityBlocked, e.to_string());
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).await.map_err(blocked)?;
    // Bound the re-read by the updater's archive extraction limit, even if the cache changes.
    const MAX_BYTES: u64 = 512 * 1024 * 1024;
    let meta = file.metadata().await.map_err(blocked)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BYTES {
        return Err(blocked(io::Error::other("invalid cached daemon file")));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(blocked)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
        return Err(blocked(io::Error::other("invalid cached daemon size")));
    }
    verify_sha256(bytes.as_slice(), &digest)?;
    Ok((bytes, digest.to_ascii_lowercase()))
}

async fn resolve_install_payloads<F, Fut>(
    platform: RemotePlatform,
    total_steps: Option<u8>,
    progress: Option<&mpsc::UnboundedSender<InstallProgress>>,
    cross_darwin_resolver: F,
) -> Result<Vec<(&'static str, (Vec<u8>, String))>, DialError>
where
    F: FnOnce(RemotePlatform, u8, Option<u8>, Option<mpsc::UnboundedSender<InstallProgress>>) -> Fut,
    Fut: std::future::Future<Output = Result<VerifiedDaemonPair, DialError>>,
{
    if platform.requires_verified_release() {
        emit(progress, InstallProgress {
            step: InstallStep::ResolvingBinaries,
            step_index: 3,
            total_steps,
            platform: canonical_platform_slug(platform.slug()),
            detail: InstallProgressDetail::None,
        });
        let pair = cross_darwin_resolver(platform, 3, total_steps, progress.cloned()).await?;
        return Ok(vec![
            (
                TERMINAL_BIN,
                release_payload(&pair.terminal_server_bin, pair.terminal_server_sha256).await?,
            ),
            (
                HOST_BIN,
                release_payload(&pair.host_bin, pair.host_sha256).await?,
            ),
        ]);
    }
    let bins = resolve_or_build_binaries_with_progress(platform, 3, total_steps, progress).await?;
    let cache = default_dist_dir().filter(|root| bins.host_bin.starts_with(root));
    let cache_dir = if let Some(root) = &cache {
        let dir = root.join(platform.slug());
        ensure_private_dir(root)
            .and_then(|()| ensure_private_dir(&dir))
            .map_err(|e| {
                DialError::new(
                    DialErrorKind::SecurityBlocked,
                    format!("secure binary cache: {e}"),
                )
            })?;
        Some(dir)
    } else {
        None
    };
    // Verify both artifacts before changing either remote binary.
    let mut payloads = Vec::new();
    for (name, path) in [
        (TERMINAL_BIN, &bins.terminal_server_bin),
        (HOST_BIN, &bins.host_bin),
    ] {
        payloads.push((
            name,
            verified_install_payload(path, cache_dir.as_deref(), name).await?,
        ));
    }
    Ok(payloads)
}

pub async fn install_remote_host(
    profile: &HostProfile,
    progress: Option<mpsc::UnboundedSender<String>>,
) -> Result<RemoteInstallInfo, DialError> {
    install_remote_host_with_resolver(profile, progress, |_, _| async {
        Err(unavailable(
            "cross-architecture macOS remote install requires a verified release resolver",
        ))
    })
    .await
}

pub async fn install_remote_host_with_resolver<F, Fut>(
    profile: &HostProfile,
    progress: Option<mpsc::UnboundedSender<String>>,
    cross_darwin_resolver: F,
) -> Result<RemoteInstallInfo, DialError>
where
    F: FnOnce(RemotePlatform, Option<mpsc::UnboundedSender<String>>) -> Fut,
    Fut: std::future::Future<Output = Result<VerifiedDaemonPair, DialError>>,
{
    let Some(progress) = progress else {
        return install_remote_host_with_progress(profile, None, |platform, _, _, _| {
            cross_darwin_resolver(platform, None)
        })
        .await;
    };
    let (tx, rx) = mpsc::unbounded_channel();
    let legacy = progress.clone();
    let (result, ()) = tokio::join!(
        install_remote_host_with_progress(profile, Some(tx), |platform, _, _, _| {
            cross_darwin_resolver(platform, Some(legacy))
        }),
        forward_full_progress(rx, &progress),
    );
    result
}

pub async fn install_remote_host_with_progress<F, Fut>(
    profile: &HostProfile,
    progress: Option<mpsc::UnboundedSender<InstallProgress>>,
    cross_darwin_resolver: F,
) -> Result<RemoteInstallInfo, DialError>
where
    F: FnOnce(
        RemotePlatform,
        u8,
        Option<u8>,
        Option<mpsc::UnboundedSender<InstallProgress>>,
    ) -> Fut,
    Fut: std::future::Future<Output = Result<VerifiedDaemonPair, DialError>>,
{
    profile
        .validate()
        .map_err(|e| DialError::new(DialErrorKind::InvalidProfile, e))?;
    let (target, port, known_hosts, identity) = match &profile.transport {
        HostTransport::Ssh {
            target,
            port,
            known_hosts_file,
            identity_file,
        } => (target.clone(), *port, known_hosts_file, identity_file),
        HostTransport::ContainerSsh {
            host,
            port,
            user,
            known_hosts_file,
            identity_file,
        } => (
            format!("{user}@{host}"),
            Some(*port),
            known_hosts_file,
            identity_file,
        ),
        _ => {
            return Err(DialError::new(
                DialErrorKind::InvalidProfile,
                "remote installation requires an SSH transport",
            ));
        }
    };
    let ssh = |command: &str| build_ssh_command(port, known_hosts, identity, &target, command);
    let progress = progress.as_ref();
    let mut snapshot = InstallProgress::preparing();
    emit(progress, snapshot.clone());
    snapshot.step = InstallStep::VerifyingIdentity;
    snapshot.step_index = 1;
    emit(progress, snapshot.clone());
    let upgrade = verify_install_target(profile).await?;
    snapshot.total_steps = Some(if upgrade { 6 } else { 5 });
    snapshot.step = InstallStep::DetectingPlatform;
    snapshot.step_index = 2;
    emit(progress, snapshot.clone());
    let output = run_ssh(
        ssh(PROBE_COMMAND),
        None,
        Duration::from_secs(15),
        "probe remote platform",
    )
    .await?;
    let platform = parse_uname_output(&String::from_utf8_lossy(&output)).map_err(unavailable)?;
    snapshot.platform = canonical_platform_slug(platform.slug());
    let payloads = resolve_install_payloads(
        platform,
        snapshot.total_steps,
        progress,
        cross_darwin_resolver,
    )
    .await?;
    snapshot.step = InstallStep::Uploading;
    snapshot.step_index = 4;
    let file_count = payloads.len() as u8;
    for (idx, (name, (bytes, digest))) in payloads.into_iter().enumerate() {
        let script =
            atomic_upload_script_with_hash(name, bytes.len(), &digest).map_err(unavailable)?;
        let total = bytes.len() as u64;
        let item = if name == TERMINAL_BIN {
            TransferItem::TerminalServer
        } else {
            TransferItem::HostDaemon
        };
        let report = |transferred, total, finalizing| {
            emit(
                progress,
                InstallProgress {
                    detail: InstallProgressDetail::Bytes {
                        item,
                        item_index: Some((idx as u8 + 1, file_count)),
                        transferred,
                        total,
                        finalizing,
                    },
                    ..snapshot.clone()
                },
            )
        };
        let mut tracker = ByteProgressTracker::new(Some(total), None);
        let mut previous = 0;
        if let Some((transferred, total)) = tracker.advance(0) {
            report(transferred, total, false);
        }
        let mut observe = |event| match event {
            UploadEvent::Written(written) => {
                let delta = written - previous;
                previous = written;
                if let Some((transferred, total)) = tracker.advance(delta) {
                    report(transferred, total, false);
                }
            }
            UploadEvent::Flushed => report(total, Some(total), true),
        };
        run_ssh_with_stderr_progress(
            ssh(&script),
            Some(&bytes),
            Duration::from_secs(120),
            &format!("upload {name}"),
            progress.map(|_| &mut observe as &mut (dyn FnMut(UploadEvent) + Send)),
        )
        .await
        .map_err(|failure| failure.error)?;
    }
    if upgrade {
        snapshot.step = InstallStep::Restarting;
        snapshot.step_index = 5;
        emit(progress, snapshot.clone());
        let script = format!("sh -c '{}'", RESTART_SERVICES.replace('\'', "'\\''"));
        run_ssh(
            ssh(&script),
            None,
            Duration::from_secs(30),
            "stop remote host and core",
        )
        .await?;
    }
    snapshot.step = InstallStep::VerifyingConnection;
    snapshot.step_index = if upgrade { 6 } else { 5 };
    emit(progress, snapshot);
    Ok(RemoteInstallInfo {
        host_id: verify_installed_host(profile).await?,
        platform,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            // Leave room for a Unix socket basename even under a build scratch directory.
            let mut nonce = [0; 4];
            ddg_agents_proto::id::fill_csprng(&mut nonce).unwrap();
            let path = std::env::temp_dir().join(format!("i-{name}-{:08x}", u32::from_ne_bytes(nonce)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_pair(dir: &Path) -> ResolvedBinaries {
        std::fs::create_dir_all(dir).unwrap();
        for name in [HOST_BIN, TERMINAL_BIN] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        ResolvedBinaries::in_dir(dir).unwrap()
    }

    #[tokio::test]
    async fn buildkit_progress_ignores_logs_regressions_and_oversized_lines() {
        let mut log = b"#1 [internal] load metadata\r\n#1 [internal] retry\n#2 [vt-builder 1/3] FROM something\n#2 CACHED\n#3 [linux/amd64 rust-builder 6/7] RUN something\n#4 [vt-builder 3/3] COPY late\n#3 [rust-builder 6/7] RUN duplicate\n#3 0.123 [binaries 1/1] /secret\x1b[2J\n#9 [not-a-builder 2/3] /private\n#3 DONE 0.1s\n#3 ERROR secret\n#broken [binaries 1/1]\n#9 [binaries 1/1] ".to_vec();
        log.extend(std::iter::repeat_n(b'!', 64 * 1024));
        log.extend(b"\n#3 [rust-builder 7/7] COPY done\n#4 [binaries 1/2] COPY result\n#5 EXPORTING to client directory\n#5 exporting layers\n#7 [binaries 2/2] COPY late");
        let mut events = Vec::new();
        let tail = drain_buildkit(log.as_slice(), |event| events.push(event))
            .await
            .unwrap();
        assert_eq!(tail, log[log.len() - 4096..]);
        let stage = |stage, i, n| InstallProgressDetail::BuildKit {
            stage: Some(stage),
            step: Some((i, n)),
            phase: BuildPhase::BuildingStage,
        };
        assert_eq!(
            events,
            [
                build_progress(BuildPhase::LoadingMetadata),
                stage(BuildStage::VtBuilder, 1, 3),
                stage(BuildStage::RustBuilder, 6, 7),
                stage(BuildStage::RustBuilder, 7, 7),
                stage(BuildStage::Binaries, 1, 2),
                build_progress(BuildPhase::Exporting),
            ]
        );
        let mut parser = BuildKitPlainParser::default();
        for ordinal in ["0/7", "8/7", "1/1000", "1/７", "+1/2"] {
            assert_eq!(
                BuildKitPlainParser::default()
                    .parse(format!("#3 [rust-builder {ordinal}]").as_bytes()),
                Some(InstallProgressDetail::BuildKit {
                    stage: Some(BuildStage::RustBuilder),
                    step: None,
                    phase: BuildPhase::BuildingStage
                })
            );
        }
        assert_eq!(
            parser.parse(b"#3 [rust-builder]"),
            Some(InstallProgressDetail::BuildKit {
                stage: Some(BuildStage::RustBuilder),
                step: None,
                phase: BuildPhase::BuildingStage,
            })
        );
        assert_eq!(
            parser.parse(b"#3 [rust-builder 1/2]"),
            Some(stage(BuildStage::RustBuilder, 1, 2))
        );
    }

    #[tokio::test]
    async fn ssh_upload_counts_chunks_before_classifying_remote_failure() {
        let tmp = TempDir::new("upload-chunks");
        let path = tmp.0.join("received");
        let chunk = SSH_UPLOAD_CHUNK_BYTES;
        let payload: Vec<_> = (0..(2 * chunk + 1)).map(|i| (i % 251) as u8).collect();
        for (script, expect, sent, times_out) in [
            ("/bin/cat > \"$1\"", None, true, false),
            (
                "/bin/cat > \"$1\"; echo 'Permission denied (publickey).' >&2; exit 255",
                Some(DialErrorKind::AuthRequired),
                true,
                false,
            ),
            (
                "echo 'Host key verification failed.' >&2; exit 255",
                Some(DialErrorKind::HostKeyMismatch),
                false,
                false,
            ),
            (
                "/bin/cat > \"$1\"; exec /bin/sleep 10",
                Some(DialErrorKind::Unavailable),
                true,
                true,
            ),
        ] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script, "fixture"])
                .arg(&path)
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let mut events = Vec::new();
            let outcome = run_ssh_with_stderr_progress(
                cmd,
                Some(&payload),
                Duration::from_secs(if times_out { 1 } else { 5 }),
                "upload fixture",
                Some(&mut |event| events.push(event)),
            )
            .await;
            match (outcome, expect) {
                (Ok(_), None) => {}
                (Err(e), Some(kind)) => {
                    assert_eq!(e.error.kind, kind, "{}", e.error.message);
                    if times_out {
                        assert!(e.error.message.contains("timed out after 1s"));
                    }
                }
                _ => panic!("unexpected upload outcome"),
            }
            if sent {
                assert_eq!(std::fs::read(&path).unwrap(), payload);
                assert_eq!(
                    events,
                    [
                        UploadEvent::Written(chunk as u64),
                        UploadEvent::Written((2 * chunk) as u64),
                        UploadEvent::Written(payload.len() as u64),
                        UploadEvent::Flushed
                    ]
                );
            } else {
                assert!(!events.contains(&UploadEvent::Flushed));
            }
        }
    }

    #[tokio::test]
    async fn typed_install_cold_fresh_cached_upgrade_and_blocked_preflight() {
        use ddg_agents_proto::terminal::PROTOCOL_VERSION;
        use std::os::unix::fs::PermissionsExt;
        const FIXTURE: &str = "DDG_TEST_TYPED_SSH";
        if let Some(root) = std::env::var_os(FIXTURE) {
            let root = PathBuf::from(root);
            let install = |pin: Option<&str>, drop_observer| {
                let profile = HostProfile {
                    expected_host_id: pin.map(str::to_owned),
                    transport: HostTransport::Ssh {
                        target: "fixture.invalid".into(),
                        port: None,
                        known_hosts_file: None,
                        identity_file: None,
                    },
                    ..HostProfile::local_default()
                };
                let (tx, mut rx) = mpsc::unbounded_channel();
                async move {
                    if drop_observer {
                        rx.close();
                    }
                    let result =
                        install_remote_host_with_progress(&profile, Some(tx), |_, _, _, _| async {
                            panic!("Linux must not use Darwin resolver")
                        })
                        .await;
                    let mut events = Vec::new();
                    while let Ok(event) = rx.try_recv() {
                        events.push(event);
                    }
                    (result, events)
                }
            };
            std::fs::write(root.join("fail-build"), b"").unwrap();
            let (failed, events) = install(None, false).await;
            assert!(failed.unwrap_err().message.contains("fixture build failed"));
            assert_eq!(
                events.last().unwrap().detail,
                build_progress(BuildPhase::Starting)
            );
            assert_eq!(std::fs::read_dir(root.join("dist")).unwrap().count(), 0);
            std::fs::remove_file(root.join("fail-build")).unwrap();
            let (fresh, events) = install(None, false).await;
            assert_eq!(fresh.unwrap().host_id, "fixture-host");
            assert!(!root.join("restart").exists());
            assert!(
                events
                    .iter()
                    .any(|e| e.detail == build_progress(BuildPhase::Exporting))
            );
            assert!(
                events
                    .iter()
                    .any(|e| e.detail == build_progress(BuildPhase::Caching))
            );
            assert_eq!(std::fs::read_dir(root.join("dist")).unwrap().count(), 1);
            assert_eq!(
                events.last().map(|e| (e.step, e.step_index, e.total_steps)),
                Some((InstallStep::VerifyingConnection, 5, Some(5)))
            );
            assert!(events[2..].iter().all(|e| e.total_steps == Some(5)));
            let uploads: Vec<_> = events
                .iter()
                .filter_map(|e| match e.detail {
                    InstallProgressDetail::Bytes {
                        item,
                        transferred,
                        total,
                        item_index,
                        finalizing,
                    } => Some((
                        item,
                        item_index,
                        transferred,
                        total,
                        finalizing,
                        e.percent(),
                    )),
                    _ => None,
                })
                .collect();
            assert_eq!(uploads.len(), 6);
            for (idx, (item, len)) in [
                (TransferItem::TerminalServer, 8),
                (TransferItem::HostDaemon, 4),
            ]
            .into_iter()
            .enumerate()
            {
                let index = Some((idx as u8 + 1, 2));
                assert_eq!(
                    uploads[3 * idx..3 * idx + 3],
                    [
                        (item, index, 0, Some(len), false, Some(0)),
                        (item, index, len, Some(len), false, Some(100)),
                        (item, index, len, Some(len), true, None),
                    ]
                );
            }
            let (upgrade, events) = install(Some("fixture-host"), false).await;
            assert!(upgrade.is_ok());
            assert!(root.join("restart").is_file());
            assert!(
                events
                    .iter()
                    .any(|e| e.step == InstallStep::Restarting && e.step_index == 5)
            );
            assert!(
                events
                    .iter()
                    .all(|e| !matches!(e.detail, InstallProgressDetail::BuildKit { .. }))
            );
            assert_eq!(
                events.last().map(|e| (e.step, e.step_index, e.total_steps)),
                Some((InstallStep::VerifyingConnection, 6, Some(6)))
            );
            assert!(install(Some("fixture-host"), true).await.0.is_ok());
            let (blocked, events) = install(Some("other-host"), false).await;
            assert_eq!(blocked.unwrap_err().kind, DialErrorKind::HostIdMismatch);
            assert_eq!(
                events.iter().map(|e| e.step).collect::<Vec<_>>(),
                [InstallStep::Preparing, InstallStep::VerifyingIdentity]
            );
            return;
        }
        let tmp = TempDir::new("typed-flow");
        let arch = if RemotePlatform::current() == Some(RemotePlatform::LinuxX86_64) {
            "aarch64"
        } else {
            "x86_64"
        };
        let ssh = format!(
            r#"#!/bin/sh
case "$*" in
    *DDG_HOST_NOT_INSTALLED*)
        read -r hello
        if [ ! -f "$DDG_TEST_TYPED_SSH/installed" ]; then echo DDG_HOST_NOT_INSTALLED >&2; exit 127; fi
        printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocol_version":{PROTOCOL_VERSION},"host_id":"fixture-host","boot_generation":1,"conn_id":1,"features":["agent_activity_v1"]}}}}'
        ;;
    *DDG_UNAME*) echo 'DDG_UNAME:Linux:{arch}' ;;
    *'DDG_RUN_DIR+x'*) : > "$DDG_TEST_TYPED_SSH/restart" ;;
    *'.ddg-terminal-server.tmp.'*) /bin/cat > "$DDG_TEST_TYPED_SSH/terminal" ;;
    *'.ddg-agents-host.tmp.'*) /bin/cat > "$DDG_TEST_TYPED_SSH/installed" ;;
    *) exit 1 ;;
esac
"#
        );
        let docker = r#"#!/bin/sh
set -eu
case "$*" in *--progress=plain*) ;; *) exit 1;; esac
if [ -f "$DDG_TEST_TYPED_SSH/fail-build" ]; then echo 'fixture build failed' >&2; exit 1; fi
for arg do
    case "$arg" in type=local,dest=*) dest=${arg#type=local,dest=};; esac
done
printf terminal > "$dest/ddg-terminal-server"
printf host > "$dest/ddg-agents-host"
printf '%s\n' '#1 [rust-builder 1/2] RUN compile' '#2 exporting to client directory' >&2
"#;
        for (name, script) in [("ssh", ssh.as_str()), ("docker", docker)] {
            let path = tmp.0.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::create_dir(tmp.0.join("docker-fixture")).unwrap();
        // The workspace probe needs the Dockerfile path; the Docker stub never evaluates it.
        let workspace = tmp.0.join("docker-fixture");
        std::fs::write(workspace.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir(workspace.join("docker")).unwrap();
        std::fs::write(workspace.join("docker/Dockerfile"), "").unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "install::tests::typed_install_cold_fresh_cached_upgrade_and_blocked_preflight",
                "--nocapture",
            ])
            .env(FIXTURE, &tmp.0)
            .env("PATH", &tmp.0)
            .env("DDG_WORKSPACE_DIR", &workspace)
            .env("DDG_DIST_DIR", tmp.0.join("dist"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[tokio::test]
    async fn client_and_install_rejects_pin_mismatch_before_changes() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let tmp = TempDir::new("id");
        let sock = tmp.0.join("s");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let profile = HostProfile {
            expected_host_id: Some("expected".into()),
            transport: HostTransport::Local {
                sock_path: Some(sock.to_string_lossy().into_owned()),
            },
            ..HostProfile::local_default()
        };
        let config_path = tmp.0.join("hosts.json");
        let bytes = serde_json::to_vec(&profile).unwrap();
        std::fs::write(&config_path, &bytes).unwrap();
        let serve = |host_id: &str, supported: bool| {
            let mut hello = serde_json::json!({"protocol_version":1, "host_id":host_id, "boot_generation":1, "conn_id":1});
            if supported {
                hello["features"] = serde_json::json!(["agent_activity_v1"]);
            }
            let response = format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0", "id":1, "result":hello})
            );
            let listener = &listener;
            async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        };
        let (result, ()) = tokio::join!(verify_install_target(&profile), serve("actual", false));
        assert_eq!(result.unwrap_err().kind, DialErrorKind::HostIdMismatch);
        let (result, ()) = tokio::join!(verify_install_target(&profile), serve("expected", false));
        assert!(result.unwrap());
        let (result, ()) = tokio::join!(verify_installed_host(&profile), serve("expected", false));
        assert!(
            result
                .unwrap_err()
                .message
                .contains("does not advertise agent_activity_v1")
        );
        let (result, ()) = tokio::join!(verify_installed_host(&profile), serve("actual", true));
        assert_eq!(result.unwrap_err().kind, DialErrorKind::HostIdMismatch);
        let (result, ()) = tokio::join!(verify_installed_host(&profile), serve("expected", true));
        assert_eq!(result.unwrap(), "expected");
        assert_eq!(std::fs::read(config_path).unwrap(), bytes);
        assert_eq!(profile.expected_host_id.as_deref(), Some("expected"));
    }

    #[test]
    fn client_and_install_restarts_only_verified_services() {
        let tmp = TempDir::new("r");
        let run = &tmp.0;
        let host = run.join("host.pid");
        let core = run.join("core.pid");
        // Stub both the listing and the per-PID comm lookup; never signal real processes.
        let fixtures = r#"
ps() {
    case "$*" in
        *'-p 42 '*) [ "$FORMAT" != busybox ] || return 1
            if [ "$FORMAT" = wrong_comm ]; then printf '%s\n' sleep; else printf '%s\n' '/bin/ddg-agents-host'; fi ;;
        *'-p 43 '*) [ "$FORMAT" != busybox ] || return 1
            printf '%s\n' "$CORE_COMM" ;;
        *'-p 44 '*) printf '%s\n' ddg-terminal-se ;;
        *'-p 45 '*) printf '%s\n' sleep ;;
        *'-p 46 '*) printf '%s\n' ddg-agents-host ;;
        *'-o pid,user,comm'*)
            [ "$FORMAT" = busybox ] || return 1
            owner=$(id -un)
            printf 'PID USER COMMAND\n42 %s ddg-agents-host\n43 %s ddg-terminal-server\n' "$owner" "$owner" ;;
        *'-o pid,user,args'*)
            [ "$FORMAT" = busybox ] || return 1
            owner=$(id -un)
            printf 'PID USER COMMAND\n 99 other ddg-agents-host serve\n'
            [ -e "$DDG_RUN_DIR/42.stopped" ] || printf '42 %s {ddg-agents-host} /home/user/.local/bin/ddg-agents-host serve\n' "$owner"
            [ -e "$DDG_RUN_DIR/43.stopped" ] || printf '43 %s {ddg-terminal-server} /bin/ddg-terminal-server core\n' "$owner"
            printf '44 %s ddg-terminal-server holder\n' "$owner" ;;
        *'-o pid=,args='*)
            [ "$FORMAT" != busybox ] || return 1
            printf '%s ddg-agents-host serve\n' "$$"
            [ -e "$DDG_RUN_DIR/42.stopped" ] || printf '%s\n' '   42 /home/user/.local/bin/ddg-agents-host serve'
            [ -e "$DDG_RUN_DIR/43.stopped" ] || printf '   43\t/bin/ddg-terminal-server core\n'
            printf '%s\n' '44 ddg-terminal-server holder' '45 sleep 60' '46 ddg-agents-host serve-extra' '47 sh -c ddg-agents-host serve' ;;
        *) return 1 ;;
    esac
}
kill() {
    [ "$1" = -TERM ] || return 1
    if [ "$2" = 43 ]; then
        [ -e "$DDG_RUN_DIR/42.stopped" ] && [ ! -S "$DDG_RUN_DIR/host.sock" ] || return 1
    fi
    printf '%s\n' "$2" >> "$DDG_RUN_DIR/signals"
    : > "$DDG_RUN_DIR/$2.stopped"
}
sleep() {
    [ -e "$DDG_RUN_DIR/42.stopped" ] && [ -S "$DDG_RUN_DIR/host.sock" ] || return 1
    rm "$DDG_RUN_DIR/host.sock"
}
"#;
        let execute = |format: &str, comm: &str| {
            for file in ["signals", "42.stopped", "43.stopped"] {
                let _ = std::fs::remove_file(run.join(file));
            }
            let script = format!("{fixtures}\n{RESTART_SERVICES}");
            let output = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("DDG_RUN_DIR", run)
                .env("FORMAT", format)
                .env("CORE_COMM", comm)
                .current_dir(run)
                .output()
                .unwrap();
            let signals = std::fs::read_to_string(run.join("signals")).unwrap_or_default();
            assert!(!run.join("marker").exists());
            (output.status.success(), signals)
        };
        for (format, comm) in [
            ("linux", "ddg-terminal-se"),
            ("bsd", "/bin/ddg-terminal-server"),
            ("busybox", "ddg-terminal-server"),
        ] {
            assert_eq!(execute(format, comm), (true, "42\n43\n".into()));
        }
        std::fs::write(&host, "42\n").unwrap();
        std::fs::write(&core, "43").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(run.join("host.sock")).unwrap();
        assert_eq!(
            execute("linux", "ddg-terminal-se"),
            (true, "42\n43\n".into())
        );
        assert!(!run.join("host.sock").exists());
        assert_eq!(
            execute("wrong_comm", "ddg-terminal-se"),
            (false, String::new())
        );
        assert_eq!(execute("linux", "sleep"), (false, String::new()));
        for payload in [
            "-1",
            "0",
            "1",
            "-42",
            "123;id",
            "$(touch marker)",
            "44",
            "45",
            "46",
            "42\n43",
            "42\n\n",
            "42\0",
            "042",
            "2147483648",
        ] {
            std::fs::write(&host, payload).unwrap();
            assert_eq!(
                execute("linux", "ddg-terminal-se"),
                (false, String::new()),
                "{payload:?}"
            );
        }
        std::fs::remove_file(&host).unwrap();
        std::os::unix::fs::symlink(&core, &host).unwrap();
        assert_eq!(execute("linux", "ddg-terminal-se"), (false, String::new()));
    }

    #[test]
    fn parses_plain_and_bannered_uname_output() {
        use RemotePlatform::*;
        for (input, expected) in [
            ("Darwin arm64", DarwinArm64),
            ("Darwin\nx86_64\n", DarwinX86_64),
            ("Linux x86_64", LinuxX86_64),
            ("Linux amd64", LinuxX86_64),
            ("Linux aarch64", LinuxArm64),
            ("Linux arm64", LinuxArm64),
            (
                "Welcome!\r\nLinux x86_64\r\nDDG_UNAME:Darwin:arm64\r\nBye!",
                DarwinArm64,
            ),
        ] {
            assert_eq!(parse_uname_output(input), Ok(expected));
        }
        for input in [
            "FreeBSD amd64",
            "Linux riscv64",
            "Linux",
            "DDG_UNAME:Linux:",
            "DDG_UNAME:Linux:x86_64:extra",
        ] {
            assert!(parse_uname_output(input).is_err(), "{input}");
        }
    }

    #[test]
    fn upload_script_validates_names() {
        for name in [HOST_BIN, TERMINAL_BIN, "safe_BIN-42"] {
            let script = build_atomic_upload_script(name).unwrap();
            assert!(script.contains(&format!(r#"tmp="$HOME/.local/bin/.{name}.tmp.$$""#)));
            assert!(script.contains(&format!(r#"mv -f "$tmp" "$HOME/.local/bin/{name}""#)));
        }
        for name in [
            "", "../host", "a/b", "a;id", "a'b", "$(id)", "a\nb", "a b", "한글",
        ] {
            assert!(build_atomic_upload_script(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn interrupted_upload_does_not_replace_existing_file() {
        use std::io::Write;
        let tmp = TempDir::new("upload");
        let dir = tmp.0.join(".local/bin");
        let bin = write_pair(&dir).host_bin;
        let script = atomic_upload_script(HOST_BIN, Some(4)).unwrap();
        for (bytes, success) in [(b"bad".as_slice(), false), (b"good".as_slice(), true)] {
            let mut child = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("HOME", &tmp.0)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(bytes).unwrap();
            assert_eq!(child.wait().unwrap().success(), success);
            assert_eq!(
                std::fs::read(&bin).unwrap(),
                if success { bytes } else { HOST_BIN.as_bytes() }
            );
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        }
    }

    #[test]
    fn cross_platform_lookup_requires_both_cached_binaries() {
        let tmp = TempDir::new("cross");
        let platform = if RemotePlatform::current() == Some(RemotePlatform::LinuxArm64) {
            RemotePlatform::LinuxX86_64
        } else {
            RemotePlatform::LinuxArm64
        };
        let dist = tmp.0.join("dist");
        let cache = dist.join(platform.slug());
        let lookup = || resolve_cached_or_local_binaries_in(platform, Some(&dist), Some(&tmp.0));
        write_pair(&tmp.0.join("target/release"));
        let expected = write_pair(&cache);
        std::fs::remove_file(&expected.terminal_server_bin).unwrap();
        assert!(lookup().is_none());
        let expected = write_pair(&cache);
        assert!(lookup().is_none());
        for name in [HOST_BIN, TERMINAL_BIN] {
            assert!(lookup().is_none());
            std::fs::write(
                cache.join(format!("{name}.sha256")),
                sha256_hex(name.as_bytes()),
            )
            .unwrap();
        }
        assert_eq!(lookup(), Some(expected));
    }

    #[tokio::test]
    async fn cross_darwin_requires_verified_bytes_before_any_upload() {
        let platform = if RemotePlatform::current() == Some(RemotePlatform::DarwinX86_64) {
            RemotePlatform::DarwinArm64
        } else {
            RemotePlatform::DarwinX86_64
        };
        let tmp = TempDir::new("verified-darwin");
        let bins = write_pair(&tmp.0.join(platform.slug()));
        write_pair(&tmp.0.join("target/release"));
        assert!(
            resolve_cached_or_local_binaries_in(platform, Some(&tmp.0), Some(&tmp.0)).is_none()
        );
        let pair = VerifiedDaemonPair {
            host_bin: bins.host_bin,
            host_sha256: sha256_hex(HOST_BIN.as_bytes()),
            terminal_server_bin: bins.terminal_server_bin,
            terminal_server_sha256: sha256_hex(TERMINAL_BIN.as_bytes()),
        };
        let resolve = || {
            resolve_install_payloads(platform, Some(5), None, |requested, _, _, _| {
                assert_eq!(requested, platform);
                std::future::ready(Ok(pair.clone()))
            })
        };
        assert_eq!(resolve().await.unwrap().len(), 2);
        for bytes in ["tampered", ""] {
            std::fs::write(&pair.host_bin, bytes).unwrap();
            assert_eq!(
                resolve().await.unwrap_err().kind,
                DialErrorKind::SecurityBlocked
            );
        }
        std::fs::remove_file(&pair.host_bin).unwrap();
        assert_eq!(
            resolve().await.unwrap_err().kind,
            DialErrorKind::SecurityBlocked
        );
    }

    #[tokio::test]
    async fn cross_darwin_install_rejects_changed_host_before_first_upload() {
        use std::os::unix::fs::PermissionsExt;
        const FIXTURE: &str = "DDG_TEST_CROSS_DARWIN_SSH";
        if let Some(dir) = std::env::var_os(FIXTURE) {
            assert_eq!(std::env::var_os("PATH").as_ref(), Some(&dir));
            let bins = ResolvedBinaries::in_dir(Path::new(&dir)).unwrap();
            let profile = HostProfile {
                transport: HostTransport::Ssh {
                    target: "fixture.invalid".into(),
                    port: None,
                    known_hosts_file: None,
                    identity_file: None,
                },
                ..HostProfile::local_default()
            };
            let error = install_remote_host_with_resolver(&profile, None, |_, _| async {
                Ok(VerifiedDaemonPair {
                    host_bin: bins.host_bin,
                    host_sha256: sha256_hex(b"original host bytes"),
                    terminal_server_bin: bins.terminal_server_bin,
                    terminal_server_sha256: sha256_hex(TERMINAL_BIN.as_bytes()),
                })
            })
            .await
            .unwrap_err();
            assert_eq!(error.kind, DialErrorKind::SecurityBlocked);
            assert!(error.message.contains("SHA-256"));
            return;
        }
        // Isolate PATH from parallel tests. Only preflight and uname are allowed to reach ssh.
        let tmp = TempDir::new("mock-ssh");
        write_pair(&tmp.0);
        let ssh = tmp.0.join("ssh");
        let arch = if RemotePlatform::current() == Some(RemotePlatform::DarwinX86_64) {
            "arm64"
        } else {
            "x86_64"
        };
        std::fs::write(
            &ssh,
            format!(
                r#"#!/bin/sh
case "$*" in
    *DDG_HOST_NOT_INSTALLED*) read -r line; echo DDG_HOST_NOT_INSTALLED >&2; exit 127 ;;
    *DDG_UNAME*) : > "$DDG_TEST_CROSS_DARWIN_SSH/probed"; echo 'DDG_UNAME:Darwin:{arch}' ;;
    *) : > "$DDG_TEST_CROSS_DARWIN_SSH/unexpected"; exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "install::tests::cross_darwin_install_rejects_changed_host_before_first_upload",
            ])
            .env(FIXTURE, &tmp.0)
            .env("PATH", &tmp.0)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(tmp.0.join("probed").is_file());
        assert!(!tmp.0.join("unexpected").exists());
    }

    #[test]
    fn local_lookup_prefers_workspace_release_then_debug_then_cache() {
        let Some(platform) = RemotePlatform::current() else {
            return;
        };
        let tmp = TempDir::new("local");
        let dist = tmp.0.join("dist");
        let lookup = || resolve_cached_or_local_binaries_in(platform, Some(&dist), Some(&tmp.0));
        let override_pair = lookup();
        let cache = dist.join(platform.slug());
        let cached = write_pair(&cache);
        for name in [HOST_BIN, TERMINAL_BIN] {
            std::fs::write(
                cache.join(format!("{name}.sha256")),
                sha256_hex(name.as_bytes()),
            )
            .unwrap();
        }
        let debug = write_pair(&tmp.0.join("target/debug"));
        let release = write_pair(&tmp.0.join("target/release"));
        assert_eq!(lookup().as_ref(), override_pair.as_ref().or(Some(&release)));
        std::fs::remove_file(&release.host_bin).unwrap();
        assert_eq!(lookup().as_ref(), override_pair.as_ref().or(Some(&debug)));
        std::fs::remove_file(&debug.terminal_server_bin).unwrap();
        assert_eq!(lookup(), override_pair.or(Some(cached)));
    }

    #[tokio::test]
    async fn ssh_step_preserves_security_diagnostics_on_exit_and_timeout() {
        for (script, expected) in [
            (
                "echo 'Permission denied (publickey).' >&2; exit 255",
                DialErrorKind::AuthRequired,
            ),
            (
                "echo 'Host key verification failed.' >&2; exec sleep 10",
                DialErrorKind::HostKeyMismatch,
            ),
        ] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let error = run_ssh(cmd, None, Duration::from_millis(500), "probe")
                .await
                .unwrap_err();
            assert_eq!(error.kind, expected);
        }
    }

    #[tokio::test]
    async fn cache_publish_requires_a_complete_pair_and_repairs_partial_cache() {
        let tmp = TempDir::new("publish");
        let staging = tmp.0.join("staging");
        let destination = tmp.0.join("destination");
        let pair = write_pair(&staging);
        std::fs::remove_file(&pair.terminal_server_bin).unwrap();
        assert!(publish_binaries(&staging, &destination).await.is_err());
        assert!(!destination.exists());
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join(HOST_BIN), b"old host").unwrap();
        std::fs::write(destination.join(TERMINAL_BIN), b"old server").unwrap();
        write_pair(&staging);
        let cached = publish_binaries(&staging, &destination).await.unwrap();
        for name in [HOST_BIN, TERMINAL_BIN] {
            verified_install_payload(&destination.join(name), Some(&destination), name)
                .await
                .unwrap();
        }
        assert_eq!(
            std::fs::read(&cached.host_bin).unwrap(),
            HOST_BIN.as_bytes()
        );
        assert_eq!(
            std::fs::read(&cached.terminal_server_bin).unwrap(),
            TERMINAL_BIN.as_bytes()
        );
    }
}
