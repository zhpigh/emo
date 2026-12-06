//! Internal IMAP/SMTP transport seams for the unified `email` channel.
//!
//! Production sessions use verified implicit TLS only. Mocks remain available
//! for deterministic tests. Protocol failures never include server text,
//! addresses, credentials, or MIME bytes.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult, SecretBytes};

use crate::model::RawEnvelope;

/// Authentication material, held only in daemon-process memory.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthCredentials {
    /// OAuth2 access token supplied at session start.
    OAuth2(SecretBytes),
    /// Owner-provisioned app password; never an account's primary password.
    AppPassword(SecretBytes),
}

impl fmt::Debug for AuthCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(match self {
            Self::OAuth2(_) => "OAuth2",
            Self::AppPassword(_) => "AppPassword",
        })
        .field("value", &"<redacted>")
        .finish()
    }
}

impl AuthCredentials {
    pub fn as_secret(&self) -> &SecretBytes {
        match self {
            Self::OAuth2(secret) | Self::AppPassword(secret) => secret,
        }
    }
}

/// Endpoint policy. TLS is mandatory; there is no cleartext fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub implicit_tls: bool,
}

impl Endpoint {
    pub fn validate(&self) -> EmoResult<()> {
        if self.host.is_empty() {
            return Err(EmoError::InvalidInput(
                "mail endpoint host must not be empty".into(),
            ));
        }
        if !self.implicit_tls || !matches!(self.port, 465 | 993) || self.port == 0 {
            return Err(EmoError::InvalidInput(
                "mail endpoint requires implicit TLS on port 465 or 993".into(),
            ));
        }
        Ok(())
    }
}

/// One poll cycle's result. A connection may report `idle_supported` so the
/// session owner can prefer IDLE and fall back to bounded polling.
pub(crate) const MAX_MESSAGES_PER_POLL: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollResult {
    pub uidvalidity: u64,
    pub envelopes: Vec<RawEnvelope>,
    /// UIDs for which the server gave a deterministic per-message FETCH rejection.
    /// Transport/protocol failures remain errors and do not advance the cursor.
    pub failed_uids: Vec<u64>,
    /// Highest UID covered by the completed search page. The channel advances
    /// to this cursor even when the page is sparse, duplicates are present, or
    /// UIDNEXT reports a smaller server UID space.
    pub search_cursor: u64,
    /// True when the bounded search window was full and another page may exist.
    pub backlog_remaining: bool,
    pub idle_supported: bool,
}

/// Inbound IMAP session. Implementations must use BODY.PEEK, never mark
/// messages as seen, and keep raw MIME bytes internal to the call.
#[async_trait]
pub trait ImapSession: Send {
    async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()>;
    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>>;
    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult>;
    /// Fetch one message by UID without setting \Seen.
    async fn fetch_peek(&mut self, folder: &str, uid: u64) -> EmoResult<RawEnvelope>;
    async fn idle(&mut self, folder: &str, timeout: Duration) -> EmoResult<bool>;
    /// Optional cooperative cancellation handle for a real IDLE. Owners should
    /// obtain it before awaiting `idle`, then select it against shutdown.
    fn idle_control(&self) -> Option<Box<dyn IdleControl>> {
        None
    }
    async fn logout(&mut self) -> EmoResult<()>;
}

/// Cancels an in-progress IDLE with DONE, allowing a clean tagged response.
/// Dropping the idle future instead closes the TLS connection on drop.
#[async_trait]
pub trait IdleControl: Send + Sync {
    async fn cancel(&self) -> EmoResult<()>;
}

/// Connector that opens a new session per folder/account.
#[async_trait]
pub trait ImapConnector: Send + Sync {
    async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>>;
}

/// Outbound SMTP submission session.
#[async_trait]
pub trait SmtpSession: Send {
    async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()>;
    /// Submit a fully built RFC 5322 message. `recipients` is the explicit
    /// envelope list (To + Cc + Bcc); recipients are never parsed from MIME.
    async fn submit(
        &mut self,
        message: &SecretBytes,
        envelope_sender: &str,
        recipients: &[String],
    ) -> EmoResult<String>;
    async fn quit(&mut self) -> EmoResult<()>;
}

#[async_trait]
pub trait SmtpConnector: Send + Sync {
    async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn SmtpSession>>;
}

mod imap;
pub mod oauth;
mod smtp;
mod tls;
mod wire;

pub use imap::{TlsImapConnector, TlsImapSession};
pub use oauth::{
    EnvOAuthTokenProvider, OAuthTokenProvider, StaticOAuthTokenProvider, validate_imap_username,
    validate_oauth_token_url, validate_smtp_username,
};
pub use smtp::{TlsSmtpConnector, TlsSmtpSession};

#[cfg(test)]
mod tests;

/// Mock sessions are intentionally in-memory and credential-free.
pub mod mock {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::model::RawEnvelope;

    #[derive(Debug, Clone, Default)]
    pub struct MockImapState {
        pub folders: BTreeMap<String, Vec<RawEnvelope>>,
        pub uidvalidity: u64,
        pub idle_supported: bool,
        pub peek_calls: usize,
        pub seen_calls: usize,
        /// Deterministic per-UID FETCH rejections for poison-message regressions.
        pub fetch_failures: BTreeSet<u64>,
        pub fetch_failure_calls: usize,
    }

