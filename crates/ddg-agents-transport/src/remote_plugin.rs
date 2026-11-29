//! Operator plugin management over a single pinned SSH profile; never uses connect.

use crate::{
    DialError, DialErrorKind, HostProfile, HostTransport, classify_ssh_stderr,
    dial::build_pinned_ssh_command,
    install::{PROBE_COMMAND, parse_uname_output},
};
use ddg_agents_proto::{
    plugin::admin::{AckResult, ReleaseInstallParams},
    rpc::RpcError,
};
use serde::Serialize;
use serde_json::Value;
use std::{io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const HEADER_LIMIT: usize = 16 * 1024;
const REPLY_LIMIT: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(140);
const WINDOWS_PROBE: &str = "cmd.exe /d /c echo DDG_WINDOWS_ARCH:%PROCESSOR_ARCHITECTURE%";

#[derive(Debug)]
pub enum AdminError {
    Dial(DialError),
    Rpc(RpcError),
    InvalidResponse,
    CommitUncertain,
}

#[derive(Clone, Copy)]
pub enum Operation {
    InspectReadonly,
    TrustPrepare,
    TrustCommit,
    StageAbort,
    Reload,
    Revoke,
    Uninstall,
}

impl Operation {
    pub fn rpc(self) -> &'static str {
        match self {
            Self::InspectReadonly => "admin.plugin_inspect_readonly",
            Self::TrustPrepare => "admin.plugin_trust_prepare",
            Self::TrustCommit => "admin.plugin_trust_commit",
            Self::StageAbort => "admin.plugin_stage_abort",
            Self::Reload => "admin.plugin_reload",
            Self::Revoke => "admin.plugin_revoke",
            Self::Uninstall => "admin.plugin_uninstall",
        }
    }

    fn helper(self) -> &'static str {
        match self {
            Self::InspectReadonly => "inspect-readonly",
            Self::TrustPrepare => "trust-prepare",
            Self::TrustCommit => "trust-commit",
            Self::StageAbort => "stage-abort",
            Self::Reload => "reload",
            Self::Revoke => "revoke",
            Self::Uninstall => "uninstall",
        }
    }
}

pub struct PinnedPluginSsh<'a> {
    profile: &'a HostProfile,
    id: &'a str,
}

impl<'a> PinnedPluginSsh<'a> {
    pub fn new(profile: &'a HostProfile) -> Result<Self, DialError> {
        profile
            .validate()
            .map_err(|_| DialError::new(DialErrorKind::InvalidProfile, "invalid SSH profile"))?;
        let id = profile.expected_host_id.as_deref().filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
        match (&profile.transport, id) {
            (HostTransport::Ssh { .. }, Some(id)) => Ok(Self { profile, id }),
            _ => Err(DialError::new(
                DialErrorKind::SecurityBlocked,
                "plugin admin requires a single SSH profile with a valid pinned host ID",
            )),
        }
    }

    fn ssh(&self, remote: &str) -> Command {
        let HostTransport::Ssh {
            target,
            port,
            known_hosts_file,
            identity_file,
        } = &self.profile.transport
        else {
            unreachable!()
        };
        // Place the forwarding guard before the target and command.
        let cmd = build_pinned_ssh_command(*port, known_hosts_file, identity_file, target, remote);
        // Preserve the shared SSH setup (including platform-specific path quoting).
        // OpenSSH -F is deliberately not used: configured host aliases are supported.
        let mut guarded = Command::new(cmd.as_std().get_program());
        guarded
            .args(["-o", "ClearAllForwardings=yes"])
            .args(cmd.as_std().get_args());
        for (key, value) in cmd.as_std().get_envs() {
            match value {
                Some(value) => {
                    guarded.env(key, value);
                }
                None => {
                    guarded.env_remove(key);
                }
            }
        }
        guarded.env_remove("DDG_SESSION_TOKEN");
        guarded
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        guarded
    }

