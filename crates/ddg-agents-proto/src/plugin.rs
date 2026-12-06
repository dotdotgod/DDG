//! Custom backend plugin extension contracts (`ext.<plugin_name>.*`) for `ddg-host`.

use crate::host::{Catalog, RoomId, TabId};
use crate::terminal::AgentState;
use schemars::JsonSchema;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;

pub const FEATURE_PLUGINS_V1: &str = "plugins_v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginCapability {
    HostRead,
    HostWrite,
    PtyObserve,
    PtyControl,
    UiBadge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginEventTopic {
    Room,
    Tab,
    AgentStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginActionScope {
    Host,
    Room,
    Tab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginTuiMode {
    Overlay,
    Tab,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PluginActionSpec {
    Rpc {
        id: String,
        label: String,
        scope: PluginActionScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_shortcut: Option<String>,
        method: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_default_params"
        )]
        #[schemars(with = "Option<Value>")]
        default_params: Option<Value>,
    },
    Tui {
        id: String,
        label: String,
        scope: PluginActionScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_shortcut: Option<String>,
        argv: Vec<String>,
        mode: PluginTuiMode,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    #[schemars(range(min = 2, max = 2))]
    pub protocol_version: u32,
    pub command: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// v2 method names; detailed schemas are supplied in plugin.hello.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriptions: Vec<PluginEventTopic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PluginActionSpec>,
}

pub const UNSUPPORTED_PLUGIN_PROTOCOL: &str = "unsupported_plugin_protocol";

pub fn require_plugin_protocol(version: u32) -> Result<(), String> {
    match version {
        2 => Ok(()),
        1 => Err(format!("{UNSUPPORTED_PLUGIN_PROTOCOL}: plugin protocol_version 1 is no longer supported; update manifest to protocol_version = 2 and re-approve")),
        _ => Err(format!("{UNSUPPORTED_PLUGIN_PROTOCOL}: expected plugin protocol_version 2")),
    }
}

/// Unsupported manifests retain their declared name for manual discovery only.
#[derive(Debug)]
pub enum ManifestDiscovery {
    Supported(PluginManifest),
    Unsupported { name: Option<String>, error: String },
}

fn default_timeout_ms() -> u64 {
    10_000
}

impl PluginManifest {
    /// Parse the exact manifest bytes chosen for hashing/approval. Supply both
    /// files when both are present; unreadable files must not be treated as absent.
    pub fn parse(toml: Option<&[u8]>, json: Option<&[u8]>) -> Result<Option<Self>, String> {
        match Self::discover(toml, json)? {
            None => Ok(None),
            Some(ManifestDiscovery::Supported(manifest)) => Ok(Some(manifest)),
            Some(ManifestDiscovery::Unsupported { error, .. }) => Err(error),
        }
    }

    pub fn discover(toml: Option<&[u8]>, json: Option<&[u8]>) -> Result<Option<ManifestDiscovery>, String> {
        #[derive(Deserialize)]
        struct Header {
            name: Option<String>,
            #[serde(default = "legacy_protocol")]
            protocol_version: u32,
        }
        fn legacy_protocol() -> u32 { 1 }
        fn unsupported(header: Header) -> Option<ManifestDiscovery> {
            require_plugin_protocol(header.protocol_version).err().map(|error| {
                ManifestDiscovery::Unsupported { name: header.name, error }
            })
        }
        let manifest: Self = match (toml, json) {
            (Some(_), Some(_)) => return Err("ambiguous_manifest".into()),
            (None, None) => return Ok(None),
            (Some(bytes), None) => {
                let text =
                    std::str::from_utf8(bytes).map_err(|e| format!("invalid plugin.toml: {e}"))?;
                let invalid = |e| format!("invalid plugin.toml: {e}");
                if let Some(legacy) = unsupported(toml::from_str(text).map_err(invalid)?) {
                    return Ok(Some(legacy));
                }
                toml::from_str(text).map_err(invalid)?
            }
            (None, Some(bytes)) => {
                let invalid = |e| format!("invalid plugin.json: {e}");
                if let Some(legacy) = unsupported(serde_json::from_slice(bytes).map_err(invalid)?) {
                    return Ok(Some(legacy));
                }
                serde_json::from_slice(bytes).map_err(invalid)?
            }
        };
        manifest.validate()?;
        Ok(Some(ManifestDiscovery::Supported(manifest)))
    }

    pub fn validate(&self) -> Result<(), String> {
        require_plugin_protocol(self.protocol_version)?;
        self.validate_stored()
    }

    /// Structural validation for persisted approvals, not execution eligibility.
    pub fn validate_stored(&self) -> Result<(), String> {
        if !is_valid_plugin_name(&self.name) {
            return Err(format!(
                "invalid plugin name {:?}: must match ^[a-z][a-z0-9_-]{{0,31}}$",
                self.name
            ));
        }
        if self.command.is_empty() || self.command[0].trim().is_empty() {
            return Err("plugin command must not be empty".into());
        }
        if self.timeout_ms == 0 || self.timeout_ms > 120_000 {
            return Err(format!(
                "plugin timeout_ms {} out of range (1..=120000)",
                self.timeout_ms
            ));
        }
        if self.protocol_version != 1 {
            require_plugin_protocol(self.protocol_version)?;
        }
        if self.protocol_version == 1
            && !(self.methods.is_empty()
                && self.subscriptions.is_empty()
                && self.actions.is_empty())
        {
            return Err(
                "manifest methods, subscriptions and actions require protocol_version 2".into(),
            );
        }
        if !self.subscriptions.is_empty()
            && !self.capabilities.contains(&PluginCapability::HostRead)
        {
            return Err("plugin subscriptions require host_read".into());
        }
        let mut methods = HashSet::new();
        for method in &self.methods {
            if !is_valid_ext_method(&self.name, method) || !methods.insert(method.as_str()) {
                return Err(format!("invalid or duplicate plugin method {method:?}"));
            }
        }
        let mut action_ids = HashSet::new();
        for action in &self.actions {
            let (id, label) = match action {
                PluginActionSpec::Rpc { id, label, method, .. } => {
                    if !methods.contains(method.as_str()) {
                        return Err(format!(
                            "plugin action {id:?} references undeclared method {method:?}"
                        ));
                    }
                    (id, label)
                }
                PluginActionSpec::Tui { id, label, argv, .. } => {
                    if argv.first().is_none_or(|arg| arg.trim().is_empty()) {
                        return Err(format!("plugin action {id:?} argv must not be empty"));
                    }
                    (id, label)
                }
            };
            if !is_valid_plugin_name(id) {
                return Err(format!("invalid plugin action id {id:?}"));
            }
            if label.trim().is_empty() {
                return Err(format!("plugin action {id:?} label must not be blank"));
            }
            if !action_ids.insert(id) {
                return Err(format!("duplicate plugin action id {id:?}"));
            }
        }
        Ok(())
    }

    /// Apply to already-parsed release and manual snapshot manifests, not to
    /// mutable links. Bare PATH interpreters remain outside the package digest.
    pub fn validate_package_entrypoints(&self) -> Result<(), String> {
        for entry in self
            .command
            .first()
            .into_iter()
            .chain(self.actions.iter().filter_map(|action| match action {
                PluginActionSpec::Tui { argv, .. } => argv.first(),
                PluginActionSpec::Rpc { .. } => None,
            }))
        {
            // Apply Windows and Unix rules on every platform (SSH approval can cross OSes).
            if entry.starts_with(['/', '\\'])
                || entry.as_bytes().get(1) == Some(&b':')
                || entry.split(['/', '\\']).any(|component| component == "..")
            {
                return Err(format!(
                    "plugin package entry point must not escape package root: {entry:?}"
                ));
            }
        }
        Ok(())
    }
}

// Struct deserialization detects duplicate named fields; untyped JSON params
// also need this check or serde_json::Value silently keeps the last value.
fn deserialize_default_params<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    StrictValue::deserialize(deserializer).map(|params| Some(params.0))
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictValueVisitor).map(Self)
    }
}

