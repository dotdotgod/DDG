//! Shared wire framing, JSON-RPC 2.0 messages, minimal `ddg-terminal-server`
//! and `ddg-host` contracts, plugin extension types, and OpenRPC schema
//! generation for DDG Agents.

pub mod app;
pub mod frame;
pub mod holder;
pub mod host;
pub mod id;
pub mod openrpc;
pub mod plugin;
pub mod process_name;
pub mod room_icon;
pub mod rpc;
pub mod terminal;

pub use host::FEATURE_AGENT_RESUME_V1;

/// The only executable basenames permitted in preset detection.
pub const BUILTIN_AGENT_PRESET_BINS: [&str; 5] = ["pi", "agy", "codex", "opencode", "claude"];
