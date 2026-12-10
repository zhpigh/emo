pub mod config;
pub mod discovery;
pub mod imap;
pub mod mime;
pub mod protocol;
pub mod smtp;
pub mod tls;

pub use config::{AuthMode, EmailConfig, ReconnectBudgetConfig};
pub use discovery::{
    DiscoveryResult, DiscoverySource, MailEndpoint, ProviderId, ProviderProfile, SecurityMode,
    discover_email,
};
pub use protocol::run_protocol;
