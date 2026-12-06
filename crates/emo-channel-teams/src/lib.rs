//! Official Microsoft Teams ACS Socket Mode adapter (public preview).
//!
//! Configuration reads environment variables only. Outbound network connections
//! start from [`emo_core::Channel::connect`], after the daemon owns its exclusive
//! home lock. Message bodies remain in bounded memory and are never logged or stored.

mod auth;
mod channel;
mod config;
mod endpoint;
mod gateway;
mod protocol;
mod transport;

pub use channel::TeamsChannel;
pub use config::{
    ENV_CLIENT_ID, ENV_CLIENT_SECRET, ENV_REGION, ENV_TENANT_ID, ENV_TENANT_IN_PATH, TeamsConfig,
};
pub use gateway::{ConnectError, TeamsConnector, TeamsSocketSession};
pub use protocol::ActivityFrame;
pub use transport::{Destination, TeamsTransport, parse_destination};

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<TeamsChannel>>> {
    config::from_env()?.map(TeamsChannel::new).transpose()
}