    fn helper(&self, operation: &str) -> Command {
        self.ssh(&format!(
            r#"sh -c 'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || {{ echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }}; exec "$p" plugin-admin {operation} --expected-host-id {}'"#,
            self.id
        ))
    }

    /// Read only OS/architecture, not the DDG socket. Used only when platform selection needs it.
    pub async fn platform(&self) -> Result<&'static str, AdminError> {
        match run(self.ssh(PROBE_COMMAND), &[], &[], false).await {
            Ok(reply) => {
                if let Ok(platform) = parse_uname_output(&String::from_utf8_lossy(&reply)) {
                    return Ok(platform.slug());
                }
            }
            Err(AdminError::InvalidResponse) => {}
            Err(error) => return Err(error),
        }
        let reply = run(self.ssh(WINDOWS_PROBE), &[], &[], false).await?;
        windows_platform(&String::from_utf8_lossy(&reply)).ok_or(AdminError::InvalidResponse)
    }

    pub async fn call(
        &self,
        operation: Operation,
        params: impl Serialize,
    ) -> Result<Value, AdminError> {
        let reply = run(
            self.helper(operation.helper()),
            &header(params)?,
            &[],
            false,
        )
        .await?;
        decode(&reply).ok_or(AdminError::InvalidResponse)
    }

    pub async fn install(
        &self,
        params: &ReleaseInstallParams,
        body: &[u8],
    ) -> Result<AckResult, AdminError> {
        if params.expected_host_id != self.id
            || params.asset_size != body.len() as u64
            || !(1..=64 * 1024 * 1024).contains(&body.len())
        {
            return Err(AdminError::InvalidResponse);
        }
        let reply = run(self.helper("release-install"), &header(params)?, body, true).await?;
        decode::<AckResult>(&reply)
            .filter(|ack| ack.ok)
            .ok_or(AdminError::CommitUncertain)
    }
}

fn windows_platform(reply: &str) -> Option<&'static str> {
    match reply.trim() {
        "DDG_WINDOWS_ARCH:AMD64" => Some("windows-x86_64"),
        "DDG_WINDOWS_ARCH:ARM64" => Some("windows-aarch64"),
        _ => None,
    }
}

fn header(params: impl Serialize) -> Result<Vec<u8>, AdminError> {
    let mut bytes = serde_json::to_vec(&params).map_err(|_| AdminError::InvalidResponse)?;
    bytes.push(b'\n');
    if bytes.len() > HEADER_LIMIT {
        return Err(AdminError::InvalidResponse);
    }
    Ok(bytes)
}

fn decode<T: serde::de::DeserializeOwned>(reply: &[u8]) -> Option<T> {
    let line = reply.strip_suffix(b"\n")?;
    if line.contains(&b'\n') {
        return None;
    }
    serde_json::from_slice(line).ok()
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(io::Error::other("oversized helper response"));
    }
    Ok(bytes)
}

