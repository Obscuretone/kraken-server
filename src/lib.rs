//! The shared Kraken engine, provider adapters and persistent state.

mod claude_access;
pub mod claude_store;
pub mod chat_control;
pub mod client_protocol;
pub mod communication_log;
pub mod cloud;
pub mod cloud_inventory;
pub mod codex_handoff_store;
pub mod desktop_bridge;
#[cfg(feature = "owner-link")]
pub mod device_access;
pub mod profile_sync;
pub mod engine;
pub mod git_view;
pub mod handoff;
pub mod mcp_elicitation;
pub mod managed_jobs;
pub mod managed_file_edits;
#[cfg(feature = "owner-link")]
pub mod owner_link;
mod owner_terminal;
pub mod projects;
pub mod providers;
pub mod quota;
pub mod schedules;
pub mod shell_codec;
pub mod shell_highlight;
pub mod skill_library;
pub mod sync_engine;
#[cfg(feature = "viewer-wire")]
pub mod sync_proto;
pub mod transcript;
pub mod workspace_file;
