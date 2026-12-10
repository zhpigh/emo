//! Official WeChat Customer Service (微信客服) adapter.
//!
//! This is the per-person WeChat channel: it reads, in real time, the chat
//! messages of *different* people and lets the AI send a message to a *chosen*
//! person. The Tencent iLink/ClawBot path binds one bot identity and
//! therefore cannot do that; 微信客服 is the only official Tencent path that
//! can.
//!
//! The official contract has three parts:
//!
//! 1. **Inbound trigger.** WeChat Customer Service POSTs a signed, encrypted
//!    event callback to an owner-operated public HTTPS gateway, which
//!    forwards the untouched request to emo's private local Unix ingress
//!    (`emo-webhook`). The callback body carries no message text.
//! 2. **Inbound fetch.** `POST /cgi-bin/kf/sync_msg` returns the messages of
//!    one customer-service account. Each entry carries `external_userid`,
//!    which is the per-person identifier.
//! 3. **Outbound.** `POST /cgi-bin/kf/send_msg` sends a text message to one
//!    chosen person, addressed by `open_kfid` plus `external_userid`.
//!
//! The official limits are encoded, not merely documented: a customer message
//! may only be answered within 48 hours of that customer's last write, and at
//! most 5 messages per `(open_kfid, external_userid)` session. The quota is
//! enforced fail-closed before any request is made.
//!
//! The AI addresses a person by an opaque per-person ref derived from
//! `external_userid`; the raw identifier never leaves the daemon process.
//!
//! emo itself never listens on a public TCP port, never runs a relay, a
//! tunnel, or a VPS, and is never auto-started behind a gateway. The public
//! HTTPS entry point is the owner's.
//!
//! Unverified: no real WeChat Customer Service tenant has been used, so the
//! live round trip, the exact console configuration, and the platform's own
//! error behaviour still need owner evidence.

pub mod channel;
pub mod config;
pub mod crypto;
pub mod identity;
pub mod runtime;
pub mod state;
pub mod transport;
pub mod webhook;
pub mod xml;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{APPROVAL_CAPACITY, APPROVAL_TTL, WeChatKfChannel};
pub use config::{
    ENV_CALLBACK_TOKEN, ENV_CORP_ID, ENV_CORP_SECRET, ENV_ENCODING_AES_KEY, ENV_OPEN_KF_ID,
    WeChatKfConfig,
};
pub use identity::{CUSTOMER_MESSAGE_QUOTA, CUSTOMER_WINDOW_MS, PersonRegistry, SendRefusal};
pub use runtime::{DEFAULT_CONNECTION_ID, MAX_PULL_PAGES, WeChatKfRuntime};
pub use state::{CHANNEL_ID, DISPLAY_NAME, KfState};
pub use transport::{SyncedMessage, SyncedPage, TransportError, WeChatKfTransport};
pub use webhook::{KfCallbackEvent, WeChatKfWebhookAdapter, register};

/// Build the WeChat Customer Service channel when the official configuration
/// is complete.
///
/// No network request is made here. The daemon calls [`Channel::connect`]
/// only after it owns the exclusive per-home lock.
///
/// The callback half of the connection is built by [`WeChatKfRuntime`], which
/// shares the transport and the state with the channel this function returns.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = WeChatKfConfig::from_env()? else {
        return Ok(None);
    };
    let runtime = WeChatKfRuntime::new(config, runtime::DEFAULT_CONNECTION_ID)?;
    let parts = runtime
        .parts()
        .ok_or_else(|| EmoError::Channel("WeChat Customer Service runtime is empty".into()))?;
    Ok(Some(WeChatKfRuntime::channel(&parts)?))
}

/// Install the official configuration of one connection into its runtime.
///
/// The daemon calls this from the channel factory, which runs while the
/// daemon owns the exclusive home lock. It returns `false` when the channel is
/// not configured, so the daemon leaves the channel out of its channel set
/// rather than reporting a configured-but-empty channel.
///
/// No network request is made here.
pub fn install_from_env(runtime: &Arc<WeChatKfRuntime>) -> Result<bool, EmoError> {
    let Some(config) = WeChatKfConfig::from_env()? else {
        return Ok(false);
    };
    let transport = Arc::new(transport::HttpTransport::new(&config)?);
    let parts = WeChatKfRuntime::build_parts(config, transport, runtime.connection_id())?;
    runtime.install(parts);
    Ok(true)
}
