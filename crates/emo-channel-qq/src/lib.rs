//! QQ Bot adapter using only the official QQ Bot (QQ 机器人) API v2.
//!
//! Inbound events arrive over the official WebSocket gateway. The daemon
//! connects outbound; there is no webhook URL, public address, or relay.
//! Outbound text, media, and attachment downloads use the official HTTPS
//! OpenAPI. No unofficial personal-account protocol is implemented.
//!
//! [`from_env`] performs no network I/O. The daemon opens the gateway through
//! [`Channel::connect`] only after it owns the exclusive per-home lock.

mod channel;
pub mod config;
pub mod gateway;
pub mod token;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{QqChannel, parse_event, parse_rfc3339_millis, safe_file_name};
pub use config::QqConfig;
pub use gateway::{
    GatewayEvent, HttpGatewayConnector, QqGatewayConnector, QqGatewaySession, QqStreamEvent,
    ResumeState, run_gateway,
};
pub use transport::{Destination, HttpTransport, QqTransport, parse_destination};

/// Build the QQ Bot channel when credentials are present.
///
/// No network request is made here. Gateway registration starts from
/// [`Channel::connect`], after the daemon has acquired its exclusive lock.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = QqConfig::from_env()? else {
        return Ok(None);
    };
    let transport = Arc::new(HttpTransport::new(config.clone())?);
    Ok(Some(QqChannel::new(config, transport)?))
}

#[cfg(test)]
mod tests;
