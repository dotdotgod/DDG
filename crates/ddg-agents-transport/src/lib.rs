//! Client-side multi-host transport library for connecting to `ddg-host`
//! over local IPC or authenticated Cloud streams.

pub mod agent;
pub mod client;
pub mod dial;
pub mod local_update;
pub mod mesh;
pub mod mesh_operator;
pub mod presets;
pub mod profile;
pub mod programs;
pub mod quic_service;
pub mod service_bridge;

pub(crate) const AGENT_ACTIVITY_V1: &str = "agent_activity_v1";

pub use client::{
    BrowserParent, CatalogChange, CatalogSubscription, ConnectionState, HostClient, HostEvent,
    NativeConnection, PluginSubscription, PresetDetectError, PresetDetectOutcome, RelayStreamHandle, StreamError,
    TabStreamHandle,
};
pub use ddg_agents_update::progress::{
    BuildPhase, BuildStage, ByteProgressTracker, InstallProgress, InstallProgressDetail, InstallStep,
    TransferItem, canonical_platform_slug, format_bytes_human,
};
pub use dial::{
    DialError, DialErrorKind, DialPolicy, dial, dial_and_handshake,
    dial_with_policy, sanitize_dial_error,
};
pub use profile::{HostProfile, HostTransport, HostsConfig, split_safe_tokens};
