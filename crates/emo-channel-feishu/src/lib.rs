//! Feishu/Lark self-built app adapter.
//!
//! Inbound events arrive over the official long-connection WebSocket protocol
//! (no public callback URL). All network code is behind [`FeishuTransport`] so
//! parsing, filtering, send, and download are testable with recorded fixtures
//! and a mock transport.
//!
//! Required owner-supplied environment variables are documented in
//! `docs/subsystems/emo-channel-feishu.md` and in [`config`].

mod channel;
pub mod config;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{FeishuChannel, parse_event};
pub use config::FeishuConfig;
pub use transport::{FeishuTransport, HttpTransport};

/// Build the Feishu channel when credentials are present.
///
/// This function performs no network I/O. The daemon starts the long
/// connection through [`Channel::connect`] only after it owns the exclusive
/// per-home lock, so a losing second daemon cannot displace the resident one.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = FeishuConfig::from_env()? else {
        return Ok(None);
    };
    let transport = Arc::new(HttpTransport::new(config.clone())?);
    Ok(Some(FeishuChannel::new(config, transport)?))
}

#[cfg(test)]
mod tests;
