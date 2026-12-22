//! Host profile definitions, strict argument validation, and `hosts.json` persistence.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const HOSTS_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostTransport {
    CloudMesh {
        cloud_origin: String,
        organization_id: String,
        machine_id: String,
    },
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sock_path: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProfile {
    pub id: String,
    pub label: String,
    pub transport: HostTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_host_id: Option<String>,
}

impl HostProfile {
    pub fn local_default() -> Self {
        Self {
            id: "local".into(),
            label: "Local".into(),
            transport: HostTransport::Local { sock_path: None },
            expected_host_id: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty() {
            return Err("host profile id must not be empty".into());
        }
        if id.eq_ignore_ascii_case("all") {
            return Err("host profile id 'all' is reserved".into());
        }
        let id = if matches!(self.transport, HostTransport::CloudMesh { .. }) { id.strip_prefix("cloud:").unwrap_or(id) } else { id };
        if id.is_empty() || !id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
        {
            return Err("invalid host profile id".into());
        }
        if self.label.trim().is_empty() {
            return Err("host profile label must not be empty".into());
        }
        match &self.transport {
            HostTransport::CloudMesh { .. } => {
                if self.expected_host_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                    return Err("a pinned expected_host_id is required".into());
                }
            }
            HostTransport::Local { sock_path } => {
                if let Some(p) = sock_path
                    && (p.trim().is_empty() || p.contains('\0'))
                {
                    return Err("invalid local socket path".into());
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostsConfig {
    pub schema_version: u32,
    pub default_host_id: String,
    pub hosts: Vec<HostProfile>,
}

impl Default for HostsConfig {
    fn default() -> Self {
        Self {
            schema_version: HOSTS_SCHEMA_VERSION,
            default_host_id: "local".into(),
            hosts: vec![HostProfile::local_default()],
        }
    }
}

impl HostsConfig {
    #[cfg(windows)]
    pub fn default_path() -> io::Result<PathBuf> {
        Ok(ddg_agents_os::paths::config_dir()?.join("hosts.json"))
    }

    #[cfg(unix)]
    pub fn default_path() -> io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("DDG_CONFIG_DIR") {
            return Ok(PathBuf::from(dir).join("hosts.json"));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return Ok(PathBuf::from(xdg).join("ddg/hosts.json"));
        }
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            return Ok(PathBuf::from(home).join(".config/ddg/hosts.json"));
        }
        Err(io::Error::other(
            "cannot resolve DDG config directory (set HOME or DDG_CONFIG_DIR)",
        ))
    }

    pub fn load_or_default(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::default();
        };
        let Ok(mut config) = Self::from_bytes(&bytes) else {
            return Self::default();
        };
        if config.hosts.is_empty() {
            return Self::default();
        }
        // Native needs a visible initial profile; CLI uses from_bytes for strict targeting.
        if config.find(&config.default_host_id).is_none() {
            config.default_host_id = config.default_profile().id;
        }
        config
    }

    /// Project old inventories into memory only. Never reinterpret a retired ID as local.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        Self::from_bytes_with_retired(bytes).map(|(config, _)| config)
    }

    /// Keep normalized legacy IDs available for selector checks without persisting them.
    pub fn from_bytes_with_retired(bytes: &[u8]) -> io::Result<(Self, HashSet<String>)> {
        let mut value: serde_json::Value = serde_json::from_slice(bytes)?;
        let mut retired = HashSet::new();
        if let Some(hosts) = value["hosts"].as_array_mut() {
            hosts.retain(|host| {
                if matches!(host["transport"]["kind"].as_str(), Some("ssh" | "container_ssh" | "docker_exec")) {
                    if let Some(id) = host["id"].as_str() {
                        retired.insert(id.trim().to_ascii_lowercase());
                        return false;
                    }
                }
                true
            });
        }
        let mut config: Self = serde_json::from_value(value)?;
        config.validate().map_err(io::Error::other)?;
        if !retired.is_empty() {
            if retired.iter().any(|id| config.find(id).is_some()) {
                return Err(io::Error::other("ambiguous retired profile"));
            }
            if config.find("local").is_none() && !retired.contains("local") {
                config.hosts.push(HostProfile::local_default());
            }
        }
        if config.find(&config.default_host_id).is_none()
            && !retired.contains(&config.default_host_id.trim().to_ascii_lowercase())
        {
            return Err(io::Error::other("unknown hosts.json default_host_id"));
        }
        Ok((config, retired))
    }

    fn check_save(&self, path: &Path) -> io::Result<()> {
        self.validate().map_err(io::Error::other)?;
        match fs::read(path) {
            Ok(bytes) => {
                let current: Self = serde_json::from_slice(&bytes)
                    .map_err(|_| io::Error::other("legacy or unreadable hosts.json is read-only"))?;
                current.validate().map_err(io::Error::other)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    #[cfg(windows)]
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.check_save(path)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            ddg_agents_os::fs::ensure_private_dir(parent)?;
        }
        ddg_agents_os::fs::write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }

    #[cfg(unix)]
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.check_save(path)?;
        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, &bytes)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != HOSTS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported hosts.json schema_version {}",
                self.schema_version
            ));
        }
        let mut ids = HashSet::new();
        for host in &self.hosts {
            host.validate()?;
            if matches!(host.transport, HostTransport::CloudMesh { .. }) {
                return Err("Cloud mesh profiles are discovered, not stored in hosts.json".into());
            }
            if !ids.insert(host.id.trim().to_ascii_lowercase()) {
                return Err(format!("duplicate host profile id: {}", host.id.trim()));
            }
        }
        Ok(())
    }

    pub fn find(&self, id: &str) -> Option<&HostProfile> {
        self.hosts
            .iter()
            .find(|h| h.id.trim().eq_ignore_ascii_case(id.trim()))
    }

    pub fn default_profile(&self) -> HostProfile {
        self.find(&self.default_host_id)
            .or_else(|| self.hosts.first())
            .cloned()
            .unwrap_or_else(HostProfile::local_default)
    }
}

