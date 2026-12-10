//! Official WhatsApp Business Platform Cloud API adapter.
//!
//! Outbound text remains explicitly authorized by the exact recipient allowlist.
//! Inbound delivery is accepted only through the shared private Unix webhook
//! ingress after an owner-operated HTTPS gateway forwards the untouched request.
//! This crate never opens a public listener, relay, tunnel, or cloud endpoint.

pub mod channel;
pub mod config;
pub mod contacts;
pub mod inbound;
pub mod transport;

pub use channel::WhatsAppChannel;
pub use config::{
    DEFAULT_GRAPH_VERSION, ENV_ACCESS_TOKEN, ENV_ALLOWED_RECIPIENTS, ENV_GRAPH_VERSION,
    ENV_PHONE_NUMBER_ID, ENV_SEND_AUTHORIZED, ENV_VERIFY_TOKEN, WhatsAppConfig,
};
pub use contacts::{CONTACT_TTL, CUSTOMER_SERVICE_WINDOW_MS, ContactRegistry, ContactResolution};
pub use inbound::{WhatsAppWebhookAdapter, contact_ref};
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
