//! Client-side multi-host transport library for connecting to `ddg-host`
//! over local Unix sockets, OpenSSH, `docker exec -i`, or container SSHD.

pub mod agent;
pub mod client;
pub mod dial;
mod docker_bin;
pub mod install;
pub mod mesh;
pub mod mesh_operator;
pub mod presets;
pub mod profile;
pub mod programs;
pub mod remote_plugin;
pub mod remote_update;

pub(crate) const AGENT_ACTIVITY_V1: &str = "agent_activity_v1";

pub use client::{
    CatalogChange, CatalogSubscription, ConnectionState, HostClient, HostEvent,
    MessageStreamHandle, PluginSubscription, PresetDetectError, PresetDetectOutcome, RelayStreamHandle, StreamError,
    TabStreamHandle,
};
pub use ddg_agents_update::progress::{
    BuildPhase, BuildStage, ByteProgressTracker, InstallProgress, InstallProgressDetail, InstallStep,
    TransferItem, canonical_platform_slug, format_bytes_human,
};
pub use dial::{
    DialError, DialErrorKind, DialPolicy, classify_ssh_stderr, dial, dial_and_handshake,
    dial_with_policy, sanitize_dial_error,
};
pub use install::{
    RemoteInstallInfo, RemotePlatform, ResolvedBinaries, VerifiedDaemonPair,
    build_atomic_upload_script, default_dist_dir, install_remote_host,
    install_remote_host_with_progress, install_remote_host_with_resolver, parse_uname_output,
    resolve_or_build_binaries_with_progress,
};
pub use profile::{
    HostProfile, HostTransport, HostsConfig, discover_docker_containers, discover_ssh_config_hosts,
    parse_docker_input, parse_ssh_input, split_safe_tokens,
};
