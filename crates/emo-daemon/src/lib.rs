//! Resident emo v2 daemon: owns exclusive `$EMO_HOME` lock, private Unix socket
//! with per-start capability token, out-of-process stdio NDJSON plugin host,
//! in-memory ring + approvals + Stage 2 sessions, and metadata-only `facts.db`.
//!
//! Zero channel SDK crates are linked here.

pub mod client;
pub mod paths;
pub mod plugin_host;
pub mod plugin_mgmt;
pub mod server;

pub use client::{IpcClient, IpcSession};
pub use paths::EmoHome;
pub use plugin_mgmt::{
    disable_plugin, enable_plugin, install_plugin, list_installed_plugins, remove_plugin,
};
pub use server::{DaemonConfig, run_daemon};

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store error: {0}")]
    Store(#[from] emo_store::StoreError),
    #[error("protocol error: {0}")]
    Proto(#[from] emo_proto::ProtoError),
    #[error("core error: {0}")]
    Core(#[from] emo_core::CoreError),
    #[error("daemon already running for this EMO_HOME")]
    AlreadyRunning,
    #[error("daemon is not running (socket not found at {0})")]
    NotRunning(String),
    #[error("unauthorized IPC request")]
    Unauthorized,
    #[error("plugin error: {0}")]
    Plugin(String),
    #[error("IPC error ({code}): {message}")]
    Ipc { code: String, message: String },
    #[error("timeout waiting for response")]
    Timeout,
}
