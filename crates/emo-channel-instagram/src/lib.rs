//! Official Instagram Messaging API adapter.
//!
//! Outbound sends support an Instagram professional account linked to a Facebook
//! Page through Facebook Login for Business and a Page access token. Text,
//! validated reply-to, and explicitly authorized memory-only attachment sends use
//! Meta's fixed Graph API origin and require a non-empty IGSID allowlist plus
//! explicit owner send authorization.
//!
//! Inbound is disabled unless the owner supplies an app secret, verify token,
//! and exact professional-account ids. The adapter verifies Meta challenges and
//! raw-body HMAC-SHA256 signatures, then normalizes documented DM events into the
//! core model. Ingestion uses the daemon's existing private Unix-socket webhook
//! service; this crate never opens a public listener, tunnel, relay, polling
//! connection, personal-account automation path, or unofficial protocol. Public
//! webhook ingress remains owner-controlled and is not enabled by this crate.
//!
//! Message bodies and attachment bytes exist only in memory and are never logged
//! or persisted. Construction from the environment performs no network I/O.

pub mod channel;
pub mod config;
pub mod identifier;
pub mod inbound;
pub mod transport;
pub mod webhook;

pub use channel::{
    ATTACHMENT_DOWNLOAD_BLOCKER, INBOUND_BLOCKER, INGRESS_BLOCKER, InstagramChannel,
    InstagramReadiness, parse_destination,
};
pub use config::{
    DEFAULT_DEDUP_CAPACITY, DEFAULT_DEDUP_TTL, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_TIMESTAMP_SKEW,
    DEFAULT_QUEUE_CAPACITY, ENV_ACCESS_TOKEN, ENV_ALLOWED_RECIPIENTS, ENV_APP_SECRET,
    ENV_ATTACHMENT_RECEIVE_AUTHORIZED, ENV_ATTACHMENT_SEND_AUTHORIZED, ENV_DEDUP_CAPACITY,
    ENV_DEDUP_TTL_SECONDS, ENV_INBOUND_ACCOUNT_IDS, ENV_INBOUND_ENABLED, ENV_INGRESS_CONFIGURED,
    ENV_MAX_ATTACHMENT_BYTES, ENV_MAX_BODY_BYTES, ENV_MAX_TIMESTAMP_SKEW_SECONDS, ENV_PAGE_ID,
    ENV_QUEUE_CAPACITY, ENV_SEND_AUTHORIZED, ENV_VERIFY_TOKEN, InstagramConfig,
    InstagramInboundConfig, MAX_INBOUND_ACCOUNTS, normalize_account_id, normalize_page_id,
    normalize_recipient_id, parse_allowed_recipients,
};
pub use transport::{
    API_BASE, API_VERSION, HttpTransport, InstagramTransport, MAX_RESPONSE_BYTES, MAX_TEXT_BYTES,
    TransportError,
};
pub use webhook::register_webhook;

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<InstagramChannel>>> {
    config::InstagramConfig::from_env()?
        .map(InstagramChannel::new)
        .transpose()
}
