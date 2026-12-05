//! Official Telegram Bot API adapter using outbound `getUpdates` long polling.
//!
//! No webhook, public callback, personal-account API, or message persistence is
//! implemented. [`from_env`] performs no network I/O; the daemon calls
//! [`Channel::connect`] only after acquiring its exclusive per-home lock.
//! Plaintext bodies live only in memory and token-bearing URLs never reach logs.
//!
//! Real-bot behavior has not been verified with an owner-supplied token.

mod channel;
pub mod config;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{
    ChatTarget, EVENT_QUEUE_CAPACITY, SEEN_CAPACITY, TelegramChannel, parse_chat_id,
    parse_chat_target, parse_message_ref, parse_update, run_poll_loop,
};
pub use config::{ENV_BOT_TOKEN, TelegramConfig};
pub use transport::{
    LONG_POLL_SECONDS, MAX_TEXT_CHARS, TelegramTransport, TransportError, parse_api_response,
};

/// Build the Telegram channel when `EMO_TELEGRAM_BOT_TOKEN` is present.
/// This is deliberately network-free.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = TelegramConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(TelegramChannel::new(config)?))
}

#[cfg(test)]
mod tests;
