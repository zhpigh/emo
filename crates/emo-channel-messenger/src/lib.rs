//! Official Messenger Platform Send API adapter for the safe outbound slice.
//!
//! This crate implements authenticated text sends only. Messenger receive is
//! deliberately unavailable: the normal Meta webhook requires public HTTPS
//! ingress, while this project currently pauses public listeners, tunnels, VPS
//! proxies, and cloud relays. No inbound event is fabricated or persisted.
//!
//! [`from_env`] performs no network I/O. The daemon calls [`Channel::connect`]
//! only after acquiring its exclusive per-home lock. Plaintext message bodies
//! remain in memory, and diagnostics never contain credentials or identifiers.

mod channel;
pub mod config;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{MessengerChannel, parse_psid_target};
pub use config::{
    API_BASE, ENV_ALLOWED_PSIDS, ENV_PAGE_ACCESS_TOKEN, ENV_PAGE_ID, ENV_SEND_AUTHORIZED,
    MessengerConfig, MessengerReadiness, RECEIVE_REASON_CODE,
};
pub use transport::{MAX_RESPONSE_BYTES, MessengerTransport, TransportError};

/// Build the Messenger channel when any Messenger setting is present. Partial
/// configuration, missing authorization, and an empty recipient allowlist fail
/// closed. This function is deliberately network-free.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = MessengerConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(MessengerChannel::new(config)?))
}

#[cfg(test)]
mod tests;