async fn run(
    mut cmd: Command,
    header: &[u8],
    body: &[u8],
    commit: bool,
) -> Result<Vec<u8>, AdminError> {
    let lost = || {
        if commit {
            AdminError::CommitUncertain
        } else {
            AdminError::InvalidResponse
        }
    };
    let mut child = cmd.spawn().map_err(|_| {
        AdminError::Dial(DialError::new(
            DialErrorKind::Unavailable,
            "could not start OpenSSH",
        ))
    })?;
    timeout(TIMEOUT, async {
        let mut input = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let send = async move {
            // A helper can reject the pin or return host_not_running before reading the body.
            let sent = async {
                input.write_all(header).await?;
                input.write_all(body).await
            }
            .await;
            Ok::<_, io::Error>(sent)
        };
        let (sent, reply, diagnostic) = tokio::try_join!(
            send,
            bounded(stdout, REPLY_LIMIT),
            bounded(stderr, HEADER_LIMIT)
        )
        .map_err(|_| lost())?;
        if !child.wait().await.map_err(|_| lost())?.success() {
            let diagnostic = String::from_utf8_lossy(&diagnostic);
            if let Some(error) = diagnostic
                .lines()
                .filter_map(|line| line.strip_prefix("ddg-agents-host: "))
                .find_map(|wire| serde_json::from_str(wire).ok())
            {
                return Err(AdminError::Rpc(error));
            }
            if let Some(kind @ (DialErrorKind::HostKeyMismatch | DialErrorKind::AuthRequired)) =
                classify_ssh_stderr(&diagnostic)
            {
                return Err(AdminError::Dial(DialError::new(
                    kind,
                    "OpenSSH rejected the connection",
                )));
            }
            if diagnostic.lines().any(|line| line == "DDG_HOST_NOT_INSTALLED") {
                return Err(AdminError::Dial(DialError::new(
                    DialErrorKind::HostNotInstalled,
                    "ddg-agents-host is not installed on the remote host",
                )));
            }
            return Err(lost());
        }
        sent.map_err(|_| lost())?;
        Ok(reply)
    })
    .await
    .map_err(|_| {
        if commit {
            AdminError::CommitUncertain
        } else {
            AdminError::Dial(DialError::new(
                DialErrorKind::Unavailable,
                "plugin-admin SSH command timed out",
            ))
        }
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ut07_ssh_command_only_takes_a_literal_pin_and_platform_marks() {
        let mut profile: HostProfile = serde_json::from_value(json!({
            "id":"fixture", "label":"Fixture", "transport":{"kind":"ssh", "target":"fixture.invalid"},
        })).unwrap();
        for pin in [
            None,
            Some("host; other"),
            Some("host\nother"),
            Some("host$(other)"),
        ] {
            profile.expected_host_id = pin.map(str::to_owned);
            assert!(PinnedPluginSsh::new(&profile).is_err());
        }
        profile.expected_host_id = Some("host_01-a".into());
        let pinned = PinnedPluginSsh::new(&profile).unwrap();
        let command = pinned.helper(Operation::InspectReadonly.helper());
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            &args[args.len() - 3..],
            [
                "--",
                "fixture.invalid",
                r#"sh -c 'PATH="$HOME/.local/bin:$PATH"; p=$(command -v ddg-agents-host 2>/dev/null) || p="$HOME/.local/bin/ddg-agents-host"; [ -x "$p" ] || { echo "DDG_HOST_NOT_INSTALLED" >&2; exit 127; }; exec "$p" plugin-admin inspect-readonly --expected-host-id host_01-a'"#
            ]
        );
        assert_eq!(
            windows_platform("DDG_WINDOWS_ARCH:AMD64\r\n"),
            Some("windows-x86_64")
        );
        assert_eq!(
            windows_platform("DDG_WINDOWS_ARCH:ARM64\n"),
            Some("windows-aarch64")
        );
        assert_eq!(
            windows_platform("DDG_WINDOWS_ARCH:%PROCESSOR_ARCHITECTURE%\n"),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ut07_missing_helper_requires_an_exact_marker_line() {
        use std::process::Stdio;

        for (diagnostic, missing) in [
            ("warning\nDDG_HOST_NOT_INSTALLED\n", true),
            ("warning: DDG_HOST_NOT_INSTALLED\n", false),
        ] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", r#"printf '%s' "$1" >&2; exit 127"#, "sh", diagnostic])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let error = run(cmd, &[], &[], true).await.unwrap_err();
            if missing {
                let AdminError::Dial(error) = error else {
                    panic!("expected a dial error, got {error:?}");
                };
                assert_eq!(error.kind, DialErrorKind::HostNotInstalled);
                assert_eq!(
                    error.message,
                    "ddg-agents-host is not installed on the remote host"
                );
            } else {
                assert!(matches!(error, AdminError::CommitUncertain), "{error:?}");
            }
        }
    }
}
