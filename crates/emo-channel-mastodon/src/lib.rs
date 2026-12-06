//! Official Mastodon adapter using bounded notification polling and status sends.
//!
//! The adapter uses only the owner-supplied instance's official HTTPS REST API.
//! It has no webhook, public listener, relay, desktop automation, or personal
//! account protocol. Bodies and credentials remain in memory and are never
//! logged or persisted. Real instance behavior has not been verified with live
//! credentials.

mod channel;
pub mod config;
pub mod normalize;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{
    EVENT_QUEUE_CAPACITY, MastodonChannel, SEEN_CAPACITY, parse_conversation,
    parse_message_reference,
};
pub use config::{
    DEFAULT_POLL_INTERVAL_MS, DEFAULT_VISIBILITY, ENV_ACCESS_TOKEN, ENV_ALLOW_SEND,
    ENV_ALLOWED_ACCOUNTS, ENV_BASE_URL, ENV_POLL_INTERVAL_MS, ENV_VISIBILITY, MAX_POLL_INTERVAL_MS,
    MIN_POLL_INTERVAL_MS, MastodonConfig,
};
pub use normalize::{
    MAX_TEXT_BYTES, MastodonNotification, NotificationPage, StatusVisibility, parse_notification,
    parse_notifications_response,
};
pub use transport::{
    MAX_RESPONSE_BYTES, MastodonTransport, TransportError, parse_notifications_bytes,
};

/// Build the Mastodon channel when any Mastodon configuration is present.
/// Construction performs no network I/O.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = MastodonConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(MastodonChannel::new(config)?))
}

#[cfg(test)]
mod tests;
