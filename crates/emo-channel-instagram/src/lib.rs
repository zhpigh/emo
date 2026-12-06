//! Official, outbound-only Instagram Messaging API adapter.
//!
//! This crate supports only an Instagram professional account linked to a
//! Facebook Page through Facebook Login for Business and a Page access token.
//! Text sends use Meta's fixed Graph API origin and require a non-empty IGSID
//! allowlist plus explicit owner send authorization. There is no public listener,
//! webhook, tunnel, relay, polling, personal-account automation, unofficial
//! protocol, or live authorization probe. Receive remains pending and fail-closed
//! until the owner approves an inbound path. Message bodies exist only in memory
//! and are never logged or persisted; construction from the environment performs
//! no network I/O.

pub mod channel;
pub mod config;
pub mod transport;

pub use channel::{INBOUND_BLOCKER, InstagramChannel, InstagramReadiness, parse_destination};
pub use config::{
    ENV_ACCESS_TOKEN, ENV_ALLOWED_RECIPIENTS, ENV_PAGE_ID, ENV_SEND_AUTHORIZED, InstagramConfig,
    normalize_page_id, normalize_recipient_id, parse_allowed_recipients,
};
pub use transport::{
    API_BASE, API_VERSION, HttpTransport, InstagramTransport, MAX_RESPONSE_BYTES, MAX_TEXT_BYTES,
    TransportError,
};

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<InstagramChannel>>> {
    config::InstagramConfig::from_env()?
        .map(InstagramChannel::new)
        .transpose()
}
