use crate::resume_adapters::full_uuid;
use serde::Deserialize;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Event {
    #[serde(alias = "conversationId")]
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "workspacePaths")]
    workspaces: Option<Vec<String>>,
    #[serde(alias = "hookEventName", alias = "event")]
    hook_event_name: Option<String>,
    source: Option<String>,
    mode: Option<String>,
    interactive: Option<bool>,
    #[serde(alias = "agentId", alias = "subagent_id")]
    agent_id: Option<String>,
    #[serde(alias = "isSubagent")]
    is_subagent: Option<bool>,
    #[serde(alias = "isSdk")]
    sdk: Option<bool>,
    #[serde(alias = "isPrint")]
    print: Option<bool>,
    #[serde(alias = "isNonInteractive")]
    non_interactive: Option<bool>,
}

pub(crate) fn run_helper(provider: &str) {
    if ["DDG_SESSION_TOKEN", "DDG_HOST_SOCK"]
        .iter()
        .any(|key| std::env::var_os(key).is_none_or(|s| s.is_empty()))
    {
        return;
    }
    let bin = match provider {
        "antigravity" => "agy",
        "codex" => "codex",
        "claude-code" => "claude",
        _ => return,
    };
    // Hook stdin is a pipe in both interactive and print mode. Require the
    // provider to be the foreground job leader and an ancestor of this hook.
    if !foreground(bin) || std::env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|s| s != "cli") {
        return;
    }
    let mut input = Vec::new();
    if io::stdin().take(65_537).read_to_end(&mut input).is_err() || input.len() > 65_536 {
        return;
    }
    let Some(args) = bind_args(provider, &input) else {
        return;
    };
    let Ok(host) = std::env::current_exe() else {
        return;
    };
    let Ok(mut child) = Command::new(host)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn bind_args(provider: &str, input: &[u8]) -> Option<Vec<String>> {
    let event: Event = serde_json::from_slice(input).ok()?;
    if event.agent_id.is_some()
        || event.is_subagent == Some(true)
        || event.sdk == Some(true)
        || event.print == Some(true)
        || event.non_interactive == Some(true)
        || event.interactive == Some(false)
        || event
            .mode
            .as_deref()
            .is_some_and(|m| !matches!(m, "interactive" | "tui"))
    {
        return None;
    }
    if provider == "antigravity" {
        // This helper is registered only for SessionStart. The published agy
        // common fields do not require an event name or a source.
        if event
            .hook_event_name
            .as_deref()
            .is_some_and(|n| n != "SessionStart")
            || event
                .source
                .as_deref()
                .is_some_and(|s| !matches!(s, "startup" | "resume" | "clear"))
        {
            return None;
        }
    } else if event.hook_event_name.as_deref() != Some("SessionStart")
        || !matches!(
            event.source.as_deref(),
            Some("startup" | "resume" | "clear")
        )
    {
        return None;
    }
    let id = event.session_id.filter(|id| full_uuid(id))?;
    let cwd = event
        .cwd
        .as_deref()
        .or_else(|| match event.workspaces.as_deref() {
            Some([path]) if provider == "antigravity" => Some(path.as_str()),
            _ => None,
        })?;
    let cwd = canonical_cwd(cwd)?;
    if let Some(paths) = event.workspaces
        && !paths
            .iter()
            .any(|path| canonical_cwd(path).as_ref() == Some(&cwd))
    {
        return None;
    }
    let mut nonce = [0u8; 16];
    ddg_agents_proto::id::fill_csprng(&mut nonce).ok()?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    Some(
        [
            "session",
            "bind-agent",
            "--provider",
            provider,
            "--conversation-id",
            &id,
            "--cwd",
            &cwd,
            "--launch-mode",
            "interactive_shell",
            "--invocation-nonce",
            &nonce,
        ]
        .map(str::to_owned)
        .into(),
    )
}

fn canonical_cwd(value: &str) -> Option<String> {
    let path = Path::new(value);
    if !path.is_absolute() || value.len() > 4096 || value.chars().any(char::is_control) {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let canonical = path.to_str()?;
    (path.is_dir() && canonical.len() <= 4096 && !canonical.chars().any(char::is_control))
        .then(|| canonical.to_owned())
}

fn foreground(bin: &str) -> bool {
    let Ok(tty) = OpenOptions::new().read(true).open("/dev/tty") else {
        return false;
    };
    let pgid = unsafe { libc::getpgrp() };
    if pgid <= 1 || unsafe { libc::tcgetpgrp(tty.as_raw_fd()) } != pgid {
        return false;
    }
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..8 {
        if pid <= 1 {
            return false;
        }
        let Ok(out) = Command::new("/bin/ps")
            .args([
                "-ww",
                "-p",
                &pid.to_string(),
                "-o",
                "ppid=",
                "-o",
                "command=",
            ])
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() || out.stdout.len() > 8192 {
            return false;
        }
        let Ok(line) = std::str::from_utf8(&out.stdout) else {
            return false;
        };
        let Some((parent, command)) = line.trim().split_once(char::is_whitespace) else {
            return false;
        };
        if pid == pgid {
            return interactive_argv(bin, command.trim());
        }
        // A provider below a different foreground provider is not the main job.
        if ["agy", "claude", "codex", "pi"].iter().any(|p| {
            command
                .split_whitespace()
                .take(2)
                .any(|word| basename(word) == *p)
        }) {
            return false;
        }
        let Ok(parent) = parent.parse() else {
            return false;
        };
        pid = parent;
    }
    false
}

fn basename(text: &str) -> &str {
    text.rsplit('/').next().unwrap_or(text)
}

fn interactive_argv(bin: &str, command: &str) -> bool {
    // ps exposes flattened argv: do not try to parse general user option values.
    // Accept only plain invocations and exact built-in resume selectors.
    if command.contains(['\n', '\r', '\t']) {
        return false;
    }
    let mut words = command.split_ascii_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let mut actual = basename(first);
    if actual == "node" {
        actual = basename(words.next().unwrap_or(""));
    }
    if actual != bin {
        return false;
    }
    match (words.next(), words.next(), words.next()) {
        (None, None, None) => true,
        (Some(flag), Some(id), None) => {
            full_uuid(id)
                && matches!(
                    (bin, flag),
                    ("agy", "--conversation") | ("claude", "--resume") | ("codex", "resume")
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
