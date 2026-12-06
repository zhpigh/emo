//! Official Viber Bot API outbound-only adapter.
//!
//! Viber inbound normally requires a public HTTPS webhook. Public ingress is
//! paused, so this crate provides no listener, tunnel, proxy, relay, callback
//! parser, or simulated receive. Item 42 remains incomplete until an
//! owner-approved inbound path exists.

mod channel;
mod config;
mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoResult};

pub use channel::ViberChannel;
pub use config::{
    ENV_ALLOWED_RECEIVERS, ENV_BOT_TOKEN, ENV_SENDER_NAME, MAX_RECEIVER_BYTES, MAX_RECEIVERS,
    MAX_SENDER_CHARS, ViberConfig, parse_allowed_receivers, validate_receiver,
};
pub use transport::{
    HttpTransport, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, MAX_TEXT_CHARS, TransportError,
    ViberTransport, parse_api_response,
};

/// Construct from environment without network I/O. Partial configuration fails.
pub fn from_env() -> EmoResult<Option<Arc<dyn Channel>>> {
    let Some(config) = ViberConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(ViberChannel::new(config)?))
}
