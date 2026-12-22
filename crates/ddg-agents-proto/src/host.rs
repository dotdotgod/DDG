//! `ddg-host` catalog, room/tab/space/executor, and standard client RPC types.

use crate::id::{parse_session_id, parse_standard_room_id, validate_background_room_id};
use crate::plugin::{PluginBadge, PluginInfo, PluginTabOrigin, PluginTuiMode};
pub use crate::plugin::FEATURE_PLUGINS_V1;
use crate::room_icon::is_room_icon_sha256;
use crate::rpc::RpcError;
use crate::terminal::{self, AgentStatus, ControlMode, ForegroundHint};
pub use crate::terminal::BinProbeStatus as PresetDetectStatus;
pub use crate::terminal::FEATURE_DEFAULT_SIZE_FIT_V1;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

pub mod browser_live;
pub mod browser_tabs;
mod runtime_agent;
pub use runtime_agent::runtime_agent;
mod resume;
pub use resume::*;

pub const FEATURE_AGENT_PRESETS_V1: &str = "agent_presets_v1";
pub const FEATURE_AGENT_RESUME_V1: &str = "agent_resume_v1";
pub const FEATURE_TAB_CREATE_NAME_V1: &str = "tab_create_name_v1";
pub const FEATURE_CHILD_PLACEMENT_V1: &str = "child_placement_v1";
pub const FEATURE_TAB_SPLIT_AS_CHILD_V1: &str = "tab_split_as_child_v1";
pub const FEATURE_ROOM_DELETE_V1: &str = "room_delete_v1";
pub const FEATURE_ROOM_ICONS_V1: &str = "room_icons_v1";
pub const MAX_ROOM_ICON_BYTES: usize = 128 * 1024;
pub const MAX_ROOM_ICON_DIM: u16 = 256;
pub const MAX_ROOM_ICON_B64_BYTES: usize = MAX_ROOM_ICON_BYTES.div_ceil(3) * 4;

/// Advertise only when the connected terminal server advertises `lease_fence_v1`.
/// A missing capability means no attachment transfer.
pub const FEATURE_SESSION_ATTACHMENTS_V1: &str = "session_attachments_v1";
pub const MAX_ATTACHMENT_ITEMS: usize = 8;
pub const MAX_ATTACHMENT_FILE_BYTES: u64 = 20 << 20;
pub const MAX_ATTACHMENT_BATCH_BYTES: u64 = 64 << 20;
pub const ATTACHMENT_CHUNK_MAX_BYTES: usize = 262_144;
pub const ATTACHMENT_CHUNK_MAX_B64_BYTES: usize = ATTACHMENT_CHUNK_MAX_BYTES.div_ceil(3) * 4;
pub const MAX_ATTACHMENT_UPLOADS_PER_SESSION: usize = 1;
pub const MAX_ATTACHMENT_UPLOADS_PER_HOST: usize = 2;
pub const MAX_ATTACHMENT_GENERATION_BYTES: u64 = 256 << 20;
pub const MAX_ATTACHMENT_GENERATION_ITEMS: usize = 64;
pub const MAX_ATTACHMENT_HOST_BYTES: u64 = 1 << 30;
pub const ATTACHMENT_UPLOAD_IDLE_SECS: u64 = 60;

pub const CATALOG_SCHEMA_VERSION: u32 = 2;
pub const MAX_TABS_PER_ROOM: usize = 16;
pub const MAX_BACKGROUND_TABS: usize = 64;
pub const MAX_CATALOG_BYTES: usize = 2 << 20;
pub const MIN_SPLIT_RATIO_BP: u16 = 1500;
pub const MAX_SPLIT_RATIO_BP: u16 = 8500;
pub const DEFAULT_SPLIT_RATIO_BP: u16 = 5000;
pub const MAX_SPLIT_DEPTH: usize = 8;

