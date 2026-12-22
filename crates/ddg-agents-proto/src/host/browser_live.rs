use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FEATURE_BROWSER_LIVE_V1: &str = "browser_live_v1";
pub const FEATURE_BROWSER_LIVE_ANNOTATION_V1: &str = "browser_live_annotation_v1";
pub const FEATURE_BROWSER_LIVE_OBSERVATION_V1: &str = "browser_live_observation_v1";
pub const BROWSER_LIVE: &str = "host.browser_live";
pub const BROWSER_LIVE_AGENT: &str = "host.browser_live_agent";

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct BrowserLiveParams {
    pub room_id: String,
    pub tab_id: String,
    #[serde(flatten)]
    pub op: BrowserLiveOp,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserLiveOp {
    Attach,
    Detach,
    Close,
    User,
    Private,
    Agent {
        session_id: String,
        run_generation: u64,
    },
    Arm {
        session_id: String,
        run_generation: u64,
        this_device: bool,
        resume_url: Option<String>,
    },
    Disarm,
    View {
        view: Value,
    },
    Annotation {
        session_id: String,
        run_generation: u64,
        foreground_pid: u32,
        capture_id: u64,
        action: Value,
    },
    Offer,
    Answer {
        sdp: String,
    },
    Stop,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserLiveMode {
    User,
    Private,
    Agent,
    Armed,
    Detached,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub struct BrowserLiveReply {
    pub mode: BrowserLiveMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserLiveAgentParams {
    pub room_id: String,
    pub tab_id: String,
    pub session_token: String,
    pub action: BrowserLiveAgentAction,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserLiveAgentAction {
    Probe,
    Navigate { url: String },
    Click { x: f32, y: f32 },
    Text { text: String },
    Key { key: String },
    Scroll { dx: i32, dy: i32 },
    Screenshot,
    Dom { #[serde(default, skip_serializing_if = "Option::is_none")] selector: Option<String> },
    Css { selector: String },
}

impl BrowserLiveAgentAction {
    pub fn observation(&self) -> Option<super::BrowserAgentRequest> {
        use super::BrowserAgentRequest;
        match self {
            Self::Screenshot => Some(BrowserAgentRequest::Screenshot {}),
            Self::Dom { selector } => Some(BrowserAgentRequest::Dom { selector: selector.clone() }),
            Self::Css { selector } => Some(BrowserAgentRequest::Css { selector: selector.clone() }),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum BrowserLiveAgentReply {
    Probe {
        origin: Option<String>,
        width: u32,
        height: u32,
    },
    Applied {
        applied: bool,
    },
    Observation {
        result: Value,
    },
}
