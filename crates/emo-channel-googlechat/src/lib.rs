//! Official Google Chat REST adapter.
//!
//! Service-account JWT authentication and outbound bounded polling start only
//! from [`Channel::connect`]. Message bodies exist only in memory and are never
//! logged or persisted. File/attachment operations are deliberately disabled.

pub mod auth;
pub mod channel;
pub mod config;
pub mod time;
pub mod transport;

pub use channel::GoogleChatChannel;
pub use config::{ENV_POLL_INTERVAL_MS, ENV_SERVICE_ACCOUNT_FILE, ENV_SPACES, GoogleChatConfig};
pub use transport::{GoogleChatTransport, HttpTransport, TransportError};

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<GoogleChatChannel>>> {
    config::GoogleChatConfig::from_env()?
        .map(GoogleChatChannel::new)
        .transpose()
}
