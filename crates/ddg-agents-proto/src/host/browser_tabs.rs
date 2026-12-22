use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const FEATURE_BROWSER_TABS_V1: &str = "browser_tabs_v1";
pub const BROWSER_TABS_LIST: &str = "host.browser_tabs_list";
pub const BROWSER_TABS_SAVE: &str = "host.browser_tabs_save";
pub const MAX_BROWSER_TABS: usize = 64;
pub const MAX_BROWSER_TAB_ID_BYTES: usize = 128;
pub const MAX_BROWSER_HISTORY: usize = 64;
pub const MAX_BROWSER_URL_BYTES: usize = 4096;
pub const MAX_BROWSER_TABS_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserTabLocation {
    ThisDevice,
    Host,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserTab {
    #[schemars(length(min = 1, max = MAX_BROWSER_TAB_ID_BYTES))]
    pub id: String,
    pub location: BrowserTabLocation,
    /// Nonsecret profile reference, not a path or browser credentials.
    #[schemars(length(min = 1, max = MAX_BROWSER_TAB_ID_BYTES))]
    pub profile: String,
    #[schemars(length(max = MAX_BROWSER_HISTORY))]
    pub history: Vec<String>,
    /// Zero-based position in history, or zero when history is empty.
    pub index: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserTabsListParams {
    pub room_id: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserTabsSaveParams {
    pub room_id: String,
    pub revision: u64,
    #[schemars(length(max = MAX_BROWSER_TABS))]
    pub tabs: Vec<BrowserTab>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserTabsState {
    pub revision: u64,
    #[schemars(length(max = MAX_BROWSER_TABS))]
    pub tabs: Vec<BrowserTab>,
}
