pub mod browser;
pub mod cdp;
pub mod common;
pub mod config;
pub mod desktop;
pub mod protocol;
pub mod whatsapp;

pub use config::{WhatsAppMode, WhatsAppWebConfig};
pub use desktop::{DesktopProbeSummary, probe_local_desktop, probe_or_auto_launch_desktop};
pub use protocol::run_protocol;
