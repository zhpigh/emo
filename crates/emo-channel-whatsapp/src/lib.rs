//! Official WhatsApp Business Platform Cloud API outbound adapter.
//!
//! Only explicitly authorized text sends are implemented. Inbound delivery is
//! fail-closed because production WhatsApp webhooks require a public HTTPS
//! callback and the owner has paused public ingress and all cloud relays. No
//! listener, tunnel, relay, polling, personal-account protocol, or simulated
//! receive path is provided.

pub mod channel;
pub mod config;
pub mod transport;

pub use channel::WhatsAppChannel;
pub use config::{
    DEFAULT_GRAPH_VERSION, ENV_ACCESS_TOKEN, ENV_ALLOWED_RECIPIENTS, ENV_GRAPH_VERSION,
    ENV_PHONE_NUMBER_ID, ENV_SEND_AUTHORIZED, WhatsAppConfig,
};
pub use transport::{TransportError, WhatsAppTransport};

/// Construct an offline channel from the environment, if configured.
///
/// Configuration parsing performs no network I/O. The daemon calls
/// [`emo_core::Channel::connect`] only after it owns the exclusive home lock.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<WhatsAppChannel>>> {
    config::WhatsAppConfig::from_env()?
        .map(WhatsAppChannel::new)
        .transpose()
}
