//! Official Matrix Client-Server API adapter.
//!
//! The adapter uses an owner-supplied access token and HTTPS homeserver, starts
//! outbound `/sync` long-polling only from [`emo_core::Channel::connect`], and keeps message
//! bodies and credentials in memory only. File/attachment operations are
//! deliberately disabled.

pub mod channel;
pub mod config;
pub mod transport;

pub use channel::MatrixChannel;
pub use config::{
    ENV_ACCESS_TOKEN, ENV_HOMESERVER, ENV_ROOMS, ENV_SEND_ENABLED, ENV_SEND_ROOMS, MatrixConfig,
};
pub use transport::{MatrixTransport, TransportError};

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<MatrixChannel>>> {
    config::MatrixConfig::from_env()?
        .map(MatrixChannel::new)
        .transpose()
}
