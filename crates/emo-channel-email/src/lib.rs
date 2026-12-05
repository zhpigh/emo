//! Unified `email` channel for emo.
//!
//! Exactly one user-visible channel id (`email` / 邮件). Providers, mailboxes,
//! and identities are internal account configuration, never channel instances.
//! IMAP/SMTP sessions are injected through traits; all first-version tests use
//! in-memory mocks, and no body, MIME byte, attachment byte, token, or secret
//! is written to disk or logs.

mod channel;
pub mod config;
pub mod model;
pub mod transport;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{
    CHANNEL_ID, DISPLAY_NAME, EmailChannel, confirmation_token, encode_conversation,
};
pub use config::{
    ENV_ACCOUNTS, ENV_ALLOW_ATTACHMENTS, ENV_ALLOW_BCC, ENV_CONFIRM_TTL, ENV_POLL_MS, EmailConfig,
};
pub use model::{
    ConfirmationDigest, EmailMessageMetadata, EmailSendRequest, RawEnvelope, sanitize_name,
};
pub use transport::{
    AuthCredentials, Endpoint, ImapConnector, ImapSession, PollResult, SmtpConnector, SmtpSession,
    mock,
};

/// Build the single email channel from environment configuration. No network
/// request is made here; `Channel::connect` starts the poller after the daemon
/// owns its exclusive per-home lock.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = EmailConfig::from_env()? else {
        return Ok(None);
    };
    Ok(Some(EmailChannel::new(config)?))
}

#[cfg(test)]
mod tests;