struct StrictValueVisitor;

impl<'de> Visitor<'de> for StrictValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value with unique object keys")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("default_params number must be finite"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(StrictValue(value)) = seq.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = serde_json::Map::new();
        while let Some((key, StrictValue(value))) = map.next_entry::<String, StrictValue>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom(format_args!(
                    "duplicate default_params key {key:?}"
                )));
            }
            values.insert(key, value);
        }
        Ok(Value::Object(values))
    }
}

pub fn is_valid_plugin_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn is_valid_ext_method(plugin_name: &str, method: &str) -> bool {
    if !is_valid_plugin_name(plugin_name) {
        return false;
    }
    let Some(rest) = method
        .strip_prefix("ext.")
        .and_then(|s| s.strip_prefix(plugin_name))
        .and_then(|s| s.strip_prefix('.'))
    else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginMethodSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_schema: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginHelloParams {
    #[schemars(range(min = 2, max = 2))]
    pub protocol_version: u32,
    pub plugin: String,
    pub capabilities: Vec<PluginCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_gen: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribed_topics: Vec<PluginEventTopic>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PluginHelloResult {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub methods: Vec<PluginMethodSpec>,
    #[serde(default)]
    pub events: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginTabOrigin {
    ActionTui {
        plugin_name: String,
        source_digest: String,
        action_id: String,
        mode: PluginTuiMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_room_id: Option<RoomId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope_tab_id: Option<TabId>,
    },
    ReverseRpc {
        plugin_name: String,
        source_digest: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginRoomChange {
    Created,
    Renamed,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginTabChange {
    Created,
    Renamed,
    Moved,
    Restarted,
    Closed,
    Hidden,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginResyncReason {
    Initial,
    Overflow,
}

/// Params of the v2-only stdio `plugin.event` notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginEvent {
    RoomChanged {
        instance_gen: u64,
        event_seq: u64,
        host_id: String,
        room_id: RoomId,
        kind: PluginRoomChange,
    },
    TabChanged {
        instance_gen: u64,
        event_seq: u64,
        host_id: String,
        room_id: RoomId,
        tab_id: TabId,
        run_generation: u64,
        kind: PluginTabChange,
    },
    AgentStatusChanged {
        instance_gen: u64,
        event_seq: u64,
        host_id: String,
        room_id: RoomId,
        tab_id: TabId,
        run_generation: u64,
        state: Option<AgentState>,
        activity_seq: u64,
        seen_seq: u64,
    },
    StateResyncRequired {
        instance_gen: u64,
        event_seq: u64,
        reason: PluginResyncReason,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginActivity {
    pub tab_id: TabId,
    pub room_id: RoomId,
    pub run_generation: u64,
    pub state: Option<AgentState>,
    pub activity_seq: u64,
    pub seen_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginVisibleStateGetParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginVisibleStateGetResult {
    pub instance_gen: u64,
    pub event_seq: u64,
    pub catalog: Catalog,
    pub activities: Vec<PluginActivity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginBadge {
    pub plugin_name: String,
    pub key: String,
    pub room_id: RoomId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
    pub icon: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Badge writes derive the owner from the authenticated plugin, not the request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginBadgeSetParams {
    pub key: String,
    pub room_id: RoomId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
    pub icon: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginBadgeClearParams {
    pub key: String,
    pub room_id: RoomId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginStatus {
    Running,
    Unapproved,
    Failed,
    Stopped,
    Revoked,
    IntegrityError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginSource {
    /// A discovered manual placement, not a trusted snapshot.
    Manual {
        dir: String,
    },
    LocalLink {
        canonical_dir: String,
    },
    ManualSnapshot {
        package_tree_sha256: String,
    },
    Release {
        repo: String,
        release_id: u64,
        tag: String,
        asset_name: String,
        asset_sha256: String,
        package_tree_sha256: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub source: PluginSource,
    pub status: PluginStatus,
    pub capabilities: Vec<PluginCapability>,
    pub methods: Vec<String>,
    pub actions: Vec<PluginActionSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// CAS compares only the named installation, including previously deleted names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExpectedOldState {
    Absent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_tombstone_revision: Option<u64>,
    },
    Present {
        entry_revision: u64,
    },
}

/// Contracts for the physically separate host-admin socket, not host.sock.
pub mod admin {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct ReleaseMeta {
        pub repo: String,
        pub release_id: u64,
        pub tag: String,
        pub plugin_name: String,
        pub version: String,
    }

    /// A bounded binary body follows the JSON header; it is not JSON/base64.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct ReleaseInstallParams {
        pub expected_host_id: String,
        pub expected_release_meta: ReleaseMeta,
        pub asset_name: String,
        pub expected_asset_sha256: String,
        pub expected_tree_sha256: String,
        pub expected_old_state: ExpectedOldState,
        #[schemars(range(min = 1, max = 67108864))]
        pub asset_size: u64,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct NameParams {
        pub name: String,
    }

    pub type TrustPrepareParams = NameParams;
    pub type UnlinkParams = NameParams;
    pub type ReloadParams = NameParams;
    pub type RevokeParams = NameParams;
    pub type UninstallParams = NameParams;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct TrustPrepareResult {
        pub stage_id: String,
        pub package_tree_sha256: String,
        pub manifest: PluginManifest,
        pub old_state: ExpectedOldState,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct TrustCommitParams {
        pub stage_id: String,
        pub expected_tree_sha256: String,
        pub expected_old_state: ExpectedOldState,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct LinkPrepareParams {
        pub dir: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct LinkPrepareResult {
        pub canonical_dir: String,
        pub manifest_sha256: String,
        pub manifest: PluginManifest,
        pub old_state: ExpectedOldState,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct LinkCommitParams {
        pub canonical_dir: String,
        pub expected_manifest_sha256: String,
        pub expected_old_state: ExpectedOldState,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct StageAbortParams {
        pub stage_id: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct InspectReadonlyResult {
        pub host_id: String,
        pub old_state: ExpectedOldState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub plugin: Option<PluginInfo>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    pub struct AckResult {
        pub ok: bool,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Legacy fixture: omitted and explicit v1 are both unsupported.
    const V1: &str = r#"
name = "demo"
version = "0.1.0"
command = ["python3", "./demo_plugin.py"]
capabilities = ["host_read", "pty_observe"]
"#;
    const V2: &str = r#"
name = "demo"
version = "0.2.0"
protocol_version = 2
command = ["./demo"]
capabilities = ["host_read", "ui_badge"]
subscriptions = ["room", "tab", "agent_status"]
methods = ["ext.demo.echo"]

[[actions]]
kind = "rpc"
id = "echo"
label = "Echo"
scope = "host"
method = "ext.demo.echo"
default_params = { greeting = ["hello", { count = 1 }] }

[[actions]]
kind = "tui"
id = "view"
label = "Review"
scope = "tab"
argv = ["./demo", "tui"]
mode = "overlay"
"#;

    #[test]
    fn ut01_manifest_versions_and_formats() {
        for toml in [V1.to_owned(), format!("{V1}protocol_version = 1\n")] {
            assert!(PluginManifest::parse(Some(toml.as_bytes()), None)
                .unwrap_err().starts_with("unsupported_plugin_protocol:"));
        }
        for json in [
            r#"{"name":"demo","version":"1","command":["./demo"]}"#,
            r#"{"name":"demo","version":"1","command":["./demo"],"protocol_version":1}"#,
        ] {
            assert!(PluginManifest::parse(None, Some(json.as_bytes()))
                .unwrap_err().starts_with("unsupported_plugin_protocol:"));
        }
        let v2 = PluginManifest::parse(Some(V2.as_bytes()), None)
            .unwrap()
            .unwrap();
        assert_eq!(v2.protocol_version, 2);
        assert_eq!(
            v2.subscriptions,
            [
                PluginEventTopic::Room,
                PluginEventTopic::Tab,
                PluginEventTopic::AgentStatus
            ]
        );
        assert_eq!(v2.actions.len(), 2);
        assert_eq!(
            serde_json::to_value(&v2.actions[0]).unwrap()["default_params"],
            serde_json::json!({"greeting": ["hello", {"count": 1}]})
        );
        v2.validate_package_entrypoints().unwrap();
        let json_v2 = serde_json::to_vec(&v2).unwrap();
        assert_eq!(
            PluginManifest::parse(None, Some(&json_v2)).unwrap(),
            Some(v2)
        );
        assert_eq!(PluginManifest::parse(None, None).unwrap(), None);
        assert_eq!(
            PluginManifest::parse(Some(V1.as_bytes()), Some(b"invalid")).unwrap_err(),
            "ambiguous_manifest"
        );
    }

    #[test]
    fn ut01_rejects_invalid_manifest_syntax_version_and_capability() {
        for bad in [
            format!("{V1}name = \"demo\"\n"),
            format!("{V1}protocol_version = 0\n"),
            format!("{V1}protocol_version = 3\n"),
            V2.replace("\"host_read\", ", ""),
            V2.replace("protocol_version = 2", "protocol_version = 1"),
            V2.replace("count = 1", "count = 1, count = 2"),
        ] {
            assert!(
                PluginManifest::parse(Some(bad.as_bytes()), None).is_err(),
                "{bad}"
            );
        }
        for bad in [
            r#"{"name":"demo","name":"other","version":"1","command":["./demo"]}"#,
            r#"{"name":"demo","version":"2","protocol_version":2,"command":["./demo"],"methods":["ext.demo.echo"],"actions":[{"kind":"rpc","id":"echo","label":"Echo","scope":"host","method":"ext.demo.echo","default_params":{"items":[{"count":1,"count":2}]}}]}"#,
        ] {
            assert!(
                PluginManifest::parse(None, Some(bad.as_bytes())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn ut01_rejects_invalid_action_ids_and_blank_labels_for_both_kinds() {
        for id in ["echo", "view"] {
            for bad_id in ["", "Bad", "bad.id"] {
                let invalid = V2.replace(&format!("id = {id:?}"), &format!("id = {bad_id:?}"));
                let err = PluginManifest::parse(Some(invalid.as_bytes()), None).unwrap_err();
                assert!(err.contains("invalid plugin action id"), "{err}");
            }
        }
        for label in ["Echo", "Review"] {
            for blank in ["", " \t "] {
                let blank = serde_json::to_string(blank).unwrap();
                let invalid = V2.replace(&format!("label = {label:?}"), &format!("label = {blank}"));
                let err = PluginManifest::parse(Some(invalid.as_bytes()), None).unwrap_err();
                assert!(err.contains("label must not be blank"), "{err}");
            }
        }
    }

    #[test]
    fn ut01_package_paths_are_checked_on_both_entrypoints() {
        for path in [
            "/bin/demo",
            r"\bin\demo",
            r"C:\demo.exe",
            "C:demo.exe",
            "../demo",
            r"app\..\demo",
            "app/../demo",
        ] {
            let argv0 = serde_json::to_string(path).unwrap();
            for entry in ["command = [\"./demo\"]", "argv = [\"./demo\", \"tui\"]"] {
                let bad = V2.replace(entry, &entry.replacen("\"./demo\"", &argv0, 1));
                let manifest = PluginManifest::parse(Some(bad.as_bytes()), None)
                    .unwrap()
                    .unwrap();
                assert!(
                    manifest.validate_package_entrypoints().is_err(),
                    "{entry}: {path}"
                );
            }
        }
    }

    #[test]
    fn plugin_hello_round_trips_v2_fields() {
        let v2 = r#"{"protocol_version":2,"plugin":"demo","capabilities":["host_read"],"instance_gen":7,"subscribed_topics":["tab"]}"#;
        let hello: PluginHelloParams = serde_json::from_str(v2).unwrap();
        assert_eq!(hello.instance_gen, Some(7));
        assert_eq!(hello.subscribed_topics, [PluginEventTopic::Tab]);
        assert_eq!(serde_json::to_string(&hello).unwrap(), v2);
    }

    #[test]
    fn enforces_plugin_name_and_ext_namespace() {
        assert!(is_valid_plugin_name("git"));
        assert!(is_valid_plugin_name("bot_runner-2"));
        assert!(!is_valid_plugin_name(""));
        assert!(!is_valid_plugin_name("Git"));
        assert!(!is_valid_plugin_name("1git"));
        assert!(!is_valid_plugin_name("a.b"));

        assert!(is_valid_ext_method("git", "ext.git.status"));
        assert!(is_valid_ext_method("git", "ext.git.diff.file"));
        assert!(!is_valid_ext_method("git", "host.tab_close"));
        assert!(!is_valid_ext_method("git", "pty.kill"));
        assert!(!is_valid_ext_method("git", "ext.other.status"));
        assert!(!is_valid_ext_method("git", "ext.git."));
    }
}
