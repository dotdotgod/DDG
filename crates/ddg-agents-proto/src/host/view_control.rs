//! Local Host-mediated Native view controls. Browser IDs name Native views, not PTYs.

use super::{ExecutorSpec, MAX_SPLIT_RATIO_BP, MIN_SPLIT_RATIO_BP, SplitAxis};
use crate::rpc::RpcError;
use serde::{Deserialize, Serialize};

pub const FEATURE_VIEW_CONTROL_V1: &str = "view_control_v1";
pub const FEATURE_VIEW_PLACEMENT_V2: &str = "view_placement_v2";
pub const VIEW_CONTROL_RUN_V2: &str = "host.view_control_run_v2";
pub const VIEW_CHILD_CREATE: &str = "host.view_child_create";
pub const VIEW_CONTROL_READY: &str = "host.view_control_ready";
pub const VIEW_CONTROL_RUN: &str = "host.view_control_run";
pub const VIEW_CONTROL_CLAIM: &str = "host.view_control_claim";
pub const VIEW_CONTROL_ACK: &str = "host.view_control_ack";
pub const VIEW_CONTROL_PENDING: &str = "host.view_control_pending";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewLayout {
    Single,
    Tab,
    Modal,
    Split { axis: SplitAxis, ratio_bp: u16 },
    Background,
}

impl ViewLayout {
    pub fn valid(self) -> bool {
        match self {
            Self::Split { ratio_bp, .. } => {
                (MIN_SPLIT_RATIO_BP..=MAX_SPLIT_RATIO_BP).contains(&ratio_bp)
            }
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewCommand {
    Create {
        parent: Option<String>,
        url: Option<String>,
        layout: ViewLayout,
    },
    List,
    Focus {
        id: String,
    },
    Layout {
        id: String,
        layout: ViewLayout,
    },
    Background {
        id: String,
    },
    Close {
        id: String,
    },
}

impl ViewCommand {
    pub fn session_target(&self) -> Option<&str> {
        match self {
            Self::Create { parent, .. } => parent.as_deref(),
            Self::List => None,
            Self::Focus { id }
            | Self::Layout { id, .. }
            | Self::Background { id }
            | Self::Close { id } => (!id.starts_with(crate::id::BROWSER_PREFIX)).then_some(id),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewControlParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
    pub command: ViewCommand,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewChildCreateParams {
    pub session_token: String,
    pub layout: ViewLayout,
    pub cwd: Option<String>,
    pub name: Option<String>,
    pub agent_profile: Option<String>,
    pub executor: ExecutorSpec,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewRun {
    pub session_id: String,
    pub run_generation: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ViewControlJob {
    pub command: ViewCommand,
    pub runs: Vec<ViewRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_catalog_seq: Option<u64>,
    /// Time left at claim, rounded down. Measure from before the claim send.
    pub ttl_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewControlTicket {
    pub conn_id: u64,
    pub request: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserViewInfo {
    pub id: String,
    pub parent: ViewRun,
    pub layout: ViewLayout,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ViewControlResult {
    Browser { browser: BrowserViewInfo },
    Browsers { browsers: Vec<BrowserViewInfo> },
    Changed { id: String },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewControlAck {
    pub ticket: ViewControlTicket,
    pub outcome: Result<ViewControlResult, RpcError>,
}
