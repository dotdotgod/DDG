use super::{
    Hooks,
    files::{Location, Snapshot, invalid},
};
use crate::resume_adapters::executable;
use serde::{
    Deserialize, Deserializer,
    de::{self, Visitor},
};
use serde_json::{Map, Value, json};
use std::{
    fmt,
    io::{self, Read},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const NAME: &str = "ddg-agent-resume";
const JSON_PROVIDERS: &[&str] = &["antigravity", "claude-code", "codex"];
const HELPER_NAME: &str = "ddg-resume-hook.sh";

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|s| path.is_absolute() && !s.chars().any(char::is_control))
        .ok_or_else(invalid)
}

fn inspect(path: &Path) -> io::Result<Option<Snapshot>> {
    match Location::new(path, false) {
        Ok(location) => location.snapshot(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn inspect_plugin(path: &Path) -> io::Result<Option<Snapshot>> {
    let location = match Location::new(path, false) {
        Ok(location) => location,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    // The TUI resolves the directory as a package; a foreign manifest or entry
    // point can change what gets loaded. Only the managed entry and its inert backups belong here.
    for entry in std::fs::read_dir(path.parent().ok_or_else(invalid)?)? {
        let name = entry?.file_name();
        if name != "tui.ts"
            && !name.to_str().is_some_and(|name| {
                name.strip_prefix("tui.ts.ddg-resume.")
                    .and_then(|s| s.strip_suffix(".bak"))
                    .is_some_and(|s| {
                        matches!(s.len(), 24 | 32) && s.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            })
        {
            return Err(invalid());
        }
    }
    location.snapshot()
}

impl Hooks {
    fn snapshot(&self, id: &str, path: &Path) -> io::Result<Option<Snapshot>> {
        if id == "opencode" {
            inspect_plugin(path)
        } else {
            inspect(path)
        }
    }

    fn path(&self, id: &str) -> io::Result<PathBuf> {
        let a = self.account.as_ref().ok_or_else(invalid)?;
        match id {
            "pi" => Ok(a.pi.join("extensions/ddg-agent-resume.ts")),
            "opencode" => Ok(a.opencode.join("plugins/ddg-agent-resume/tui.ts")),
            "antigravity" => Ok(a.home.join(".gemini/config/hooks.json")),
            "claude-code" => Ok(a.claude.join("settings.json")),
            "codex" => Ok(a.codex.join("hooks.json")),
            _ => Err(invalid()),
        }
    }

    fn helper_bytes(&self) -> io::Result<Vec<u8>> {
        let host = path_text(self.host.as_deref().ok_or_else(invalid)?)?;
        Ok(format!("#!/bin/sh\n# ddg-agent-resume v1\n[ \"$#\" = 1 ] && [ -n \"${{DDG_SESSION_TOKEN:-}}\" ] && [ -n \"${{DDG_HOST_SOCK:-}}\" ] || exit 0\nexec {} __resume-hook \"$1\" >/dev/null 2>&1\n", quote(host)).into_bytes())
    }

    fn standalone_template(id: &str) -> Option<&'static str> {
        match id {
            "pi" => Some(include_str!("pi-extension.ts")),
            "opencode" => Some(include_str!("opencode-tui.ts")),
            _ => None,
        }
    }

    fn extension_bytes(&self, template: &str) -> io::Result<Vec<u8>> {
        let host = path_text(self.host.as_deref().ok_or_else(invalid)?)?;
        Ok(template
            .replace("__DDG_HOST_PATH__", &json!(host).to_string())
            .into_bytes())
    }

    fn entry(&self, id: &str) -> io::Result<Value> {
        let command = format!("{} {id}", quote(path_text(&self.helper)?));
        let handler = json!({"type":"command", "command":command, "timeout":5});
        Ok(if id == "antigravity" {
            json!({"SessionStart":[handler]})
        } else {
            json!({"matcher":"startup|resume|clear", "hooks":[handler]})
        })
    }

    pub(super) fn installed(&self, id: &str) -> Result<bool, ()> {
        (|| -> io::Result<bool> {
            if !self.owned(id)? {
                return Ok(false);
            }
            if Self::standalone_template(id).is_some() {
                return Ok(true);
            }
            self.helper_snapshot()?.ok_or_else(invalid)?;
            Ok(true)
        })()
        .map_err(|_| ())
    }

    pub(super) fn owned(&self, id: &str) -> io::Result<bool> {
        let Some(old) = self.snapshot(id, &self.path(id)?)? else {
            return Ok(false);
        };
        if let Some(template) = Self::standalone_template(id) {
            if old.bytes() != self.extension_bytes(template)? || old.mode() != 0o600 {
                return Err(invalid());
            }
            return Ok(true);
        }
        let mut config = decode(old.bytes())?;
        let entry = self.entry(id)?;
        Ok(edit(&mut config, id, &entry, false)?)
    }

    fn helper_snapshot(&self) -> io::Result<Option<Snapshot>> {
        let old = inspect(&self.helper)?;
        if let Some(old) = &old
            && (old.mode() != 0o700 || old.bytes() != self.helper_bytes()?)
        {
            return Err(invalid());
        }
        Ok(old)
    }

    pub(super) fn change(&self, id: &str, install: bool) -> io::Result<()> {
        let path = self.path(id)?;
        let old = self.snapshot(id, &path)?;
        if let Some(template) = Self::standalone_template(id) {
            let expected = self.extension_bytes(template)?;
            return match (old.as_ref(), install) {
                (None, false) => Ok(()),
                (None, true) => {
                    Location::new(&path, true)?.commit(None, Some(&expected), 0o600, false)
                }
                (Some(old), _) if old.bytes() != expected || old.mode() != 0o600 => Err(invalid()),
                (Some(_), true) => Ok(()),
                (Some(old), false) => {
                    Location::new(&path, false)?.commit(Some(old), None, 0o600, id == "opencode")
                }
            };
        }
        let mut config = old
            .as_ref()
            .map_or_else(|| Ok(Map::new()), |s| decode(s.bytes()))?;
        let changed = edit(&mut config, id, &self.entry(id)?, install)?;
        if install && self.helper_snapshot()?.is_none() {
            Location::new(&self.helper, true)?.commit(
                None,
                Some(&self.helper_bytes()?),
                0o700,
                false,
            )?;
        }
        let commit = || -> io::Result<()> {
            if changed {
                let mut bytes = serde_json::to_vec_pretty(&config)?;
                bytes.push(b'\n');
                Location::new(&path, install)?.commit(
                    old.as_ref(),
                    Some(&bytes),
                    old.as_ref().map_or(0o600, |s| s.mode() & 0o777),
                    true,
                )?;
            }
            Ok(())
        };
        let result = commit();
        if result.is_err() {
            // A failed install may have created an otherwise unused helper.
            let _ = self.clean_helper();
        }
        result
    }

    pub(super) fn clean_helper(&self) -> io::Result<()> {
        for &id in JSON_PROVIDERS {
            let file = match inspect(&self.path(id)?) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(_) => return Ok(()),
            };
            // An edited entry or an unrelated hook may still refer to the helper.
            let Ok(config) = decode(file.bytes()) else {
                return Ok(());
            };
            if references_helper(&Value::Object(config)) {
                return Ok(());
            }
        }
        if let Some(old) = self.helper_snapshot()? {
            Location::new(&self.helper, false)?.commit(Some(&old), None, 0o700, false)?;
        }
        Ok(())
    }

    pub(super) fn version_supported(&self, id: &str, bin: &Path) -> bool {
        let Some(a) = &self.account else {
            return false;
        };
        let Some(host) = &self.host else {
            return false;
        };
        if !executable(host)
            || path_text(host).is_err()
            || path_text(&self.helper).is_err()
            || !matches!(std::env::consts::OS, "linux" | "macos")
            || !a
                .home
                .to_str()
                .is_some_and(crate::resume_store::canonical_dir)
        {
            return false;
        }
        let Ok(path) = std::env::join_paths(a.path.iter().filter(|p| p.is_absolute())) else {
            return false;
        };
        let mut cmd = Command::new(bin);
        cmd.env_clear()
            .env("HOME", &a.home)
            .env("PATH", path)
            .current_dir(&a.home)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Some(out) = version_output(cmd) else {
            return false;
        };
        compatible_version(id, &out)
    }
}

// These floors govern hook installation only, not conversation resume eligibility.
fn compatible_version(id: &str, output: &str) -> bool {
    let output = output.trim_matches(|c: char| c.is_ascii_whitespace());
    let (version, minimum) = match id {
        "pi" => (output.strip_prefix("pi ").unwrap_or(output), (1, 7, 0)),
        "antigravity" => (
            output
                .strip_prefix("agy ")
                .or_else(|| output.strip_prefix("Antigravity CLI "))
                .unwrap_or(output),
            (1, 5, 0),
        ),
        "opencode" => (output.strip_prefix("opencode ").unwrap_or(output), (2, 0, 0)),
        "codex" => (
            output.strip_prefix("codex-cli ").unwrap_or(output),
            (0, 170, 0),
        ),
        "claude-code" => (
            output.strip_suffix(" (Claude Code)").unwrap_or(output),
            (1, 0, 0),
        ),
        _ => return false,
    };
    release_triple(version).is_some_and(|version| version >= minimum)
}

fn release_triple(version: &str) -> Option<(u64, u64, u64)> {
    fn number(part: &str) -> Option<u64> {
        if (part.len() > 1 && part.starts_with('0')) || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    }
    // Only stable numeric triples are in scope. Do not silently discard SemVer suffixes.
    let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
    let triple = (
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
    );
    parts.next().is_none().then_some(triple)
}

fn version_output(mut cmd: Command) -> Option<String> {
    let mut child = cmd.spawn().ok()?;
    let out = (|| {
        let mut pipe = child.stdout.take()?;
        let fd = pipe.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut bytes = Vec::new();
        let mut eof = false;
        loop {
            if !eof {
                let mut buf = [0; 512];
                match pipe.read(&mut buf) {
                    Ok(0) => eof = true,
                    Ok(n) => bytes.extend_from_slice(&buf[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => return None,
                }
            }
            if bytes.len() > 512 || Instant::now() >= deadline {
                return None;
            }
            if eof && let Some(s) = child.try_wait().ok()? {
                return s.success().then(|| String::from_utf8(bytes).ok()).flatten();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if out.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    out
}

fn handler(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.get("type").is_none_or(Value::is_string)
            && obj.get("command").is_some_and(Value::is_string)
    })
}

fn group(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.get("matcher").is_none_or(Value::is_string)
            && obj
                .get("hooks")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(|h| h.is_object()))
    })
}

fn edit(
    config: &mut Map<String, Value>,
    id: &str,
    expected: &Value,
    add: bool,
) -> io::Result<bool> {
    if id == "antigravity" {
        for definition in config.values() {
            let obj = definition.as_object().ok_or_else(invalid)?;
            for (k, v) in obj {
                let valid = match k.as_str() {
                    "enabled" => v.is_boolean(),
                    "SessionStart" => v.as_array().is_some_and(|a| a.iter().all(handler)),
                    "PreToolUse" | "PostToolUse" | "PreInvocation" | "PostInvocation" | "Stop" => v
                        .as_array()
                        .is_some_and(|a| a.iter().all(|v| handler(v) || group(v))),
                    _ => false,
                };
                if !valid {
                    return Err(invalid());
                }
            }
        }
        return match config.get(NAME) {
            Some(value) if value != expected => Err(invalid()),
            Some(_) if !add => {
                config.remove(NAME);
                Ok(true)
            }
            None if add => {
                config.insert(NAME.into(), expected.clone());
                Ok(true)
            }
            _ => Ok(false),
        };
    }
    if !add && !config.contains_key("hooks") {
        return Ok(false);
    }
    let hooks = config
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(invalid)?;
    if !hooks
        .values()
        .all(|v| v.as_array().is_some_and(|a| a.iter().all(group)))
    {
        return Err(invalid());
    }
    if !add && !hooks.contains_key("SessionStart") {
        return Ok(false);
    }
    let session = hooks
        .entry("SessionStart")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(invalid)?;
    // Provider schemas do not permit an arbitrary marker field. The fixed helper
    // name identifies a potential conflict; full structural equality proves ownership.
    let mut owned = None;
    for (i, group) in session.iter().enumerate() {
        if group["hooks"].as_array().is_some_and(|a| {
            a.iter().any(|h| {
                h["command"]
                    .as_str()
                    .is_some_and(|c| c.contains(HELPER_NAME))
            })
        }) {
            if group != expected || owned.replace(i).is_some() {
                return Err(invalid());
            }
        }
    }
    match (owned, add) {
        (Some(i), false) => {
            session.remove(i);
            Ok(true)
        }
        (None, true) => {
            session.push(expected.clone());
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn references_helper(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains(HELPER_NAME),
        Value::Object(obj) => obj.values().any(references_helper),
        Value::Array(arr) => arr.iter().any(references_helper),
        _ => false,
    }
}

// A lossy parse of duplicate object keys could silently delete a user's config.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Unique;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON without duplicate keys")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
                let mut obj = Map::new();
                while let Some((name, Unique(value))) = map.next_entry()? {
                    if obj.insert(name, value).is_some() {
                        return Err(de::Error::custom("duplicate key"));
                    }
                }
                Ok(Unique(Value::Object(obj)))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
                let mut arr = Vec::new();
                while let Some(Unique(value)) = seq.next_element()? {
                    arr.push(value);
                }
                Ok(Unique(Value::Array(arr)))
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
        }
        d.deserialize_any(V)
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;

fn decode(bytes: &[u8]) -> io::Result<Map<String, Value>> {
    match serde_json::from_slice::<Unique>(bytes) {
        Ok(Unique(Value::Object(map))) => Ok(map),
        _ => Err(invalid()),
    }
}
