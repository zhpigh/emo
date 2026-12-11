pub mod config;
pub mod contacts_avatar;
pub mod discovery;
pub mod imap;
pub mod local_mail;
pub mod mime;
pub mod protocol;
pub mod smtp;
pub mod tls;

pub use config::{AuthMode, EmailConfig, EmailMode, ReconnectBudgetConfig};
pub use discovery::{
    DiscoveryResult, DiscoverySource, MailEndpoint, ProviderId, ProviderProfile, SecurityMode,
    discover_email, discover_email_with_dns, infer_provider_from_mx_records, parse_srv_endpoint,
};
pub use local_mail::{LocalMailAdapter, LocalMailDetection, LocalMailKind, detect_local_mail};
pub use protocol::run_protocol;