pub type RoomId = String;
pub type TabId = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoomKind {
    Standard,
    Background,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoomVisibility {
    Visible,
    Hidden,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutorSpec {
    #[default]
    DefaultShell,
    Command {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TabRuntimeState {
    Running { pty_id: u32, pid: u32 },
    Exited { status: String },
    StoppedAfterReboot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabRecord {
    pub id: TabId,
    #[schemars(range(min = 1))]
    pub run_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub executor: ExecutorSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pty_id: Option<u32>,
    pub runtime: TabRuntimeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_origin: Option<PluginTabOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_scope: Option<WorktreeScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<TabResumeSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// Side by side: first on the left, second on the right.
    Horizontal,
    /// Stacked: first on top, second on the bottom.
    Vertical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneNode {
    Leaf {
        tab_id: TabId,
    },
    Split {
        axis: SplitAxis,
        /// Share of the first pane, in basis points.
        #[schemars(range(min = MIN_SPLIT_RATIO_BP, max = MAX_SPLIT_RATIO_BP))]
        ratio_bp: u16,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
}

impl PaneNode {
    pub fn leaf(tab_id: TabId) -> Self {
        Self::Leaf { tab_id }
    }

    pub fn leaf_ids(&self, out: &mut Vec<TabId>) {
        match self {
            Self::Leaf { tab_id } => out.push(tab_id.clone()),
            Self::Split { first, second, .. } => {
                first.leaf_ids(out);
                second.leaf_ids(out);
            }
        }
    }

    pub fn contains(&self, tab_id: &str) -> bool {
        match self {
            Self::Leaf { tab_id: id } => id == tab_id,
            Self::Split { first, second, .. } => first.contains(tab_id) || second.contains(tab_id),
        }
    }

    pub fn split_leaf(
        &mut self,
        anchor: &str,
        axis: SplitAxis,
        new_tab_id: TabId,
        ratio_bp: u16,
    ) -> Result<bool, String> {
        validate_split_ratio(ratio_bp)?;
        let Some((leaf, depth)) = self.find_leaf_mut(anchor, 0) else {
            return Ok(false);
        };
        if depth >= MAX_SPLIT_DEPTH {
            return Err(format!("pane depth exceeds {MAX_SPLIT_DEPTH}"));
        }
        *leaf = Self::Split {
            axis,
            ratio_bp,
            first: Box::new(Self::leaf(anchor.to_owned())),
            second: Box::new(Self::leaf(new_tab_id)),
        };
        Ok(true)
    }

    fn find_leaf_mut(&mut self, anchor: &str, depth: usize) -> Option<(&mut Self, usize)> {
        match self {
            Self::Leaf { tab_id } if tab_id == anchor => Some((self, depth)),
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => first
                .find_leaf_mut(anchor, depth + 1)
                .or_else(|| second.find_leaf_mut(anchor, depth + 1)),
        }
    }

    pub fn remove_tab(self, tab_id: &str) -> (Option<Self>, bool) {
        match self {
            Self::Leaf { tab_id: ref id } if id == tab_id => (None, true),
            Self::Leaf { .. } => (Some(self), false),
            Self::Split {
                axis,
                ratio_bp,
                first,
                second,
            } => {
                let (first, removed_first) = first.remove_tab(tab_id);
                let (second, removed_second) = second.remove_tab(tab_id);
                let node = match (first, second) {
                    (Some(first), Some(second)) => Some(Self::Split {
                        axis,
                        ratio_bp,
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    (first, second) => first.or(second),
                };
                (node, removed_first || removed_second)
            }
        }
    }

    fn validate<'a>(
        &self,
        depth: usize,
        remaining: &mut BTreeMap<&str, &'a Option<WorktreeScope>>,
    ) -> Result<&'a Option<WorktreeScope>, String> {
        if depth > MAX_SPLIT_DEPTH {
            return Err(format!("pane depth exceeds {MAX_SPLIT_DEPTH}"));
        }
        match self {
            Self::Leaf { tab_id } => remaining
                .remove(tab_id.as_str())
                .ok_or_else(|| format!("unknown or duplicate pane tab: {tab_id}")),
            Self::Split {
                ratio_bp,
                first,
                second,
                ..
            } => {
                validate_split_ratio(*ratio_bp)?;
                let scope = first.validate(depth + 1, remaining)?;
                if scope != second.validate(depth + 1, remaining)? {
                    return Err(crate::rpc::error_code::INVALID_LAYOUT_SCOPE.into());
                }
                Ok(scope)
            }
        }
    }
}

fn validate_split_ratio(ratio_bp: u16) -> Result<(), String> {
    if !(MIN_SPLIT_RATIO_BP..=MAX_SPLIT_RATIO_BP).contains(&ratio_bp) {
        return Err(format!(
            "ratio_bp must be in {MIN_SPLIT_RATIO_BP}..={MAX_SPLIT_RATIO_BP}"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomLayout {
    pub groups: Vec<PaneNode>,
}

impl RoomLayout {
    pub fn default_for_tabs(tabs: &[TabRecord]) -> Self {
        Self {
            groups: tabs
                .iter()
                .map(|tab| PaneNode::leaf(tab.id.clone()))
                .collect(),
        }
    }

    pub fn is_trivial_single_leaves(&self) -> bool {
        self.groups
            .iter()
            .all(|group| matches!(group, PaneNode::Leaf { .. }))
    }

    pub fn validate_for_tabs(&self, tabs: &[TabRecord]) -> Result<(), String> {
        if self.groups.is_empty() {
            return Err("layout must have at least one group".into());
        }
        let mut remaining: BTreeMap<_, _> = tabs
            .iter()
            .map(|tab| (tab.id.as_str(), &tab.worktree_scope))
            .collect();
        if remaining.len() != tabs.len() {
            return Err("duplicate room tabs".into());
        }
        for group in &self.groups {
            group.validate(0, &mut remaining)?;
        }
        if !remaining.is_empty() {
            return Err("layout is missing room tabs".into());
        }
        Ok(())
    }

    pub fn split_leaf(
        &mut self,
        anchor: &str,
        axis: SplitAxis,
        new_tab_id: TabId,
        ratio_bp: u16,
    ) -> Result<bool, String> {
        if let Some(group) = self.groups.iter_mut().find(|group| group.contains(anchor)) {
            group.split_leaf(anchor, axis, new_tab_id, ratio_bp)
        } else {
            validate_split_ratio(ratio_bp)?;
            Ok(false)
        }
    }

    pub fn append_tab(&mut self, tab_id: TabId) {
        self.groups.push(PaneNode::leaf(tab_id));
    }

    pub fn remove_tab(&mut self, tab_id: &str) -> bool {
        let Some(index) = self.groups.iter().position(|group| group.contains(tab_id)) else {
            return false;
        };
        let (group, removed) = self.groups.remove(index).remove_tab(tab_id);
        if let Some(group) = group {
            self.groups.insert(index, group);
        }
        removed
    }

    pub fn unsplit_tab(&mut self, tab_id: &str) -> bool {
        let Some(index) = self
            .groups
            .iter()
            .position(|group| matches!(group, PaneNode::Split { .. }) && group.contains(tab_id))
        else {
            return false;
        };
        let (group, _) = self.groups.remove(index).remove_tab(tab_id);
        if let Some(group) = group {
            self.groups.insert(index, group);
            self.groups
                .insert(index + 1, PaneNode::leaf(tab_id.to_owned()));
        } else {
            self.groups.insert(index, PaneNode::leaf(tab_id.to_owned()));
        }
        true
    }

    pub fn reconcile(&mut self, valid_ids: &[TabId]) {
        let mut ids = Vec::new();
        for group in &self.groups {
            group.leaf_ids(&mut ids);
        }
        for id in ids.iter().filter(|id| !valid_ids.contains(id)) {
            self.remove_tab(id);
        }
        for id in valid_ids {
            if !self.groups.iter().any(|group| group.contains(id)) {
                self.append_tab(id.clone());
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomIconMeta {
    pub sha256: String,
    pub mime: String,
    #[schemars(range(min = 1, max = 256))]
    pub width: u16,
    #[schemars(range(min = 1, max = 256))]
    pub height: u16,
    #[schemars(range(min = 1, max = 131072))]
    pub bytes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomRecord {
    pub id: RoomId,
    pub kind: RoomKind,
    pub visibility: RoomVisibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub auto_name: String,
    pub tabs: Vec<TabRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<RoomLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<RoomIconMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RoomRepoRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomRepoRecord {
    #[schemars(regex(pattern = "^repo_[0-9a-f]{16}$"))]
    pub id: String,
    /// Canonical absolute path on the host owning the catalog.
    pub common_dir: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeScope {
    pub repo_id: String,
    /// Canonical absolute path on the host owning the catalog.
    pub worktree_path: String,
}

// Catalogs travel between platforms; never parse these with the client's Path rules.
fn is_absolute_host_path(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    if path.starts_with('/') {
        return true;
    }
    let drive_rooted = |s: &str| matches!(s.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic());
    let unc_rooted = |s: &str| {
        let mut parts = s.split(['\\', '/']);
        matches!((parts.next(), parts.next()), (Some(server), Some(share))
            if !matches!(server, "" | "." | "?" | "..") && !matches!(share, "" | "." | ".."))
    };
    if let Some(verbatim) = path.strip_prefix(r"\\?\") {
        return drive_rooted(verbatim) || verbatim.strip_prefix(r"UNC\").is_some_and(unc_rooted);
    }
    drive_rooted(path) || path.strip_prefix(r"\\").is_some_and(unc_rooted)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Catalog {
    pub schema_version: u32,
    pub host_id: String,
    pub rooms: Vec<RoomRecord>,
}

pub fn validate_agent_profile_slug(slug: &str) -> Result<(), String> {
    if !(1..=64).contains(&slug.len())
        || slug.contains("..")
        || !slug
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    {
        return Err("invalid agent_profile slug".into());
    }
    Ok(())
}

impl Catalog {
    pub fn empty(host_id: impl Into<String>) -> Self {
        Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            host_id: host_id.into(),
            rooms: Vec::new(),
        }
    }

    /// Validates identity, room and tab invariants before accepting a persisted catalog.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(format!(
                "unsupported catalog schema_version {} (expected {})",
                self.schema_version, CATALOG_SCHEMA_VERSION
            ));
        }
        if self.host_id.trim().is_empty() {
            return Err("catalog host_id must not be empty".into());
        }
        let mut room_ids = HashSet::new();
        let mut tab_ids = HashSet::new();
        let mut has_background = false;
        for room in &self.rooms {
            if !room_ids.insert(room.id.as_str()) {
                return Err(format!("duplicate room id: {}", room.id));
            }
            let (visibility, tab_bounds) = match room.kind {
                RoomKind::Standard => {
                    parse_standard_room_id(&room.id)
                        .map_err(|e| format!("invalid standard room id {}: {e}", room.id))?;
                    if let Some(layout) = &room.layout {
                        layout.validate_for_tabs(&room.tabs)?;
                    }
                    (RoomVisibility::Visible, 0..=MAX_TABS_PER_ROOM)
                }
                RoomKind::Background => {
                    validate_background_room_id(&room.id)
                        .map_err(|e| format!("invalid background room id {}: {e}", room.id))?;
                    if has_background {
                        return Err("catalog has more than one background room".into());
                    }
                    if room.layout.is_some() {
                        return Err("background room cannot have a pane layout".into());
                    }
                    has_background = true;
                    (RoomVisibility::Hidden, 0..=MAX_BACKGROUND_TABS)
                }
            };
            if let Some(icon) = &room.icon
                && (room.kind == RoomKind::Background
                    || !is_room_icon_sha256(&icon.sha256)
                    || icon.mime != "image/png"
                    || !(1..=MAX_ROOM_ICON_DIM).contains(&icon.width)
                    || !(1..=MAX_ROOM_ICON_DIM).contains(&icon.height)
                    || !(1..=MAX_ROOM_ICON_BYTES as u32).contains(&icon.bytes))
            {
                return Err("invalid room icon metadata".into());
            }
            if room.visibility != visibility {
                return Err(format!("room {} must be {visibility:?}", room.id));
            }
            if !tab_bounds.contains(&room.tabs.len()) {
                return Err(format!(
                    "room {} has {} tabs (expected {tab_bounds:?})",
                    room.id,
                    room.tabs.len()
                ));
            }
            if room.kind == RoomKind::Background
                && (room.repo.is_some() || room.tabs.iter().any(|tab| tab.worktree_scope.is_some()))
            {
                return Err("background room cannot have a repository or worktree scopes".into());
            }
            if let Some(repo) = &room.repo {
                if !repo.id.strip_prefix("repo_").is_some_and(|hex| {
                    hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                }) {
                    return Err(format!("invalid repo id: {}", repo.id));
                }
                if !is_absolute_host_path(&repo.common_dir) {
                    return Err(format!("repo {} has an invalid common_dir", repo.id));
                }
            }
            for tab in &room.tabs {
                if let Some(scope) = &tab.worktree_scope
                    && (!room.repo.as_ref().is_some_and(|repo| repo.id == scope.repo_id)
                        || !is_absolute_host_path(&scope.worktree_path))
                {
                    return Err(format!("tab {} has an invalid worktree scope", tab.id));
                }
                if parse_session_id(&tab.id).is_err() || !tab_ids.insert(tab.id.as_str()) {
                    return Err(format!("invalid or duplicate tab id: {}", tab.id));
                }
                if tab.run_generation == 0 {
                    return Err(format!("tab {} has run_generation 0", tab.id));
                }
                if let Some(parent) = &tab.parent_session_id
                    && parse_session_id(parent).is_err()
                {
                    return Err(format!("tab {} has invalid parent_session_id", tab.id));
                }
                if let Some(profile) = &tab.agent_profile {
                    validate_agent_profile_slug(profile)
                        .map_err(|e| format!("tab {}: {e}", tab.id))?;
                }
                if let Some(host_id) = &tab.parent_host_id
                    && (tab.parent_session_id.is_none()
                        || host_id.is_empty()
                        || host_id.chars().count() > 128
                        || host_id.chars().any(char::is_control))
                {
                    return Err(format!("tab {} has invalid parent_host_id", tab.id));
                }
                if let ExecutorSpec::Command { argv, .. } = &tab.executor
                    && argv.is_empty()
                {
                    return Err(format!("tab {} has empty command argv", tab.id));
                }
            }
        }
        Ok(())
    }

    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(format!(
                "catalog file size {} exceeds limit {}",
                bytes.len(),
                MAX_CATALOG_BYTES
            ));
        }
        let catalog: Self =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid catalog json: {e}"))?;
        catalog.validate()?;
        Ok(catalog)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostHelloResult {
    pub protocol_version: u32,
    pub host_id: String,
    pub boot_generation: u64,
    pub conn_id: u64,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_server_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_pty_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_version: Option<String>,
}

impl HostHelloResult {
    pub fn supports_session_attachments(&self) -> bool {
        self.features
            .iter()
            .any(|feature| feature == FEATURE_SESSION_ATTACHMENTS_V1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentFormat {
    Png,
    Jpeg,
    /// Only static WebP is supported.
    Webp,
}

impl AttachmentFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManagedRootOs {
    Unix,
    Windows,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageItem {
    pub kind: AttachmentFormat,
    #[schemars(range(min = 1, max = MAX_ATTACHMENT_FILE_BYTES))]
    pub byte_len: u64,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageBeginParams {
    /// Opaque correlation only; never use in a filesystem path or as authorization.
    pub client_request_id: String,
    pub session_id: TabId,
    pub run_generation: u64,
    pub pty_id: u32,
    pub control_epoch: u64,
    /// Ordered, with zero-based item indices implied by array positions.
    #[schemars(length(min = 1, max = MAX_ATTACHMENT_ITEMS))]
    pub items: Vec<AttachmentStageItem>,
}

impl AttachmentStageBeginParams {
    /// Validate manifest shape and byte budgets before creating any staging state.
    pub fn validate(&self) -> Result<(), RpcError> {
        validate_attachment_session_id(&self.session_id)?;
        if !(1..=MAX_ATTACHMENT_ITEMS).contains(&self.items.len()) {
            return Err(RpcError::invalid_params(
                "attachment batch must contain 1–8 items",
            ));
        }
        let mut total = 0;
        for item in &self.items {
            if !(1..=MAX_ATTACHMENT_FILE_BYTES).contains(&item.byte_len) {
                return Err(RpcError::invalid_params("invalid attachment byte_len"));
            }
            if !is_room_icon_sha256(&item.sha256) {
                return Err(RpcError::invalid_params("invalid attachment sha256"));
            }
            total += item.byte_len;
        }
        if total > MAX_ATTACHMENT_BATCH_BYTES {
            return Err(RpcError::invalid_params("attachment batch exceeds 64 MiB"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageBeginResult {
    #[schemars(regex(pattern = "^upl_[0-9a-f]{32}$"))]
    pub upload_id: String,
    #[schemars(range(min = ATTACHMENT_CHUNK_MAX_BYTES, max = ATTACHMENT_CHUNK_MAX_BYTES))]
    pub chunk_max_bytes: usize,
    pub managed_root_os: ManagedRootOs,
    /// Host-OS live generation prefix, not a final batch directory or item path.
    pub managed_live_prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageChunkParams {
    #[schemars(regex(pattern = "^upl_[0-9a-f]{32}$"))]
    pub upload_id: String,
    /// Zero-based position in the begin manifest.
    #[schemars(range(max = MAX_ATTACHMENT_ITEMS - 1))]
    pub item_index: usize,
    #[schemars(range(max = MAX_ATTACHMENT_FILE_BYTES - 1))]
    pub offset: u64,
    /// Standard base64; decoded chunk length must be 1..=262144 bytes.
    #[schemars(length(min = 4, max = ATTACHMENT_CHUNK_MAX_B64_BYTES))]
    pub data_b64: String,
}

impl AttachmentStageChunkParams {
    /// Bound and decode the payload. Call only after authorizing the upload owner.
    /// The caller still checks the declared item length and exact next offset.
    pub fn decode_chunk(&self) -> Result<Vec<u8>, RpcError> {
        validate_attachment_upload_id(&self.upload_id)?;
        if self.item_index >= MAX_ATTACHMENT_ITEMS || self.offset >= MAX_ATTACHMENT_FILE_BYTES {
            return Err(RpcError::invalid_params(
                "invalid attachment chunk index or offset",
            ));
        }
        if self.data_b64.is_empty() {
            return Err(RpcError::invalid_params("empty attachment chunk"));
        }
        crate::id::decode_base64_bounded(&self.data_b64, ATTACHMENT_CHUNK_MAX_BYTES)
            .map_err(|_| RpcError::invalid_params("invalid or oversized attachment chunk base64"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageChunkResult {
    #[schemars(range(max = MAX_ATTACHMENT_FILE_BYTES))]
    pub next_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageCommitParams {
    #[schemars(regex(pattern = "^upl_[0-9a-f]{32}$"))]
    pub upload_id: String,
    pub session_id: TabId,
    pub run_generation: u64,
    pub pty_id: u32,
    pub control_epoch: u64,
}

impl AttachmentStageCommitParams {
    pub fn validate(&self) -> Result<(), RpcError> {
        validate_attachment_upload_id(&self.upload_id)?;
        validate_attachment_session_id(&self.session_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStagedItem {
    #[schemars(range(max = MAX_ATTACHMENT_ITEMS - 1))]
    pub index: usize,
    pub kind: AttachmentFormat,
    #[schemars(range(min = 1, max = MAX_ATTACHMENT_FILE_BYTES))]
    pub byte_len: u64,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub sha256: String,
    pub host_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageCommitResult {
    /// Echoed for correlation only.
    pub client_request_id: String,
    #[schemars(regex(pattern = "^bat_[0-9a-f]{32}$"))]
    pub staged_batch_id: String,
    pub session_id: TabId,
    pub run_generation: u64,
    pub pty_id: u32,
    pub control_epoch: u64,
    pub managed_root_os: ManagedRootOs,
    #[schemars(length(min = 1, max = MAX_ATTACHMENT_ITEMS))]
    pub items: Vec<AttachmentStagedItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageAbortParams {
    #[schemars(regex(pattern = "^upl_[0-9a-f]{32}$"))]
    pub upload_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AttachmentStageAbortResult {
    pub aborted: bool,
}

fn validate_attachment_session_id(id: &str) -> Result<(), RpcError> {
    parse_session_id(id)
        .map(|_| ())
        .map_err(|_| RpcError::invalid_params("invalid attachment session_id"))
}

pub fn validate_attachment_upload_id(id: &str) -> Result<(), RpcError> {
    if is_attachment_storage_id(id, "upl_") {
        Ok(())
    } else {
        Err(RpcError::invalid_params("invalid attachment upload_id"))
    }
}

pub fn is_attachment_staged_batch_id(id: &str) -> bool {
    is_attachment_storage_id(id, "bat_")
}

fn is_attachment_storage_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Generate only on the host; the caller must still create storage with no replacement.
pub fn generate_attachment_upload_id() -> Result<String, crate::id::IdError> {
    generate_attachment_storage_id("upl_")
}

/// Generate only on the host after terminal commit approval.
pub fn generate_attachment_staged_batch_id() -> Result<String, crate::id::IdError> {
    generate_attachment_storage_id("bat_")
}

fn generate_attachment_storage_id(prefix: &str) -> Result<String, crate::id::IdError> {
    let mut bytes = [0; 16];
    crate::id::fill_csprng(&mut bytes)?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(bytes)))
}

/// Detection accepts no client-supplied commands, paths, or basenames.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostAgentPresetsDetectParams {}

impl<'de> Deserialize<'de> for HostAgentPresetsDetectParams {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        terminal::PtyProbeBinsParams::deserialize(deserializer).map(|_| Self {})
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentPresetDetection {
    pub id: String,
    pub status: PresetDetectStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostAgentPresetsDetectResult {
    pub items: Vec<AgentPresetDetection>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CatalogSubscribeParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabActivity {
    pub tab_id: TabId,
    pub run_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<ForegroundHint>,
    pub activity_seq: u64,
    pub seen_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CatalogSubscribeResult {
    pub seq: u64,
    pub catalog: Catalog,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<TabActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_notice: Option<ResetNotice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResetNotice {
    pub notice_id: String,
    /// Backup file basename, not an absolute path.
    pub backup_file: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomCreateParams {
    /// Use the host home when no other CWD is available.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_home_cwd: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_cwd: Option<String>,
    #[serde(default)]
    pub executor: ExecutorSpec,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomCreateResult {
    pub room: RoomRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomRenameParams {
    pub room_id: RoomId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomRenameResult {
    pub room: RoomRecord,
}

// Identical arguments on the operator and same-host routes, with a required token
// only on the latter. Separate flat structs keep both schemas strict.
macro_rules! worktree_params {
    ($operator:ident, $session:ident { $($fields:tt)* }) => {
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        pub struct $operator {
            pub room_id: RoomId,
            $($fields)*
        }

        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        pub struct $session {
            pub session_token: String,
            pub room_id: RoomId,
            $($fields)*
        }
    };
}

worktree_params!(WorktreeListParams, SessionWorktreeListParams {});

worktree_params!(WorktreeCreateParams, SessionWorktreeCreateParams {
    pub repo_id: String,
    pub path: String,
    pub branch_mode: WorktreeBranchMode,
});

worktree_params!(WorktreeRemoveParams, SessionWorktreeRemoveParams {
    pub repo_id: String,
    pub worktree_path: String,
    #[serde(default, deserialize_with = "deserialize_force_level")]
    #[schemars(range(max = 2))]
    pub force_level: u8,
});

fn deserialize_force_level<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u8, D::Error> {
    let level = u8::deserialize(deserializer)?;
    if level > 2 {
        return Err(serde::de::Error::custom("force_level must be 0, 1, or 2"));
    }
    Ok(level)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorktreeBranchMode {
    ExistingBranch {
        branch: String,
    },
    NewBranch {
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_point: Option<String>,
    },
    Detached {
        target: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeInfo {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub is_main: bool,
    pub detached: bool,
    pub bare: bool,
    /// An empty string denotes a lock without a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<String>,
    /// An empty string denotes a prunable worktree without a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prunable: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RepoWorktreesErrorCode {
    GitNotInstalled,
    NotAGitRepo,
    PathMissing,
    PermissionDenied,
    GitCommandFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RepoWorktreesStatus {
    Ok {
        items: Vec<WorktreeInfo>,
    },
    Error {
        code: RepoWorktreesErrorCode,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RepoWorktreesResult {
    pub repo_id: String,
    pub status: RepoWorktreesStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorktreeListResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoWorktreesResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeCreateResult {
    pub worktree: WorktreeInfo,
    pub repo_worktrees: RepoWorktreesResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeRemoveResult {
    pub removed_path: String,
    pub git_removed: bool,
    pub catalog_saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_save_error: Option<String>,
    pub reclassified_tabs: Vec<TabId>,
    pub repo_worktrees: RepoWorktreesResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RoomNamePatch {
    Keep,
    Set {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RoomIconPatch {
    Keep,
    Clear,
    Set { mime: String, data_b64: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomUpdateParams {
    pub room_id: RoomId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<RoomNamePatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<RoomIconPatch>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomUpdateResult {
    pub room: RoomRecord,
    pub catalog_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomIconGetParams {
    pub room_id: RoomId,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomIconGetResult {
    pub icon: RoomIconMeta,
    pub data_b64: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabRenameParams {
    pub tab_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabRenameResult {
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomSetLayoutParams {
    pub room_id: RoomId,
    #[serde(default)]
    pub layout: Option<RoomLayout>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomSetLayoutResult {
    pub room: RoomRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabCreateParams {
    /// Registered worktree in the specified visible room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_scope: Option<WorktreeScope>,
    /// Inherit CWD from this tab in the target visible room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tab_id: Option<TabId>,
    /// Use the host home when no other CWD is available.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_home_cwd: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// If omitted, create in the host's hidden background room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<RoomId>,
    /// Explicitly request background creation; cannot be combined with a room_id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub executor: ExecutorSpec,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCreateResult {
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSplitParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    pub request_id: Option<String>,
    pub anchor_tab_id: TabId,
    // Send only to hosts advertising `tab_split_as_child_v1`.
    /// Record the anchor as the new session’s parent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub as_child: bool,
    pub axis: SplitAxis,
    /// Defaults to 5000 (an even split) when omitted.
    #[schemars(range(min = MIN_SPLIT_RATIO_BP, max = MAX_SPLIT_RATIO_BP))]
    pub ratio_bp: Option<u16>,
    pub space_cwd: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub executor: ExecutorSpec,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSplitResult {
    pub room: RoomRecord,
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabMarkSeenParams {
    pub tab_id: TabId,
    pub run_generation: u64,
    pub seen_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabMarkSeenResult {
    pub tab_id: TabId,
    pub run_generation: u64,
    pub activity_seq: u64,
    pub seen_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabScreenParams {
    pub tab_id: TabId,
    #[serde(default = "default_screen_lines")]
    #[schemars(range(min = 1, max = 2000))]
    pub lines: u32,
    #[serde(default = "default_screen_max_bytes")]
    #[schemars(range(min = 1, max = 262144))]
    pub max_bytes: u32,
}

fn default_screen_lines() -> u32 {
    24
}

fn default_screen_max_bytes() -> u32 {
    262_144
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabWriteParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_agent_pid: Option<u32>,
    pub tab_id: TabId,
    pub data_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_run_generation: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabMoveParams {
    pub tab_id: TabId,
    pub target: SessionMoveTarget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabAttachParams {
    pub tab_id: TabId,
    #[serde(default = "default_true")]
    pub want_control: bool,
    pub cols: u16,
    pub rows: u16,
    #[serde(default = "default_history_lines")]
    pub history_lines: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub fit_initial_readonly: bool,
}

#[test]
fn attach_fit_wire_compatibility() {
    let mut wire = serde_json::json!({"tab_id": "ses_test", "cols": 80, "rows": 24});
    let legacy: TabAttachParams = serde_json::from_value(wire.clone()).unwrap();
    assert!(!legacy.fit_initial_readonly);
    assert!(
        serde_json::to_value(legacy)
            .unwrap()
            .get("fit_initial_readonly")
            .is_none()
    );
    wire["fit_initial_readonly"] = true.into();
    let opted_in: TabAttachParams = serde_json::from_value(wire).unwrap();
    assert!(opted_in.fit_initial_readonly);
    assert_eq!(
        serde_json::to_value(opted_in).unwrap()["fit_initial_readonly"],
        true
    );
}

fn default_true() -> bool {
    true
}

fn default_history_lines() -> u32 {
    2000
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabAttachResult {
    pub channel: u32,
    #[schemars(range(min = 1))]
    pub run_generation: u64,
    pub mode: ControlMode,
    pub control_epoch: u64,
    pub cols: u16,
    pub rows: u16,
    pub runtime: TabRuntimeState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCloseParams {
    pub tab_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCloseResult {
    pub removed_room: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CloseTargetRef {
    pub tab_id: TabId,
    #[schemars(range(min = 1))]
    pub run_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChildCloseStatus {
    Ended,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCloseCascadeParams {
    pub host_id: String,
    pub parent: CloseTargetRef,
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CascadeSkipReason {
    Busy,
    AlreadyEnded,
    AncestorFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CascadeCloseOutcome {
    pub tab_id: TabId,
    #[schemars(range(min = 1))]
    pub run_generation: u64,
    pub status: ChildCloseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<CascadeSkipReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCloseCascadeResult {
    pub removed_room: bool,
    pub descendants: Vec<CascadeCloseOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomDeleteParams {
    pub host_id: String,
    pub room_id: RoomId,
    pub expected_tab_ids: Vec<TabId>,
    pub request_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomDeleteTabFailure {
    pub tab_id: TabId,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RoomDeleteResult {
    pub room_id: RoomId,
    pub deleted: bool,
    pub closed_tab_ids: Vec<TabId>,
    pub failed_tabs: Vec<RoomDeleteTabFailure>,
    pub descendants: Vec<CascadeCloseOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabRestartParams {
    pub tab_id: TabId,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(!skip_serializing_if)]
    pub default_size: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabRestartResult {
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabClaimControlParams {
    pub tab_id: TabId,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabReleaseControlParams {
    pub tab_id: TabId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCreateParams {
    /// Registered worktree in the specified visible room (same-host bridge only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_scope: Option<WorktreeScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<RoomId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<ExecutorSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    /// Required for session authentication; missing credentials are rejected by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSummary {
    pub session_id: TabId,
    pub room_id: RoomId,
    pub room_kind: RoomKind,
    pub visibility: RoomVisibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub title: String,
    #[schemars(range(min = 1))]
    pub run_generation: u64,
    pub runtime: TabRuntimeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<TabResumeSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCreateResult {
    pub session: SessionSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionListParams {
    pub session_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<RoomId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionListResult {
    pub sessions: Vec<SessionSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<HostQueryError>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostQueryError {
    pub host_id: String,
    pub error: RpcError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionMoveTarget {
    /// Operator-only: park a live split child without restarting its process.
    BackgroundChild {
        parent_id: TabId,
        expected_run_generation: u64,
    },
    /// Operator-only: promote a running background child into its local parent's split.
    ParentSplit {
        parent_id: TabId,
        expected_run_generation: u64,
        axis: SplitAxis,
    },
    ExistingRoom {
        room_id: RoomId,
    },
    NewRoom {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionMoveParams {
    pub session_token: String,
    pub session_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub target: SessionMoveTarget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionMoveResult {
    pub session: SessionSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCloseParams {
    pub session_token: String,
    pub session_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

pub type SessionCloseResult = TabCloseResult;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRestartParams {
    pub session_token: String,
    pub session_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionRestartResult {
    pub session: SessionSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionScreenParams {
    pub session_token: String,
    pub session_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    #[schemars(range(min = 1, max = 2000))]
    pub lines: u32,
    #[schemars(range(min = 1, max = 262144))]
    pub max_bytes: u32,
}

pub type SessionScreenResult = terminal::SessionReadScreenResult;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionWriteParams {
    pub session_token: String,
    pub session_id: TabId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub data_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_run_generation: Option<u64>,
}

pub type SessionWriteResult = terminal::SessionWriteInputResult;

pub mod view_control;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserPointerAction {
    pub click: bool,
    pub x: f32,
    pub y: f32,
}

impl BrowserPointerAction {
    pub fn is_normalized(self) -> bool {
        (0.0..1.0).contains(&self.x) && (0.0..1.0).contains(&self.y)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserPointerSendParams {
    pub session_token: String,
    pub action: BrowserPointerAction,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserPointerPollParams {
    pub host_id: String,
    pub parent_id: TabId,
    pub generation: std::num::NonZeroU64,
    pub grant: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<BrowserAgentMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<BrowserAgentCompletion>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stop: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct BrowserPointerPollResult {
    pub action: Option<BrowserPointerAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<BrowserAgentWork>,
}

pub const BROWSER_AGENT_MAX_RESULT: usize = 524_288;
pub const BROWSER_AGENT_MAX_SEQUENCE: u64 = (1 << 53) - 1;
pub const BROWSER_AGENT_FAILED: &str = "Browser request failed.";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserAgentMode {
    Observe,
    Control,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "lowercase")]
pub enum BrowserAgentRequest {
    Screenshot {},
    Dom {
        #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "browser_dom_selector")]
        selector: Option<String>,
    },
    Css { selector: String },
    Console {},
    Network {},
    Text { text: String },
    Key { key: String },
    Scroll { dx: i32, dy: i32 },
}

fn browser_dom_selector<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

impl BrowserAgentRequest {
    pub fn allowed(&self, mode: Option<BrowserAgentMode>) -> bool {
        match self {
            Self::Text { .. } | Self::Key { .. } | Self::Scroll { .. } => {
                mode == Some(BrowserAgentMode::Control)
            }
            _ => mode.is_some(),
        }
    }

    pub fn valid(&self) -> bool {
        match self {
            Self::Dom { selector } => selector.as_ref().is_none_or(|s| s.len() <= 256),
            Self::Css { selector } => selector.len() <= 256,
            Self::Text { text } => text.len() <= 1024,
            Self::Key { key } => matches!(key.as_str(), "Enter" | "Tab" | "Escape" | "Backspace" | "Delete"
                | "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "Home" | "End" | "PageUp" | "PageDown"),
            Self::Scroll { dx, dy } => (-4096..=4096).contains(dx) && (-4096..=4096).contains(dy),
            _ => true,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentSendParams {
    pub session_token: String,
    pub request: BrowserAgentRequest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentWork {
    pub id: u64,
    pub request: BrowserAgentRequest,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentCompletion {
    pub id: u64,
    pub result: BrowserAgentResult,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BrowserAgentResult {
    Screenshot(BrowserAgentScreenshot),
    Data(BrowserAgentData),
    Error(BrowserAgentError),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentScreenshot {
    pub jpeg: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentData {
    pub data: serde_json::Value,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserAgentError {
    pub error: String,
}

impl BrowserAgentResult {
    pub fn failure() -> Self {
        Self::Error(BrowserAgentError { error: BROWSER_AGENT_FAILED.into() })
    }

    // Never copy engine error text across the session boundary.
    pub fn checked(self, screenshot: bool) -> Self {
        let shape_matches = match &self {
            Self::Screenshot(image) => screenshot && image.width > 0 && image.height > 0
                && image.width <= 2560 && image.height <= 2560 && image.width * image.height <= 1920 * 1080
                && image.jpeg.starts_with("/9j/") && image.jpeg.len().is_multiple_of(4)
                && image.jpeg.trim_end_matches('=').bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                && image.jpeg.len() - image.jpeg.trim_end_matches('=').len() <= 2,
            Self::Data(_) => !screenshot,
            Self::Error(_) => false,
        };
        if shape_matches && serde_json::to_vec(&self).is_ok_and(|bytes| bytes.len() <= BROWSER_AGENT_MAX_RESULT) {
            self
        } else {
            Self::failure()
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct BrowserPointerSendResult {
    pub queued: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListHostsParams {
    pub session_token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    Connected,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostSummary {
    pub host_id: String,
    pub label: String,
    pub status: HostStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListHostsResult {
    pub hosts: Vec<HostSummary>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelayAttachParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelayAttachResult {
    /// Nonzero 9-byte framed channel carrying credit-controlled NDJSON RelayFrame records in both directions.
    #[schemars(range(min = 1))]
    pub channel: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RelayEnvelope {
    /// The host must reject hops other than 1.
    #[schemars(range(min = 1, max = 1))]
    pub hop: u8,
    pub request_id: String,
    pub method: String,
    pub params: Value,
    /// The hub replaces this value with the authenticated peer identity.
    pub from_host_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayFrame {
    Request {
        #[serde(flatten)]
        envelope: RelayEnvelope,
    },
    Response {
        request_id: String,
        result: Value,
    },
    Error {
        request_id: String,
        error: RpcError,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginListParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginListResult {
    pub plugins: Vec<PluginInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginInspectParams {
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginInspectResult {
    pub plugin: PluginInfo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginBadgesGetParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginBadgesGetResult {
    pub plugins_rev: u64,
    pub badges: Vec<PluginBadge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginSubscribeParams {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginSubscribeResult {
    pub plugins_rev: u64,
    pub plugins: Vec<PluginInfo>,
    pub badges: Vec<PluginBadge>,
    /// Nonzero framed channel reserved for plugin snapshots.
    #[schemars(range(min = 1))]
    pub channel: u32,
}

/// Sent only on the explicitly subscribed plugin stream, never on the catalog stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginStreamEvent {
    Snapshot {
        plugins_rev: u64,
        plugins: Vec<PluginInfo>,
        badges: Vec<PluginBadge>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginActionRunParams {
    pub plugin: String,
    pub action_id: String,
    pub expected_action_rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_room_id: Option<RoomId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_tab_id: Option<TabId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_tab_gen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginActionRunResult {
    Rpc {
        result: Value,
    },
    Tui {
        room_id: RoomId,
        tab: Box<TabRecord>,
        mode: PluginTuiMode,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginOverlayCloseParams {
    pub tab_id: TabId,
    pub expected_run_generation: u64,
}

pub type PluginOverlayCloseResult = TabCloseResult;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginOverlayPromoteParams {
    pub tab_id: TabId,
    pub target_room_id: RoomId,
    pub expected_run_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PluginOverlayPromoteResult {
    pub room_id: RoomId,
    pub tab: TabRecord,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostEvent {
    TabActivityChanged {
        tab_id: TabId,
        room_id: RoomId,
        run_generation: u64,
        agent_status: Option<AgentStatus>,
        foreground: Option<ForegroundHint>,
        activity_seq: u64,
        seen_seq: u64,
    },
    TabSeenChanged {
        tab_id: TabId,
        run_generation: u64,
        activity_seq: u64,
        seen_seq: u64,
    },
    ExternalInput {
        session_id: TabId,
        pty_id: u32,
        run_generation: u64,
        byte_len: u32,
        from_session_id: TabId,
        from_host_id: String,
        is_remote: bool,
    },
    SessionExited {
        session_id: TabId,
        room_id: RoomId,
        run_generation: u64,
        exit_code: Option<i32>,
    },
}

#[cfg(test)]
mod worktree_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_size_is_optional_for_create_split_and_restart() {
        fn check<T: serde::de::DeserializeOwned + Serialize>(mut params: Value) {
            for flag in [None, Some(false), Some(true)] {
                if let Some(flag) = flag {
                    params["default_size"] = json!(flag);
                }
                let decoded: T = serde_json::from_value(params.clone()).unwrap();
                let expected = (flag == Some(true)).then_some(json!(true));
                assert_eq!(json!(decoded).get("default_size"), expected.as_ref());
            }
        }
        check::<RoomCreateParams>(json!({"cols": 80, "rows": 24}));
        check::<TabCreateParams>(json!({"cols": 80, "rows": 24}));
        check::<TabSplitParams>(json!({
            "anchor_tab_id": "ses_00000000000000000000000001", "axis": "horizontal",
            "cols": 80, "rows": 24,
        }));
        check::<TabRestartParams>(json!({
            "tab_id": "ses_00000000000000000000000001", "cols": 80, "rows": 24,
        }));
    }

    #[test]
    fn tab_split_as_child_defaults_to_false_and_only_serializes_true() {
        let mut params = json!({
            "anchor_tab_id": "ses_00000000000000000000000001", "axis": "horizontal",
            "cols": 80, "rows": 24,
        });
        for flag in [None, Some(false), Some(true)] {
            if let Some(flag) = flag {
                params["as_child"] = json!(flag);
            }
            let decoded: TabSplitParams = serde_json::from_value(params.clone()).unwrap();
            assert_eq!(decoded.as_child, flag.unwrap_or_default());
            assert_eq!(
                json!(decoded).get("as_child"),
                (flag == Some(true)).then_some(json!(true)).as_ref()
            );
        }
    }

    // UT-PROTO-01
    #[test]
    fn preset_detection_wire_is_strict_and_keeps_optional_hello_feature() {
        fn check_empty<T: serde::de::DeserializeOwned + Serialize>() {
            assert_eq!(
                json!(serde_json::from_value::<T>(json!({})).unwrap()),
                json!({})
            );
            for invalid in [
                json!({"bins": ["sh"]}),
                json!({"path": "/bin/sh"}),
                json!({"command": "sh"}),
                json!({"other": null}),
                json!([]),
                Value::Null,
            ] {
                assert!(
                    serde_json::from_value::<T>(invalid.clone()).is_err(),
                    "{invalid}"
                );
            }
        }
        check_empty::<HostAgentPresetsDetectParams>();
        check_empty::<terminal::PtyProbeBinsParams>();

        for (status, wire) in [
            (PresetDetectStatus::Found, "found"),
            (PresetDetectStatus::NotFound, "not_found"),
            (PresetDetectStatus::Unknown, "unknown"),
        ] {
            assert_eq!(json!(status), wire);
            let reply = json!({"items": [{"id": "pi", "status": wire}]});
            let decoded: HostAgentPresetsDetectResult = serde_json::from_value(reply.clone()).unwrap();
            assert_eq!(decoded.items[0].status, status);
            assert_eq!(json!(decoded), reply);
        }
        let mut hello = json!({
            "protocol_version": 1, "host_id": "test", "boot_generation": 1, "conn_id": 1
        });
        let legacy: HostHelloResult = serde_json::from_value(hello.clone()).unwrap();
        assert!(legacy.features.is_empty());
        hello["features"] = json!([FEATURE_AGENT_PRESETS_V1, FEATURE_ROOM_ICONS_V1]);
        let modern: HostHelloResult = serde_json::from_value(hello.clone()).unwrap();
        assert_eq!(modern.features, ["agent_presets_v1", "room_icons_v1"]);
        assert_eq!(json!(modern), hello);
    }

    #[test]
    fn session_write_accepts_missing_or_explicit_generation() {
        let mut wire = json!({
            "session_token": "test", "session_id": "ses_00000000000000000000000001",
            "data_b64": "Zg==",
        });
        let write: SessionWriteParams = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(json!(write), wire);
        wire["expect_run_generation"] = json!(2);
        let write: SessionWriteParams = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(json!(write), wire);
    }

    #[test]
    fn create_cwd_defaults_round_trip_as_optional_fields() {
        let legacy = json!({"cols": 80, "rows": 24, "executor": {"kind": "default_shell"}});
        let room: RoomCreateParams = serde_json::from_value(legacy.clone()).unwrap();
        let tab: TabCreateParams = serde_json::from_value(legacy.clone()).unwrap();
        assert!(!room.default_home_cwd && !tab.default_home_cwd && tab.source_tab_id.is_none());
        assert_eq!(json!(room), legacy);
        assert_eq!(json!(tab), legacy);

        let mut wire = legacy;
        wire["default_home_cwd"] = json!(true);
        let room: RoomCreateParams = serde_json::from_value(wire.clone()).unwrap();
        assert!(room.default_home_cwd);
        assert_eq!(json!(room), wire);

        wire["source_tab_id"] = json!("ses_00000000000000000000000001");
        let tab: TabCreateParams = serde_json::from_value(wire.clone()).unwrap();
        assert!(tab.default_home_cwd);
        assert_eq!(tab.source_tab_id.as_deref(), wire["source_tab_id"].as_str());
        assert_eq!(json!(tab), wire);
        wire["unknown"] = json!(true);
        assert!(serde_json::from_value::<TabCreateParams>(wire).is_err());
    }

    #[test]
    fn session_list_round_trips_room_metadata_and_partial_errors() {
        let mut wire = json!({
            "sessions": [{
                "session_id": "ses_00000000000000000000000002", "room_id": "rm_bg_local",
                "room_kind": "background", "visibility": "hidden", "host_id": "local",
                "title": "worker", "run_generation": 2, "runtime": {"state": "stopped_after_reboot"},
            }]
        });
        let result: SessionListResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(json!(result), wire);

        wire["sessions"][0]["parent_session_id"] = json!("ses_00000000000000000000000001");
        wire["errors"] =
            json!([{"host_id": "peer", "error": RpcError::host_offline("peer offline")}]);
        let result: SessionListResult = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(json!(result), wire);
    }

    #[test]
    fn host_list_and_external_input_only_expose_metadata() {
        let summary = HostSummary {
            host_id: "peer".into(),
            label: "Peer".into(),
            status: HostStatus::Connected,
        };
        assert_eq!(
            json!(summary),
            json!({"host_id": "peer", "label": "Peer", "status": "connected"})
        );

        let event = HostEvent::ExternalInput {
            session_id: "ses_00000000000000000000000002".into(),
            pty_id: 5,
            run_generation: 2,
            byte_len: 3,
            from_session_id: "ses_00000000000000000000000001".into(),
            from_host_id: "peer".into(),
            is_remote: true,
        };
        let metadata = json!({
            "type": "external_input", "session_id": "ses_00000000000000000000000002",
            "pty_id": 5, "run_generation": 2, "byte_len": 3,
            "from_session_id": "ses_00000000000000000000000001", "from_host_id": "peer", "is_remote": true,
        });
        assert_eq!(json!(event), metadata);
        assert_eq!(
            json!(serde_json::from_value::<terminal::PtyEvent>(metadata.clone()).unwrap()),
            metadata
        );
    }

    #[test]
    fn relay_request_and_replacement_close_have_stable_wire_shapes() {
        let request = json!({
            "type": "request", "hop": 1, "request_id": "1", "method": "host.list_hosts",
            "params": {}, "from_host_id": "peer",
        });
        let frame: RelayFrame = serde_json::from_value(request.clone()).unwrap();
        assert!(matches!(&frame, RelayFrame::Request { envelope } if envelope.hop == 1));
        assert_eq!(json!(frame), request);
        assert_eq!(
            json!(terminal::CloseReason::RelayReplaced),
            json!({"reason": "relay_replaced"})
        );
    }

    #[test]
    fn activity_types_and_catalog_v2_validation() {
        let mut wire = json!({"schema_version": 2, "host_id": "local", "rooms": [{
            "id": "rm_00000000000000000000000000", "kind": "standard",
            "visibility": "visible", "auto_name": "test", "tabs": [{
                "id": "ses_00000000000000000000000001", "run_generation": 1,
                "runtime": {"state": "stopped_after_reboot"},
            }],
        }]});
        let load = |wire: &Value| Catalog::from_json_bytes(wire.to_string().as_bytes());
        let legacy = json!(load(&wire).unwrap().rooms[0].tabs[0]);
        for field in ["agent_profile", "parent_host_id", "name"] {
            assert!(legacy.get(field).is_none());
        }

        let mut metadata = wire["rooms"][0]["tabs"][0].clone();
        for invalid in ["", "../x", "a..b", "Pi", "a/b", "a\n", &"a".repeat(65)] {
            metadata["agent_profile"] = json!(invalid);
            wire["rooms"][0]["tabs"][0] = metadata.clone();
            assert!(
                load(&wire).unwrap_err().contains("agent_profile"),
                "{invalid:?}"
            );
        }
        for valid in ["a", &"a".repeat(64), "a.b_c-0"] {
            metadata["agent_profile"] = json!(valid);
            wire["rooms"][0]["tabs"][0] = metadata.clone();
            let catalog = load(&wire).unwrap();
            assert_eq!(json!(catalog.rooms[0].tabs[0])["agent_profile"], valid);
        }

        metadata["parent_host_id"] = json!("peer");
        wire["rooms"][0]["tabs"][0] = metadata.clone();
        assert!(load(&wire).unwrap_err().contains("parent_host_id"));
        metadata["parent_session_id"] = json!("ses_00000000000000000000000002");
        for invalid in ["", "peer\u{0085}", &"한".repeat(129)] {
            metadata["parent_host_id"] = json!(invalid);
            wire["rooms"][0]["tabs"][0] = metadata.clone();
            assert!(
                load(&wire).unwrap_err().contains("parent_host_id"),
                "{invalid:?}"
            );
        }
        for valid in ["peer", &"한".repeat(128)] {
            metadata["parent_host_id"] = json!(valid);
            wire["rooms"][0]["tabs"][0] = metadata.clone();
            let catalog = load(&wire).unwrap();
            assert_eq!(json!(catalog.rooms[0].tabs[0])["parent_host_id"], valid);
        }
    }

    #[test]
    fn activity_types_and_catalog_v2_create_params() {
        fn check<T: serde::de::DeserializeOwned + Serialize>(
            mut legacy: Value,
            forbidden: &[&str],
        ) {
            let params = serde_json::from_value::<T>(legacy.clone()).unwrap();
            assert!(json!(params).get("agent_profile").is_none());
            for key in forbidden {
                legacy[*key] = json!("not allowed");
                assert!(
                    serde_json::from_value::<T>(legacy.clone()).is_err(),
                    "{key}"
                );
                legacy.as_object_mut().unwrap().remove(*key);
            }
            legacy["agent_profile"] = json!("pi");
            let params = serde_json::from_value::<T>(legacy).unwrap();
            assert_eq!(json!(params)["agent_profile"], "pi");
        }

        check::<RoomCreateParams>(json!({"cols": 80, "rows": 24}), &[]);
        check::<TabCreateParams>(
            json!({"cols": 80, "rows": 24}),
            &["unknown", "parent_session_id", "parent_host_id"],
        );
        check::<TabSplitParams>(
            json!({"anchor_tab_id": "ses_00000000000000000000000001", "axis": "horizontal",
                "cols": 80, "rows": 24}),
            &["unknown", "parent_session_id", "parent_host_id"],
        );
        check::<SessionCreateParams>(json!({}), &[]);
    }

    #[test]
    fn activity_types_and_catalog_v2_activity_wire() {
        let mut snapshot = json!({"seq": 1, "catalog": Catalog::empty("local")});
        let result: CatalogSubscribeResult = serde_json::from_value(snapshot.clone()).unwrap();
        assert!(result.activities.is_empty());
        assert_eq!(json!(result), snapshot);

        let tab_id = "ses_00000000000000000000000001";
        let activity = json!({"tab_id": tab_id, "run_generation": 2, "activity_seq": 1,
            "seen_seq": 0, "agent_status": {"state": "done", "records": [], "status_ms": 1},
            "foreground": {"pid": 42, "comm": "pi"}});
        snapshot["activities"] = json!([activity]);
        let result: CatalogSubscribeResult = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(json!(result), snapshot);

        let mut delta = activity;
        delta["type"] = json!("tab_activity_changed");
        delta["room_id"] = json!("rm_00000000000000000000000000");
        let seen = json!({"type": "tab_seen_changed", "tab_id": tab_id, "run_generation": 2,
            "activity_seq": 1, "seen_seq": 1});
        for wire in [delta, seen] {
            let event: HostEvent = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(json!(event), wire);
        }

        let mut params = json!({"tab_id": tab_id, "run_generation": 2, "seen_seq": 1});
        let decoded: TabMarkSeenParams = serde_json::from_value(params.clone()).unwrap();
        assert_eq!(json!(decoded), params);
        params["session_token"] = json!("not allowed");
        assert!(serde_json::from_value::<TabMarkSeenParams>(params).is_err());
    }

    #[test]
    fn catalog_v2_room_and_generation_bounds() {
        fn room(kind: &str, visibility: &str, tab_count: u32) -> serde_json::Value {
            serde_json::json!({
                "id": if kind == "standard" { "rm_00000000000000000000000000" } else { "rm_bg_host1" },
                "kind": kind,
                "visibility": visibility,
                "auto_name": kind,
                "tabs": (0..tab_count).map(|n| serde_json::json!({
                    "id": format!("ses_{n:026}"),
                    "run_generation": 1,
                    "runtime": {"state": "stopped_after_reboot"},
                })).collect::<Vec<_>>(),
            })
        }

        fn validate(rooms: Vec<serde_json::Value>) -> Result<Catalog, String> {
            let json = serde_json::json!({"schema_version": 2, "host_id": "host1", "rooms": rooms});
            Catalog::from_json_bytes(json.to_string().as_bytes())
        }

        for (kind, visibility, count, valid) in [
            ("standard", "visible", 0, true),
            ("standard", "hidden", 0, false),
            ("standard", "visible", 1, true),
            ("standard", "visible", 16, true),
            ("standard", "visible", 17, false),
            ("standard", "hidden", 1, false),
            ("background", "hidden", 0, true),
            ("background", "hidden", 64, true),
            ("background", "hidden", 65, false),
            ("background", "visible", 0, false),
        ] {
            assert_eq!(
                validate(vec![room(kind, visibility, count)]).is_ok(),
                valid,
                "{kind} {visibility} {count}"
            );
        }
        let mut empty_standard = room("standard", "visible", 0);
        empty_standard["layout"] = json!({"groups": []});
        assert!(validate(vec![empty_standard]).is_err());

        let mut background_with_layout = room("background", "hidden", 1);
        background_with_layout["layout"] = json!({"groups": [PaneNode::leaf(sample_tab(0).id)]});
        assert!(
            validate(vec![background_with_layout])
                .unwrap_err()
                .contains("background room")
        );

        let bg = room("background", "hidden", 0);
        let mut other_bg = bg.clone();
        other_bg["id"] = serde_json::json!("rm_bg_host2");
        assert!(validate(vec![bg, other_bg]).is_err());

        let mut standard = room("standard", "visible", 1);
        standard["tabs"][0]["run_generation"] = serde_json::json!(0);
        assert!(validate(vec![standard]).is_err());
    }

    fn sample_tab(id: u64) -> TabRecord {
        TabRecord {
            worktree_scope: None,
            id: format!("ses_{id:026}"),
            run_generation: 1,
            parent_session_id: None,
            parent_host_id: None,
            agent_profile: None,
            space_cwd: None,
            last_cwd: None,
            name: None,
            title: String::new(),
            executor: ExecutorSpec::DefaultShell,
            pty_id: None,
            runtime: TabRuntimeState::StoppedAfterReboot,
            plugin_origin: None,
            resume: None,
        }
    }

    #[test]
    fn optional_plugin_origin_keeps_legacy_tab_wire_and_round_trips_both_origins() {
        let mut tab = sample_tab(1);
        let legacy = r#"{"id":"ses_00000000000000000000000001","run_generation":1,"title":"","executor":{"kind":"default_shell"},"runtime":{"state":"stopped_after_reboot"}}"#;
        assert_eq!(serde_json::to_string(&tab).unwrap(), legacy);
        assert_eq!(serde_json::from_str::<TabRecord>(legacy).unwrap(), tab);
        for origin in [
            json!({"kind": "reverse_rpc", "plugin_name": "demo", "source_digest": "digest"}),
            json!({"kind": "action_tui", "plugin_name": "demo", "source_digest": "digest",
                "action_id": "review", "mode": "overlay", "scope_tab_id": tab.id}),
        ] {
            tab.plugin_origin = Some(serde_json::from_value(origin.clone()).unwrap());
            let mut wire = json!(tab);
            assert_eq!(
                serde_json::from_value::<TabRecord>(wire.clone()).unwrap(),
                tab
            );
            assert_eq!(
                wire.as_object_mut().unwrap().remove("plugin_origin"),
                Some(origin)
            );
            assert_eq!(wire, serde_json::from_str::<Value>(legacy).unwrap());
        }
    }

    #[test]
    fn room_delete_wire_contract() {
        let params = serde_json::json!({
            "host_id": "host", "room_id": "rm_room", "request_id": "req",
            "expected_tab_ids": ["ses_1", "ses_2"],
        });
        let decoded: RoomDeleteParams = serde_json::from_value(params.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), params);
        let result = serde_json::json!({
            "room_id": "rm_room", "deleted": false, "closed_tab_ids": ["ses_1"],
            "failed_tabs": [{"tab_id": "ses_2", "error": "could not close"}],
            "descendants": [{"tab_id": "ses_3", "run_generation": 1,
                "status": "skipped", "skip_reason": "ancestor_failed"}],
        });
        let decoded: RoomDeleteResult = serde_json::from_value(result.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), result);
    }

    #[test]
    fn tab_close_cascade_wire_contract() {
        let params = json!({
            "host_id": "host",
            "parent": {"tab_id": "ses_00000000000000000000000001", "run_generation": 1},
            "request_id": "cascade-1"
        });
        let decoded: TabCloseCascadeParams = serde_json::from_value(params.clone()).unwrap();
        assert_eq!(json!(decoded), params);

        let result = json!({
            "removed_room": true,
            "descendants": [
                {"tab_id": "ses_00000000000000000000000002", "run_generation": 2, "status": "ended"},
                {"tab_id": "ses_00000000000000000000000003", "run_generation": 3, "status": "skipped", "skip_reason": "ancestor_failed"}
            ]
        });
        let decoded: TabCloseCascadeResult = serde_json::from_value(result.clone()).unwrap();
        assert_eq!(json!(decoded), result);
        assert_eq!(json!(CascadeSkipReason::Busy), "busy");
        assert_eq!(json!(CascadeSkipReason::AlreadyEnded), "already_ended");
    }

    #[test]
    fn create_name_wire_compatibility() {
        fn check<T: serde::de::DeserializeOwned + Serialize>(mut wire: Value, strict: bool) {
            for (input, expected) in [
                (None, None),
                (Some(Value::Null), None),
                (Some(json!("한글 alias")), Some(json!("한글 alias"))),
                (Some(json!("")), Some(json!(""))),
            ] {
                if let Some(name) = input {
                    wire["name"] = name;
                }
                let params: T = serde_json::from_value(wire.clone()).unwrap();
                assert_eq!(json!(params).get("name"), expected.as_ref());
            }
            wire["unknown"] = json!(true);
            assert_eq!(serde_json::from_value::<T>(wire.clone()).is_err(), strict);
            wire.as_object_mut().unwrap().remove("unknown");
            wire["name"] = json!(123);
            assert!(serde_json::from_value::<T>(wire).is_err());
        }

        check::<TabCreateParams>(json!({"cols": 80, "rows": 24}), true);
        check::<SessionCreateParams>(json!({"session_token": "test-token"}), false);
    }

    #[test]
    fn tab_name_is_optional_in_v2_catalog_records() {
        let mut tab = sample_tab(1);
        let legacy = serde_json::to_value(&tab).unwrap();
        assert!(legacy.get("name").is_none());
        assert_eq!(serde_json::from_value::<TabRecord>(legacy).unwrap(), tab);
        tab.name = Some("한글 alias".into());
        let named = serde_json::to_value(&tab).unwrap();
        assert_eq!(named["name"], "한글 alias");
        assert_eq!(serde_json::from_value::<TabRecord>(named).unwrap(), tab);
    }

    #[test]
    fn layout_splits_prunes_and_reconciles_in_group_order() {
        let [a, b, c, d, e] = [1, 2, 3, 4, 5].map(sample_tab);
        let leaf = |tab: &TabRecord| PaneNode::leaf(tab.id.clone());
        let mut layout = RoomLayout::default_for_tabs(&[a.clone(), b.clone()]);
        assert!(layout.is_trivial_single_leaves());
        assert!(
            !layout
                .split_leaf("missing", SplitAxis::Horizontal, c.id.clone(), 5000)
                .unwrap()
        );
        assert!(
            layout
                .split_leaf(&a.id, SplitAxis::Horizontal, c.id.clone(), 5000)
                .unwrap()
        );
        assert!(
            layout
                .split_leaf(&c.id, SplitAxis::Vertical, d.id.clone(), 6000)
                .unwrap()
        );
        layout
            .validate_for_tabs(&[a.clone(), b.clone(), c.clone(), d.clone()])
            .unwrap();
        let mut ids = Vec::new();
        layout.groups[0].leaf_ids(&mut ids);
        assert_eq!(ids, [a.id.as_str(), c.id.as_str(), d.id.as_str()]);
        assert!(!layout.unsplit_tab(&b.id));
        assert!(layout.unsplit_tab(&c.id));
        assert!(!layout.is_trivial_single_leaves());
        assert_eq!(layout.groups[1..], [leaf(&c), leaf(&b)]);
        assert!(layout.remove_tab(&d.id));
        assert!(!layout.remove_tab(&d.id));
        assert_eq!(layout.groups, [leaf(&a), leaf(&c), leaf(&b)]);
        layout.reconcile(&[e.id.clone(), a.id.clone(), b.id.clone()]);
        assert_eq!(layout.groups, [leaf(&a), leaf(&b), leaf(&e)]);
        layout.validate_for_tabs(&[a, b, e]).unwrap();
    }

    #[test]
    fn layout_enforces_split_depth_and_ratio_bounds() {
        let mut tabs = (0..=MAX_SPLIT_DEPTH as u64 + 1)
            .map(sample_tab)
            .collect::<Vec<_>>();
        let extra = tabs.pop().unwrap();
        let mut layout = RoomLayout::default_for_tabs(&tabs[..1]);
        let anchor = &tabs[0].id;
        for (tab, ratio) in tabs[1..]
            .iter()
            .zip([MIN_SPLIT_RATIO_BP, MAX_SPLIT_RATIO_BP].into_iter().cycle())
        {
            assert!(
                layout
                    .split_leaf(anchor, SplitAxis::Horizontal, tab.id.clone(), ratio)
                    .unwrap()
            );
        }
        layout.validate_for_tabs(&tabs).unwrap();
        assert!(
            layout
                .split_leaf(anchor, SplitAxis::Horizontal, extra.id.clone(), 5000)
                .is_err()
        );
        for ratio in [MIN_SPLIT_RATIO_BP - 1, MAX_SPLIT_RATIO_BP + 1] {
            let mut leaf = PaneNode::leaf(anchor.clone());
            assert!(
                leaf.split_leaf(anchor, SplitAxis::Vertical, extra.id.clone(), ratio)
                    .is_err()
            );
            assert_eq!(leaf, PaneNode::leaf(anchor.clone()));

            let mut invalid = layout.clone();
            let PaneNode::Split { ratio_bp, .. } = &mut invalid.groups[0] else {
                unreachable!()
            };
            *ratio_bp = ratio;
            assert!(
                invalid
                    .validate_for_tabs(&tabs)
                    .unwrap_err()
                    .contains("ratio")
            );
        }
        layout.groups = vec![PaneNode::Split {
            axis: SplitAxis::Horizontal,
            ratio_bp: 5000,
            first: Box::new(layout.groups.remove(0)),
            second: Box::new(PaneNode::leaf(extra.id.clone())),
        }];
        tabs.push(extra);
        assert!(
            layout
                .validate_for_tabs(&tabs)
                .unwrap_err()
                .contains("depth")
        );
    }

    #[test]
    fn layout_must_partition_room_tabs() {
        let tabs = [sample_tab(1), sample_tab(2)];
        let layout = RoomLayout::default_for_tabs(&tabs);
        for groups in [
            vec![],
            vec![layout.groups[0].clone()],
            vec![layout.groups[0].clone(), layout.groups[0].clone()],
            vec![layout.groups[0].clone(), PaneNode::leaf(sample_tab(3).id)],
        ] {
            assert!(RoomLayout { groups }.validate_for_tabs(&tabs).is_err());
        }
        assert!(
            layout
                .validate_for_tabs(&[tabs[0].clone(), tabs[0].clone()])
                .is_err()
        );
    }

    #[test]
    fn room_icon_wire_patches_and_legacy_rename() {
        fn round_trip<T: serde::de::DeserializeOwned + Serialize>(wire: Value) -> T {
            let value: T = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(json!(value), wire);
            value
        }

        let room_id = "rm_00000000000000000000000001";
        let omitted = round_trip::<RoomUpdateParams>(json!({"room_id": room_id}));
        assert_eq!((omitted.name, omitted.icon), (None, None));
        let explicit_null: RoomUpdateParams = serde_json::from_value(json!({
            "room_id": room_id, "name": null, "icon": null
        }))
        .unwrap();
        assert_eq!(json!(explicit_null), json!({"room_id": room_id}));
        let keep = round_trip::<RoomUpdateParams>(json!({
            "room_id": room_id, "name": {"op":"keep"}, "icon": {"op":"keep"}
        }));
        assert_eq!(keep.name, Some(RoomNamePatch::Keep));
        assert_eq!(keep.icon, Some(RoomIconPatch::Keep));
        let clear = round_trip::<RoomUpdateParams>(json!({
            "room_id": room_id, "name": {"op":"set"}, "icon": {"op":"clear"}
        }));
        assert_eq!(clear.name, Some(RoomNamePatch::Set { name: None }));
        assert_eq!(clear.icon, Some(RoomIconPatch::Clear));
        let set = round_trip::<RoomUpdateParams>(json!({
            "room_id": room_id, "name": {"op":"set", "name":"프로젝트"},
            "icon": {"op":"set", "mime":"image/png", "data_b64":"YQ=="}
        }));
        assert!(matches!(set.icon, Some(RoomIconPatch::Set { .. })));
        for bad in [
            json!({"room_id": room_id, "path":"icon.png"}),
            json!({"room_id": room_id, "icon":{"op":"replace"}}),
            json!({"room_id": room_id, "icon":{"op":"set", "mime":"image/png"}}),
            json!({"room_id": room_id, "name":{"op":"clear"}}),
        ] {
            assert!(serde_json::from_value::<RoomUpdateParams>(bad).is_err());
        }
        for wire in [
            json!({"room_id": room_id}),
            json!({"room_id": room_id, "name": "new"}),
        ] {
            round_trip::<RoomRenameParams>(wire);
        }
        let hash = "a".repeat(64);
        round_trip::<RoomIconGetParams>(json!({"room_id": room_id, "sha256": hash}));
        assert!(serde_json::from_value::<RoomIconGetParams>(json!({
            "room_id": room_id, "sha256": hash, "url":"unexpected"
        })).is_err());
        let icon = json!({"sha256": hash, "mime":"image/png", "width":1, "height":256, "bytes":72});
        round_trip::<RoomIconGetResult>(json!({"icon": icon, "data_b64":"YQ=="}));
        let mut invalid_icon = icon.clone();
        invalid_icon["path"] = json!("unexpected");
        assert!(serde_json::from_value::<RoomIconMeta>(invalid_icon).is_err());
        let room = json!({
            "id": room_id, "kind":"standard", "visibility":"visible",
            "auto_name":"folder", "tabs":[], "icon":icon,
        });
        let result = round_trip::<RoomUpdateResult>(json!({"room":room, "catalog_seq":9}));
        assert_eq!(result.catalog_seq, 9);
        assert!(serde_json::from_value::<RoomUpdateResult>(json!({"room":room})).is_err());
        #[derive(Deserialize)]
        struct LegacyRoom {
            id: RoomId,
        }
        assert_eq!(
            serde_json::from_value::<LegacyRoom>(room).unwrap().id,
            room_id
        );
    }

    #[test]
    fn room_icon_catalog_metadata_bounds_and_visibility() {
        let mut wire = json!({
            "schema_version":2, "host_id":"host-1",
            "rooms":[{
                "id":"rm_00000000000000000000000001", "kind":"standard", "visibility":"visible",
                "auto_name":"folder", "tabs":[sample_tab(1)],
            }],
        });
        let validate = |value: &Value| Catalog::from_json_bytes(&serde_json::to_vec(value).unwrap());
        let legacy = validate(&wire).unwrap();
        assert_eq!(legacy.rooms[0].icon, None);
        assert_eq!(json!(legacy), wire);
        let icon = json!({"sha256": "a".repeat(64), "mime":"image/png", "width":1, "height":256, "bytes":131072});
        wire["rooms"][0]["icon"] = icon.clone();
        assert_eq!(json!(validate(&wire).unwrap()), wire);
        for (field, bad) in [
            ("sha256", json!("a".repeat(63))),
            ("sha256", json!("A".repeat(64))),
            ("sha256", json!("é".repeat(32))),
            ("mime", json!("image/jpeg")),
            ("width", json!(0)),
            ("width", json!(257)),
            ("height", json!(0)),
            ("height", json!(257)),
            ("bytes", json!(0)),
            ("bytes", json!(131073)),
        ] {
            let mut bad_wire = wire.clone();
            bad_wire["rooms"][0]["icon"][field] = bad;
            assert!(validate(&bad_wire).is_err(), "{field}");
        }
        wire["rooms"][0] = json!({
            "id":"rm_bg_host1", "kind":"background", "visibility":"hidden", "auto_name":"Background", "tabs":[],
        });
        assert!(validate(&wire).is_ok());
        wire["rooms"][0]["icon"] = icon;
        assert!(validate(&wire).is_err());
    }

    #[test]
    fn room_icon_catalog_is_v2_compatible_and_validates_metadata() {
        #[derive(Deserialize)]
        struct LegacyRoom {
            id: RoomId,
            kind: RoomKind,
            visibility: RoomVisibility,
            name: Option<String>,
            auto_name: String,
            tabs: Vec<TabRecord>,
            layout: Option<RoomLayout>,
        }

        let mut wire = json!({
            "schema_version": 2, "host_id": "test", "rooms": [{
                "id": "rm_00000000000000000000000001", "kind": "standard",
                "visibility": "visible", "auto_name": "room", "tabs": [sample_tab(1)]
            }]
        });
        let from_wire =
            |value: &Value| Catalog::from_json_bytes(&serde_json::to_vec(value).unwrap());
        let legacy = from_wire(&wire).unwrap();
        assert_eq!(legacy.rooms[0].icon, None);
        assert_eq!(json!(legacy), wire);

        let meta = json!({
            "sha256": "a0".repeat(32), "mime": "image/png", "width": 1, "height": 256, "bytes": 131072
        });
        wire["rooms"][0]["icon"] = meta.clone();
        let updated = from_wire(&wire).unwrap();
        assert_eq!(json!(updated), wire);
        let old: LegacyRoom = serde_json::from_value(wire["rooms"][0].clone()).unwrap();
        let room = &legacy.rooms[0];
        assert_eq!(old.id, room.id);
        assert_eq!(old.kind, room.kind);
        assert_eq!(old.visibility, room.visibility);
        assert_eq!(old.name, room.name);
        assert_eq!(old.auto_name, room.auto_name);
        assert_eq!(old.tabs, room.tabs);
        assert_eq!(old.layout, room.layout);

        for (field, value) in [
            ("sha256", json!("A".repeat(64))),
            ("sha256", json!("a".repeat(63))),
            ("sha256", json!(format!("{}g", "a".repeat(63)))),
            ("mime", json!("image/jpeg")),
            ("width", json!(0)),
            ("height", json!(0)),
            ("width", json!(257)),
            ("height", json!(257)),
            ("bytes", json!(0)),
            ("bytes", json!(131073)),
            ("data_b64", json!("AA==")),
        ] {
            wire["rooms"][0]["icon"][field] = value;
            assert!(from_wire(&wire).is_err(), "{field}");
            wire["rooms"][0]["icon"] = meta.clone();
        }
        let background = &mut wire["rooms"][0];
        background["id"] = json!("rm_bg_test");
        background["kind"] = json!("background");
        background["visibility"] = json!("hidden");
        assert!(from_wire(&wire).is_err());
        wire["rooms"][0].as_object_mut().unwrap().remove("icon");
        from_wire(&wire).unwrap();
    }

    #[test]
    fn room_icon_rpc_wire_keeps_omission_set_and_clear_distinct() {
        const ROOM: &str = "rm_00000000000000000000000001";
        fn round_trip<T: serde::de::DeserializeOwned + Serialize>(value: Value) -> T {
            let result = serde_json::from_value::<T>(value.clone()).unwrap();
            assert_eq!(json!(result), value);
            result
        }

        let omitted = round_trip::<RoomUpdateParams>(json!({"room_id": ROOM}));
        assert_eq!((omitted.name, omitted.icon), (None, None));
        let kept = round_trip::<RoomUpdateParams>(json!({
            "room_id": ROOM, "name": {"op": "keep"}, "icon": {"op": "keep"}
        }));
        assert_eq!(kept.name, Some(RoomNamePatch::Keep));
        assert_eq!(kept.icon, Some(RoomIconPatch::Keep));

        let name_only = round_trip::<RoomUpdateParams>(json!({
            "room_id": ROOM, "name": {"op": "set", "name": "new"}
        }));
        assert_eq!(name_only.icon, None);
        let clear = round_trip::<RoomUpdateParams>(json!({
            "room_id": ROOM, "name": {"op": "set"}, "icon": {"op": "clear"}
        }));
        assert_eq!(clear.name, Some(RoomNamePatch::Set { name: None }));
        assert_eq!(clear.icon, Some(RoomIconPatch::Clear));
        let icon_only = round_trip::<RoomUpdateParams>(json!({
            "room_id": ROOM, "icon": {"op": "set", "mime": "image/png", "data_b64": "AA=="}
        }));
        assert_eq!(icon_only.name, None);
        assert!(matches!(icon_only.icon, Some(RoomIconPatch::Set { .. })));

        let legacy = round_trip::<RoomRenameParams>(json!({"room_id": ROOM, "name": "new"}));
        assert_eq!(legacy.name.as_deref(), Some("new"));
        round_trip::<RoomRenameParams>(json!({"room_id": ROOM}));
        for invalid in [
            json!({"icon": {"op": "clear"}}),
            json!({"room_id": ROOM, "session_token": "not accepted"}),
            json!({"room_id": ROOM, "icon": {"op": "unknown"}}),
            json!({"room_id": ROOM, "icon": {"op": "set", "mime": "image/png"}}),
            json!({"room_id": ROOM, "name": {"op": "clear"}}),
        ] {
            assert!(serde_json::from_value::<RoomUpdateParams>(invalid).is_err());
        }

        let hash = "a".repeat(64);
        let meta =
            json!({"sha256": hash, "mime": "image/png", "width": 1, "height": 1, "bytes": 70});
        let get = json!({"room_id": ROOM, "sha256": hash});
        round_trip::<RoomIconGetParams>(get.clone());
        let reply = json!({"icon": meta, "data_b64": "AA=="});
        round_trip::<RoomIconGetResult>(reply.clone());
        let ack = json!({"room": {
            "id": ROOM, "kind": "standard", "visibility": "visible", "auto_name": "room",
            "icon": meta, "tabs": []
        }, "catalog_seq": 1});
        round_trip::<RoomUpdateResult>(ack.clone());

        let mut unknown_get = get;
        unknown_get["path"] = json!("logo.png");
        let mut unknown_reply = reply;
        unknown_reply["path"] = json!("logo.png");
        let mut unknown_ack = ack;
        unknown_ack["icon"] = meta;
        assert!(serde_json::from_value::<RoomIconGetParams>(unknown_get).is_err());
        assert!(serde_json::from_value::<RoomIconGetResult>(unknown_reply).is_err());
        assert!(serde_json::from_value::<RoomUpdateResult>(unknown_ack).is_err());
        assert!(serde_json::from_value::<RoomIconGetParams>(json!({"room_id": ROOM})).is_err());
    }

    #[test]
    fn validates_catalog_constraints_and_rejects_corruption() {
        let mut cat = Catalog::empty("host-1");
        cat.rooms.push(RoomRecord {
            repo: None,
            id: "rm_00000000000000000000000001".into(),
            kind: RoomKind::Standard,
            visibility: RoomVisibility::Visible,
            name: Some("작업".into()),
            auto_name: "룸 1".into(),
            tabs: vec![sample_tab(1)],
            layout: None,
            icon: None,
        });
        let bytes = serde_json::to_vec(&cat).unwrap();
        assert!(json!(cat)["rooms"][0].get("layout").is_none());
        assert_eq!(Catalog::from_json_bytes(&bytes).unwrap(), cat);

        let mut invalid_layout = cat.clone();
        invalid_layout.rooms[0].layout = Some(RoomLayout { groups: vec![] });
        assert!(invalid_layout.validate().is_err());

        // Unsupported schema version
        let mut bad = cat.clone();
        bad.schema_version = 99;
        assert!(bad.validate().is_err());

        // Duplicate tab ID
        let mut dup = cat.clone();
        dup.rooms[0].tabs.push(sample_tab(1));
        assert!(dup.validate().is_err());

        let mut duplicate_room = cat.clone();
        let mut room = cat.rooms[0].clone();
        room.tabs = vec![sample_tab(2)];
        duplicate_room.rooms.push(room);
        assert!(duplicate_room.validate().is_err());

        let mut bad_id = cat.clone();
        bad_id.rooms[0].id = "rm_bg_host1".into();
        assert!(bad_id.validate().is_err());
        bad_id.rooms[0].id = cat.rooms[0].id.clone();
        bad_id.rooms[0].tabs[0].id = "ses_foo".into();
        assert!(bad_id.validate().is_err());
    }
}
