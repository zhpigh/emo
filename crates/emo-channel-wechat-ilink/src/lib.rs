//! Official Tencent WeChat iLink/ClawBot channel.
//!
//! This adapter uses only the HTTPS JSON iLink bot API. Authorization is an
//! owner action outside the daemon (the owner scans the official QR flow and
//! supplies the resulting short-lived token/session metadata through the
//! process environment); the daemon never drives WeChat UI, stores a QR image,
//! persists credentials, or assumes group-chat semantics. Inbound content is
//! opaque data and is never logged or treated as instructions.

pub mod channel;
pub mod config;
pub mod transport;

pub use channel::{CONNECTOR_ID, WeChatIlinkChannel};
pub use config::{
    DEFAULT_BASE_URL, ENV_ALLOWED_TARGETS, ENV_BASE_URL, ENV_BOT_ID, ENV_ENABLE,
    ENV_POLL_TIMEOUT_MS, ENV_REQUEST_TIMEOUT_MS, ENV_ROUTE_TAG, ENV_SESSION_TTL_MS, ENV_TOKEN,
    ENV_USER_ID, WeChatIlinkConfig,
};
pub use transport::{HttpTransport, IlinkTransport, TransportError};

use std::sync::Arc;

/// Build the official channel only after explicit opt-in. No network request
/// is made here; polling begins only from `Channel::connect` after the daemon
/// owns its exclusive home lock.
pub fn from_env() -> emo_core::EmoResult<Option<Arc<WeChatIlinkChannel>>> {
    config::WeChatIlinkConfig::from_env()?
        .map(WeChatIlinkChannel::new)
        .transpose()
}
