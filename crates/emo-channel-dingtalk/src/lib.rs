//! DingTalk robot adapter using Stream mode for inbound callbacks and the
//! OpenAPI for outbound sends.
//!
//! [`from_env`] performs no network I/O. The daemon opens the outbound stream
//! through [`Channel::connect`] only after it owns the exclusive per-home lock.

mod channel;
pub mod config;
pub mod stream;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{DingTalkChannel, parse_callback, safe_file_name};
pub use config::DingTalkConfig;
pub use stream::{DingTalkStreamConnector, DingTalkStreamSession, HttpStreamConnector};
pub use transport::{Destination, DingTalkTransport, HttpTransport, parse_destination};

/// Build the DingTalk channel when credentials are present.
///
/// No network request is made here. Stream registration starts from
/// [`Channel::connect`], after the daemon has acquired its exclusive lock.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = DingTalkConfig::from_env()? else {
        return Ok(None);
    };
    let transport = Arc::new(HttpTransport::new(config.clone())?);
    Ok(Some(DingTalkChannel::new(config, transport)?))
}

#[cfg(test)]
mod tests;
