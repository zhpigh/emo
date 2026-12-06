//! Official LINE Messaging API outbound-only slice.
//!
//! LINE inbound requires a public HTTPS webhook. Public ingress and cloud relays
//! are paused by owner policy, so this crate never listens, never receives, and
//! never turns a local fixture into a claim of platform connectivity.

mod channel;
mod config;
mod transport;

pub use channel::{LineCapabilityState, LineChannel, LineReadiness, parse_target};
pub use config::{
    LINE_ACCESS_TOKEN_ENV, LINE_CHANNEL_SECRET_ENV, LineConfig, validate_credentials,
};
pub use transport::{
    HTTP_REQUEST_TIMEOUT, HttpTransport, LineTransport, PushRequest, ReplyRequest, TransportError,
};

use std::sync::Arc;

use emo_core::EmoResult;

/// Construct a LINE channel from environment-variable references only.
///
/// Returning `None` means no LINE configuration is present. Push requires the
/// channel access token; the channel secret is optional until an inbound path is
/// approved. Invalid values fail closed without appearing in diagnostics.
pub fn from_env() -> EmoResult<Option<Arc<LineChannel>>> {
    let Some(config) = LineConfig::from_env()? else {
        return Ok(None);
    };
    LineChannel::new(config).map(Some)
}
