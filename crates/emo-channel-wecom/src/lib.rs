//! WeCom Intelligent Bot (企业微信智能机器人) adapter using only the official
//! long-connection API.
//!
//! The daemon opens a single outbound WSS connection to
//! `wss://openws.work.weixin.qq.com` after it owns the exclusive per-home lock.
//! There is no callback URL, public address, relay, or WeChat personal-account
//! protocol. Messages, events, and replies share that one socket.
//!
//! [`from_env`] performs no network I/O. Plaintext content is held only in
//! memory for the lifetime of an `InboundMessage`; envelopes, logs, and IPC
//! metadata carry identifiers only.
//!
//! Unverified: no real WeCom tenant was used, so console eligibility, exact
//! error codes, and quota enforcement still need tenant confirmation.

mod channel;
pub mod config;
pub mod gateway;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{MAX_MARKDOWN_BYTES, REPLY_WINDOW, WecomChannel, parse_callback};
pub use config::{DEFAULT_WS_URL, WecomConfig};
pub use gateway::{
    EVENT_QUEUE_CAPACITY, GatewayCommand, GatewayEvent, WecomGatewayConnector, WecomGatewaySession,
    WecomStreamEvent, WssGatewayConnector, run_gateway,
};
pub use transport::{Destination, GatewayTransport, SendTarget, WecomTransport, parse_destination};

/// Build the WeCom channel when both credentials are present.
///
/// No network request is made here. The subscribe handshake starts from
/// [`Channel::connect`], after the daemon has acquired its exclusive lock.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = WecomConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(WecomChannel::new(config)?))
}

#[cfg(test)]
mod tests;