pub(crate) fn unsafe_text_char(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{061c}' | '\u{200e}' | '\u{200f}'
            | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Splits a single shell-like command line into literal arguments without
/// shell evaluation. Unquoted shell operators and control characters are rejected.
pub fn split_safe_tokens(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in raw.chars() {
        if unsafe_text_char(ch) && !(ch == '\t' && !escaped && !in_single && !in_double) {
            return Err("disallowed control character in command".into());
        }
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                '$' | '`' => {
                    return Err(format!("disallowed shell expansion character {ch:?}"));
                }
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' => {
                escaped = true;
                has_token = true;
            }
            ' ' | '\t' => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            ';' | '|' | '&' | '$' | '`' | '<' | '>' => {
                return Err(format!("disallowed shell operator {ch:?} in command"));
            }
            _ => {
                current.push(ch);
                has_token = true;
            }
        }
    }
    if in_single || in_double || escaped {
        return Err("unterminated quote or escape in command".into());
    }
    if has_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_local_label_does_not_replace_a_saved_label() {
        let mut config = HostsConfig::default();
        assert_eq!(config.hosts[0].id, "local");
        assert_eq!(config.hosts[0].label, "Local");

        let custom_label = "\u{b85c}\u{ceec}";
        config.hosts[0].label = custom_label.into();
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("hosts.json");
        config.save(&path).unwrap();
        let loaded = HostsConfig::load_or_default(&path);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(loaded, config);
    }

    #[test]
    fn rejects_reserved_invalid_and_duplicate_profile_ids() {
        for id in ["all", "ALL", " all "] {
            let profile = HostProfile {
                id: id.into(),
                ..HostProfile::local_default()
            };
            assert!(
                profile.validate().unwrap_err().contains("reserved"),
                "{id:?}"
            );
            let config = HostsConfig {
                hosts: vec![profile],
                ..HostsConfig::default()
            };
            assert!(config.validate().unwrap_err().contains("reserved"));
        }
        for id in ["", "   ", "has spaces", "has/slash"] {
            let profile = HostProfile {
                id: id.into(),
                ..HostProfile::local_default()
            };
            assert!(profile.validate().is_err(), "{id:?}");
        }
        for duplicate in ["local", " LOCAL "] {
            let mut config = HostsConfig::default();
            config.hosts.push(HostProfile {
                id: duplicate.into(),
                ..HostProfile::local_default()
            });
            assert!(config.validate().unwrap_err().contains("duplicate"));
        }
    }

    #[test]
    fn migration_keeps_local_settings_and_protects_original_bytes() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let bytes = br#"{"schema_version":1,"default_host_id":"old","hosts":[
            {"id":"old","transport":{"kind":"ssh"}},
            {"id":"local","label":"Saved","transport":{"kind":"local","sock_path":"custom"}}
        ]}"#;
        let strict = HostsConfig::from_bytes(bytes).unwrap();
        assert!(strict.find(&strict.default_host_id).is_none());
        fs::write(&path, bytes).unwrap();
        let config = HostsConfig::load_or_default(&path);
        assert_eq!(config.default_profile().label, "Saved");
        assert!(config.find("old").is_none());
        assert!(config.save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_file(path).unwrap();
    }
}
