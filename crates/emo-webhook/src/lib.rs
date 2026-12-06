//! Unified private Unix-socket Webhook ingress and connection capability model.
//!
//! This crate contains no platform sending adapter and no disk spool. Platform
//! adapters verify untouched request bytes and produce memory-only events. The
//! daemon may register official adapters such as Instagram only behind its
//! private Unix socket and explicit owner configuration. The domestic readiness
//! model remains internal-only and marks production ingress paused.

pub mod config;
pub mod domestic;
pub mod model;
pub mod queue;
pub mod registry;
pub mod server;
pub mod signature;

pub use config::{WebhookConfig, WebhookListenerConfig};
pub use domestic::{
    DOMESTIC_CHANNELS, DOMESTIC_PRODUCTION_INGRESS, DomesticChannelState, OwnerAuthorization,
    ProductionIngress,
};
pub use model::{
    AckResponse, CapabilityManifest, ConnectionDiagnostic, ConnectionProfile, ConnectionReasonCode,
    ConnectionStatus, ContentScope, IngressConfig, PermissionManifest, RawWebhookRequest,
    VerifiedRequest, WebhookAdapter, WebhookCapability, WebhookEnvelope, WebhookEvent,
    WebhookReject, is_known_product_channel, opaque_ref,
};
pub use queue::{
    BoundedDedup, DedupConfig, EventAcceptance, EventQueue, PendingWebhookEvent, QueuePushError,
};
pub use registry::{ENV_CONNECTIONS_JSON, WebhookRegistry};
pub use server::WebhookServer;
pub use signature::{verify_hmac_sha256_hex, verify_hmac_sha256_raw, verify_timestamp};
