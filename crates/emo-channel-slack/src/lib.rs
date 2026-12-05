//! Official Slack Socket Mode receive adapter and Web API sender.
//!
//! Configuration reads environment variables only. Network connections start
//! from [`Channel::connect`], after the daemon owns its exclusive home lock.

pub mod channel;
pub mod config;
pub mod gateway;
pub mod transport;

pub use channel::{SlackChannel, parse_event};
pub use config::{ENV_APP_TOKEN, ENV_BOT_TOKEN, SlackConfig};
pub use gateway::{AppsNetConnector, SlackConnector, SlackFrame, SlackSocketSession};
pub use transport::{Destination, HttpTransport, SlackTransport, parse_destination};

/// Construct an offline channel from the environment, if configured.
pub fn from_env() -> emo_core::EmoResult<Option<std::sync::Arc<SlackChannel>>> {
    config::from_env()?.map(SlackChannel::new).transpose()
}
