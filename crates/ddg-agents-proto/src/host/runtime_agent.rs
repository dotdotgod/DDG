use super::TabActivity;
use crate::process_name::strip_update_backup_suffix;

/// Recognize an agent from current foreground telemetry, not from a launch
/// profile or self-reported status. This is not authentication.
/// The caller must check that the tab is running and not a plugin tab.
pub fn runtime_agent(
    tab_id: &str,
    run_generation: u64,
    activity: Option<&TabActivity>,
) -> Option<&'static str> {
    let activity = activity.filter(|a| a.tab_id == tab_id && a.run_generation == run_generation)?;
    let fg = activity.foreground.as_ref().filter(|fg| fg.pid != 0)?;
    let comm = process_basename(&fg.comm)?.to_ascii_lowercase();
    if matches!(
        comm.as_str(),
        "node"
            | "nodejs"
            | "bun"
            | "bunx"
            | "deno"
            | "python"
            | "python3"
            | "npx"
            | "pnpm"
            | "yarn"
            | "uv"
            | "uvx"
            | "ruby"
            | "bundle"
            | "perl"
            | "tsx"
            | "env"
            | "sudo"
            | "nice"
            | "time"
            | "watch"
            | "nodemon"
    ) {
        let script = process_basename(fg.script_hint.as_deref()?)?.to_ascii_lowercase();
        let name = match script.rsplit_once('.') {
            Some((stem, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "py" | "rb")) => stem,
            _ => &script,
        };
        agent_key(name)
    } else {
        agent_key(&comm)
    }
}

fn process_basename(raw: &str) -> Option<&str> {
    if raw.starts_with('-')
        || raw.contains(['=', '@'])
        || raw.contains("://")
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let basename = raw.rsplit(['/', '\\']).next()?;
    let name = strip_update_backup_suffix(basename);
    Some(match name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => stem,
        _ => name,
    })
}

fn agent_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "pi" | "pi-coding-agent" => "pi",
        "claude" | "claude-code" => "claude",
        "codex" => "codex",
        "aider" => "aider",
        "agy" | "antigravity" => "antigravity",
        "copilot" | "github-copilot" => "copilot",
        "cursor" | "cursor-agent" => "cursor",
        "gemini" => "gemini",
        "grok-build" => "grok",
        "kimi" | "kimi-code" | "kimicodecli" => "kimi",
        "kiro-cli" => "kiro",
        "omp" | "oh-my-pi" => "omp",
        "opencode" => "opencode",
        "qodercli" => "qoder",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ForegroundHint;

    #[test]
    fn runtime_agent_requires_current_recognized_foreground() {
        let mut activity: TabActivity = serde_json::from_value(serde_json::json!({
            "tab_id": "session", "run_generation": 2, "activity_seq": 3, "seen_seq": 1,
            "agent_status": { "state": "working", "app": "pi", "records": [], "status_ms": 0 }
        }))
        .unwrap();
        assert_eq!(runtime_agent("session", 2, Some(&activity)), None);
        for (comm, script, expected) in [
            ("node.1795852973143.old", Some("Pi.mjs"), Some("pi")),
            ("node", Some("/bin/pi-coding-agent"), Some("pi")),
            ("node", Some("--require=/bin/pi"), None),
            ("node", Some("https://example.com/pi"), None),
            ("node", Some("/bad path/pi"), None),
            ("/bin/claude-code.EXE", None, Some("claude")),
            ("codex", None, Some("codex")),
            ("zsh", Some("pi"), None),
            ("bash", None, None),
            ("sleep", Some("pi"), None),
            ("node", None, None),
        ] {
            activity.foreground = Some(ForegroundHint {
                pid: 42,
                comm: comm.into(),
                script_hint: script.map(Into::into),
            });
            assert_eq!(runtime_agent("session", 2, Some(&activity)), expected);
            assert_eq!(runtime_agent("different", 2, Some(&activity)), None);
            assert_eq!(runtime_agent("session", 1, Some(&activity)), None);
            activity.foreground.as_mut().unwrap().pid = 0;
            assert_eq!(runtime_agent("session", 2, Some(&activity)), None);
        }
    }
}