    #[derive(Clone)]
    pub struct MockImapSession {
        pub state: Arc<Mutex<MockImapState>>,
        selected: Option<String>,
    }

    impl MockImapSession {
        pub fn new(state: Arc<Mutex<MockImapState>>) -> Self {
            Self {
                state,
                selected: None,
            }
        }
    }

    #[async_trait]
    impl ImapSession for MockImapSession {
        async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()> {
            if credentials.as_secret().is_empty() {
                return Err(EmoError::Channel("email auth failed".into()));
            }
            Ok(())
        }

        async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
            let state = self.state.lock().unwrap();
            if !state.folders.contains_key(folder) {
                return Ok(None);
            }
            self.selected = Some(folder.to_owned());
            Ok(Some(state.uidvalidity))
        }

        async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
            if since_uid > u32::MAX as u64 {
                return Err(EmoError::InvalidInput("email IMAP UID is invalid".into()));
            }
            let mut state = self.state.lock().unwrap();
            let Some(messages) = state.folders.get(folder) else {
                return Ok(PollResult {
                    uidvalidity: state.uidvalidity,
                    envelopes: Vec::new(),
                    failed_uids: Vec::new(),
                    search_cursor: since_uid,
                    backlog_remaining: false,
                    idle_supported: state.idle_supported,
                });
            };
            let snapshot_upper = messages
                .iter()
                .map(|message| message.uid)
                .filter(|uid| *uid > 0 && *uid <= u32::MAX as u64)
                .max()
                .unwrap_or_default();
            let (search_cursor, mut envelopes) = if since_uid >= snapshot_upper {
                (since_uid, Vec::new())
            } else {
                let start = since_uid + 1;
                let end = start
                    .saturating_add(MAX_MESSAGES_PER_POLL as u64 - 1)
                    .min(snapshot_upper);
                let envelopes = messages
                    .iter()
                    .filter(|message| message.uid >= start && message.uid <= end)
                    .cloned()
                    .collect();
                (end, envelopes)
            };
            let failed_uids = envelopes
                .iter()
                .map(|message| message.uid)
                .filter(|uid| state.fetch_failures.contains(uid))
                .collect::<Vec<_>>();
            state.fetch_failure_calls += failed_uids.len();
            envelopes.retain(|message| !state.fetch_failures.contains(&message.uid));
            envelopes.sort_by_key(|message| message.uid);
            envelopes.dedup_by_key(|message| message.uid);
            Ok(PollResult {
                uidvalidity: state.uidvalidity,
                envelopes,
                failed_uids,
                search_cursor,
                backlog_remaining: search_cursor < snapshot_upper,
                idle_supported: state.idle_supported,
            })
        }

        async fn fetch_peek(&mut self, folder: &str, uid: u64) -> EmoResult<RawEnvelope> {
            let mut state = self.state.lock().unwrap();
            let envelope = state
                .folders
                .get(folder)
                .and_then(|messages| messages.iter().find(|message| message.uid == uid))
                .cloned()
                .ok_or(EmoError::NotFound)?;
            state.peek_calls += 1;
            Ok(envelope)
        }

        async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
            Ok(self.state.lock().unwrap().idle_supported)
        }

        async fn logout(&mut self) -> EmoResult<()> {
            self.selected = None;
            Ok(())
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct MockImapConnector {
        pub state: Arc<Mutex<MockImapState>>,
    }

    #[async_trait]
    impl ImapConnector for MockImapConnector {
        async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
            Ok(Box::new(MockImapSession::new(Arc::clone(&self.state))))
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct MockSmtpState {
        pub submissions: Vec<SecretBytes>,
        pub fail: bool,
    }

    #[derive(Clone)]
    pub struct MockSmtpSession {
        pub state: Arc<Mutex<MockSmtpState>>,
    }

    #[async_trait]
    impl SmtpSession for MockSmtpSession {
        async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()> {
            if self.state.lock().unwrap().fail || credentials.as_secret().is_empty() {
                return Err(EmoError::Channel("email SMTP auth failed".into()));
            }
            Ok(())
        }

        async fn submit(
            &mut self,
            message: &SecretBytes,
            _envelope_sender: &str,
            _recipients: &[String],
        ) -> EmoResult<String> {
            if self.state.lock().unwrap().fail {
                return Err(EmoError::Channel("email SMTP submit failed".into()));
            }
            self.state.lock().unwrap().submissions.push(message.clone());
            Ok(format!(
                "smtp-{}",
                self.state.lock().unwrap().submissions.len()
            ))
        }

        async fn quit(&mut self) -> EmoResult<()> {
            Ok(())
        }
    }

    #[derive(Debug, Clone, Default)]
    pub struct MockSmtpConnector {
        pub state: Arc<Mutex<MockSmtpState>>,
    }

    #[async_trait]
    impl SmtpConnector for MockSmtpConnector {
        async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn SmtpSession>> {
            Ok(Box::new(MockSmtpSession {
                state: Arc::clone(&self.state),
            }))
        }
    }
}
