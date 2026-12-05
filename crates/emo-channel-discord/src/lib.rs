//! Discord adapter using only the official Bot Gateway and REST APIs.
//!
//! One daemon-owned outbound WebSocket receives guild and DM text messages;
//! REST sends replies or new text. There is no personal-account access,
//! webhook listener, public relay, telemetry, or message persistence.
//!
//! [`from_env`] performs no network I/O. The daemon opens the gateway through
//! [`Channel::connect`] only after it owns the exclusive per-home lock.

mod channel;
pub mod config;
pub mod gateway;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{DiscordChannel, parse_message};
pub use config::{BASE_INTENTS, DiscordConfig, MESSAGE_CONTENT_INTENT};
pub use gateway::{
    DiscordGatewayConnector, DiscordGatewaySession, DiscordStreamEvent, GatewayConnectError,
    GatewayEvent, HttpGatewayConnector, ResumeState, connect_session, run_gateway,
};
pub use transport::{DiscordTransport, HttpTransport, parse_destination};

/// Build the Discord channel when `EMO_DISCORD_BOT_TOKEN` is present.
/// No network request is made here.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = DiscordConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(DiscordChannel::new(config)?))
}

#[cfg(test)]
mod tests;
