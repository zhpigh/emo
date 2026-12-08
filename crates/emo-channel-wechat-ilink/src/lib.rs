//! Official Tencent WeChat iLink/ClawBot channel.
//!
//! This adapter uses only the HTTPS JSON iLink bot API on the fixed official
//! host. Authorization is an explicit owner action: either the owner scans the
//! official QR code that the daemon fetches over local IPC (`emo wechat
//! login`, see [`login`]), or supplies the token and user id through the
//! daemon environment. In both routes the token lives only in daemon memory
//! and never crosses IPC. The daemon never drives WeChat UI, follows a login
//! redirect off the official host, auto-refreshes an expired QR, stores a QR
//! image, persists credentials, or assumes group-chat semantics. Inbound
//! content is opaque data and is never logged or treated as instructions.

pub mod channel;
pub mod config;
pub mod login;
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
