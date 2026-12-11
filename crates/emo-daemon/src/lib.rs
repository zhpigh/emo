//! Resident emo v2 daemon: owns exclusive `$EMO_HOME` lock, private Unix socket
//! with per-start capability token, out-of-process stdio NDJSON plugin host,
//! in-memory ring + approvals + Stage 2 sessions, and metadata-only `facts.db`.
//!
//! Zero channel SDK crates are linked here.

pub mod client;
pub mod mobile_transport;
pub mod pairing;
pub mod paths;
pub mod plugin_host;
pub mod plugin_mgmt;
pub mod qr;
pub mod secrets;
pub mod server;

pub use client::{IpcClient, IpcSession};
pub use mobile_transport::{
    DEFAULT_MOBILE_BIND, DesktopEncryptedSession, EncryptedFrame, FrameDirection,
    MOBILE_TRANSPORT_AAD, MobileListenerStatus,
};
pub use pairing::{
    ConsumedPairingSession, DEFAULT_PAIRING_ENDPOINT, DEFAULT_PAIRING_TTL_MS, PairingManager,
    PairingSessionOffer, compute_key_fingerprint, decode_base64url_nopad, encode_base64url_nopad,
};
pub use paths::{DaemonMeta, EmoHome, compute_file_sha256, current_exe_sha256};
pub use plugin_host::{PluginAuthResponse, PluginHost};
pub use plugin_mgmt::{
    disable_plugin, enable_plugin, install_plugin, list_installed_plugins, load_plugin_dir,
    remove_plugin,
};
pub use qr::{RenderedQr, render_qr};
pub use secrets::{
    clear_plugin_secrets, inspect_plugin_secrets, load_plugin_secrets, secret_file_path,
    set_plugin_secrets,
};
pub use server::{DaemonConfig, current_process_rss_kb, read_process_rss_kb, run_daemon};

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
    #[error("invalid input: {0}")]
    InvalidInput(String),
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
