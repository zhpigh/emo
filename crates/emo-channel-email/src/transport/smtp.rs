//! Verified-TLS SMTP submission with explicit envelope recipients.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use emo_core::{EmoError, EmoResult, SecretBytes};
use tokio::io::AsyncWriteExt;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use zeroize::Zeroizing;

use super::oauth::{ENV_SMTP_USERNAME, EnvOAuthTokenProvider, OAuthTokenProvider};
use super::wire::{self, SmtpResponse};
use crate::model::is_valid_address;
use crate::transport::{AuthCredentials, Endpoint, SmtpConnector, SmtpSession};

const MAX_MESSAGE_BYTES: usize = 25 * 1024 * 1024;
const MAX_RECIPIENTS: usize = 100;

#[derive(Clone)]
pub struct TlsSmtpConnector {
    username: Zeroizing<String>,
    oauth: Arc<dyn OAuthTokenProvider>,
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for TlsSmtpConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsSmtpConnector")
            .field("username", &"<redacted>")
            .field("oauth", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl TlsSmtpConnector {
    pub fn new(username: impl Into<String>) -> EmoResult<Self> {
        let username = Zeroizing::new(username.into());
        validate_username(&username)?;
        Ok(Self::with_wiping_username(
            username,
            Arc::new(EnvOAuthTokenProvider::from_env()?),
            super::tls::production_roots(),
        ))
    }

    pub fn with_oauth(
        username: impl Into<String>,
        oauth: Arc<dyn OAuthTokenProvider>,
    ) -> EmoResult<Self> {
        let username = Zeroizing::new(username.into());
        validate_username(&username)?;
        Ok(Self::with_wiping_username(
            username,
            oauth,
            super::tls::production_roots(),
        ))
    }

    pub fn with_oauth_and_roots(
        username: impl Into<String>,
        oauth: Arc<dyn OAuthTokenProvider>,
        roots: RootCertStore,
    ) -> Self {
        Self::with_wiping_username(Zeroizing::new(username.into()), oauth, roots)
    }

    fn with_wiping_username(
        username: Zeroizing<String>,
        oauth: Arc<dyn OAuthTokenProvider>,
        roots: RootCertStore,
    ) -> Self {
        Self {
            username,
            oauth,
            config: super::tls::client_config(roots),
        }
    }
}

impl TlsSmtpConnector {
    /// Fail-closed environment construction for production. Missing usernames
    /// and malformed selected OAuth settings are startup errors, not deferred
    /// authentication failures, and diagnostics contain no secret values.
    pub fn from_env(validate_oauth: bool) -> EmoResult<Self> {
        let username = super::oauth::optional_secret_env(ENV_SMTP_USERNAME)?
            .ok_or_else(|| EmoError::InvalidInput("email SMTP username is required".into()))?;
        validate_username(&username)?;
        let oauth = if validate_oauth {
            EnvOAuthTokenProvider::from_env()?
        } else {
            EnvOAuthTokenProvider::from_env().unwrap_or_else(|_| super::oauth::unavailable())
        };
        Ok(Self::with_wiping_username(
            username,
            Arc::new(oauth),
            super::tls::production_roots(),
        ))
    }
}

impl TlsSmtpConnector {
    #[cfg(test)]
    pub(super) async fn connect_test(
        &self,
        endpoint: &Endpoint,
    ) -> EmoResult<Box<dyn SmtpSession>> {
        self.open(endpoint, true).await
    }

    async fn open(&self, endpoint: &Endpoint, test: bool) -> EmoResult<Box<dyn SmtpSession>> {
        #[cfg(test)]
        let stream = if test {
            super::tls::connect_for_test(endpoint, Arc::clone(&self.config)).await?
        } else {
            super::tls::connect(endpoint, Arc::clone(&self.config)).await?
        };
        #[cfg(not(test))]
        let stream = {
            let _ = test;
            super::tls::connect(endpoint, Arc::clone(&self.config)).await?
        };
        let mut session = TlsSmtpSession {
            username: self.username.clone(),
            oauth: Arc::clone(&self.oauth),
            reader: wire::WipingReader::new(stream),
            authenticated: false,
            closed: false,
        };
        let greeting = super::tls::command_timeout(session.read_response()).await?;
        expect_smtp(&greeting, 220)?;
        Ok(Box::new(session))
    }
}

#[async_trait]
impl SmtpConnector for TlsSmtpConnector {
    async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn SmtpSession>> {
        self.open(endpoint, false).await
    }
}

pub struct TlsSmtpSession {
    username: Zeroizing<String>,
    oauth: Arc<dyn OAuthTokenProvider>,
    reader: wire::WipingReader<TlsStream<tokio::net::TcpStream>>,
    authenticated: bool,
    closed: bool,
}

impl TlsSmtpSession {
    fn ensure_open(&self) -> EmoResult<()> {
        if self.closed {
            Err(EmoError::Channel("email SMTP session is closed".into()))
        } else if !self.authenticated {
            Err(EmoError::Channel(
                "email SMTP session is not authenticated".into(),
            ))
        } else {
            Ok(())
        }
    }

    async fn command(&mut self, command: &str, expected: u16) -> EmoResult<SmtpResponse> {
        let line = Zeroizing::new(command.as_bytes().to_vec());
        let mut writer = &mut self.reader.get_mut();
        wire::write_line(&mut writer, line.as_slice())
            .await
            .map_err(|error| wire::map_wire(error, "SMTP command"))?;
        let response = self.read_response().await?;
        expect_smtp(&response, expected)?;
        Ok(response)
    }

    async fn read_response(&mut self) -> EmoResult<SmtpResponse> {
        super::tls::command_timeout(async {
            wire::read_smtp_response(&mut self.reader)
                .await
                .map_err(|error| wire::map_wire(error, "SMTP"))
        })
        .await
    }
}

#[async_trait]
impl SmtpSession for TlsSmtpSession {
    async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()> {
        if self.closed {
            return Err(EmoError::Channel("email SMTP session is closed".into()));
        }
        if self.authenticated {
            return Ok(());
        }
        let ehlo = self.command("EHLO localhost", 250).await?;
        let capabilities = parse_capabilities(&ehlo);
        validate_username(&self.username)?;
        let credential = credentials.as_secret();
        if credential.is_empty() || credential.len() > 16 * 1024 {
            return Err(EmoError::Channel("email SMTP credential is invalid".into()));
        }
        let command: Zeroizing<String> = match credentials {
            AuthCredentials::AppPassword(_) => {
                if !capabilities.iter().any(|item| item == "AUTH PLAIN") {
                    return Err(EmoError::Channel(
                        "email SMTP authentication mechanism is unsupported".into(),
                    ));
                }
                let secret = std::str::from_utf8(credential.as_bytes())
                    .map_err(|_| EmoError::Channel("email SMTP credential is invalid".into()))?;
                if secret.chars().any(|character| character.is_control()) {
                    return Err(EmoError::Channel("email SMTP credential is invalid".into()));
                }
                let initial = emo_core::join_secret_strings(&["\0", &self.username, "\0", secret]);
                let encoded = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD.encode(initial.as_bytes()),
                );
                emo_core::join_secret_strings(&["AUTH PLAIN ", &encoded])
            }
            AuthCredentials::OAuth2(_) => {
                if !capabilities.iter().any(|item| item == "AUTH XOAUTH2") {
                    return Err(EmoError::Channel(
                        "email SMTP authentication mechanism is unsupported".into(),
                    ));
                }
                let token = self.oauth.access_token(credential).await?;
                let token = std::str::from_utf8(token.as_bytes())
                    .map_err(|_| EmoError::Channel("email OAuth token is invalid".into()))?;
                let initial = emo_core::join_secret_strings(&[
                    "user=",
                    &self.username,
                    "\x01auth=Bearer ",
                    token,
                    "\x01\x01",
                ]);
                let encoded = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD.encode(initial.as_bytes()),
                );
                emo_core::join_secret_strings(&["AUTH XOAUTH2 ", &encoded])
            }
        };
        self.command(command.as_str(), 235).await?;
        self.authenticated = true;
        Ok(())
    }

    async fn submit(
        &mut self,
        message: &SecretBytes,
        envelope_sender: &str,
        recipients: &[String],
    ) -> EmoResult<String> {
        self.ensure_open()?;
        if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
            return Err(EmoError::InvalidInput(
                "email SMTP recipient list is invalid".into(),
            ));
        }
        if message.is_empty()
            || message.len() > MAX_MESSAGE_BYTES
            || message.as_bytes().contains(&0)
        {
            return Err(EmoError::MessageTooLarge {
                size: message.len(),
                limit: MAX_MESSAGE_BYTES,
            });
        }
        if has_bcc_header(message.as_bytes()) {
            return Err(EmoError::InvalidInput(
                "email SMTP message must not contain a Bcc header".into(),
            ));
        }
        if !is_valid_address(envelope_sender) {
            return Err(EmoError::InvalidInput(
                "email SMTP envelope sender is invalid".into(),
            ));
        }
        // The envelope sender is the approved account identity, never a global
        // override and never inferred from MIME headers.
        self.command(&format!("MAIL FROM:<{envelope_sender}>"), 250)
            .await?;
        let mut seen = BTreeSet::new();
        for recipient in recipients {
            if !is_valid_address(recipient) {
                return Err(EmoError::InvalidInput(
                    "email SMTP recipient is invalid".into(),
                ));
            }
            if !seen.insert(recipient.to_ascii_lowercase()) {
                continue;
            }
            self.command(&format!("RCPT TO:<{recipient}>"), 250).await?;
        }
        self.command("DATA", 354).await?;
        let stuffed = dot_stuff(message.as_bytes())?;
        super::tls::command_timeout(async {
            let writer = &mut self.reader.get_mut();
            writer
                .write_all(&stuffed)
                .await
                .map_err(|_| EmoError::Channel("email SMTP data write failed".into()))?;
            // `dot_stuff` always terminates the final line with CRLF, so the
            // SMTP end-of-data marker is exactly a dot followed by CRLF.
            writer
                .write_all(b".\r\n")
                .await
                .map_err(|_| EmoError::Channel("email SMTP data write failed".into()))?;
            writer
                .flush()
                .await
                .map_err(|_| EmoError::Channel("email SMTP data write failed".into()))?;
            Ok::<_, EmoError>(())
        })
        .await?;
        let response = self.read_response().await?;
        if response.code != 250 {
            return Err(EmoError::Channel("email SMTP message was rejected".into()));
        }
        Ok(format!("smtp-{}", response.code))
    }

    async fn quit(&mut self) -> EmoResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.command("QUIT", 221).await.map(|_| ())
    }
}

fn validate_username(username: &str) -> EmoResult<()> {
    if username.trim().is_empty()
        || username.len() > 1024
        || username
            .chars()
            .any(|character| character.is_control() || character == ',')
    {
        return Err(EmoError::InvalidInput(
            "email SMTP username is invalid".into(),
        ));
    }
    Ok(())
}

fn expect_smtp(response: &SmtpResponse, expected: u16) -> EmoResult<()> {
    if response.code == expected {
        Ok(())
    } else {
        Err(EmoError::Channel("email SMTP command was rejected".into()))
    }
}

pub(super) fn parse_capabilities(response: &SmtpResponse) -> Vec<String> {
    let mut capabilities = Vec::new();
    for line in &response.lines {
        if line.len() < 4 {
            continue;
        }
        let extension = &line[4..];
        let name = extension
            .split(|byte| *byte == b' ')
            .next()
            .unwrap_or_default();
        let capability = String::from_utf8_lossy(name).to_ascii_uppercase();
        if capability == "AUTH" {
            for mechanism in extension[name.len()..]
                .split(|byte| *byte == b' ')
                .filter(|item| !item.is_empty())
            {
                capabilities.push(format!(
                    "AUTH {}",
                    String::from_utf8_lossy(mechanism).to_ascii_uppercase()
                ));
            }
        } else {
            capabilities.push(capability);
        }
    }
    capabilities.sort();
    capabilities.dedup();
    capabilities
}

/// Reject Bcc headers even if a caller accidentally leaves one in MIME. Only
/// the header block is inspected; header values and bodies are never returned.
pub(super) fn has_bcc_header(message: &[u8]) -> bool {
    for line in message.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return false;
        }
        let name = line.split(|byte| *byte == b':').next().unwrap_or_default();
        if name.trim_ascii().eq_ignore_ascii_case(b"Bcc") {
            return true;
        }
    }
    false
}

/// Normalize to CRLF and dot-stuff every line, including the final line.
/// Output is zeroized by the caller immediately after writing it to TLS.
pub(super) fn dot_stuff(message: &[u8]) -> EmoResult<Zeroizing<Vec<u8>>> {
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(EmoError::MessageTooLarge {
            size: message.len(),
            limit: MAX_MESSAGE_BYTES,
        });
    }
    // Compute the exact output length first: reallocating a zeroizing buffer
    // would free a plaintext copy without zeroizing it.
    let mut capacity = message.len();
    let mut scan_start = true;
    let mut scan = 0;
    while scan < message.len() {
        let byte = message[scan];
        if scan_start && byte == b'.' {
            capacity = capacity.saturating_add(1);
        }
        match byte {
            b'\r' => {
                if message.get(scan + 1) == Some(&b'\n') {
                    scan += 2;
                } else {
                    capacity = capacity.saturating_add(1);
                    scan += 1;
                }
                scan_start = true;
                continue;
            }
            b'\n' => {
                capacity = capacity.saturating_add(1);
                scan_start = true;
            }
            _ => scan_start = false,
        }
        scan += 1;
    }
    if !scan_start {
        capacity = capacity.saturating_add(2);
    }
    let mut output = Zeroizing::new(Vec::with_capacity(capacity));
    let mut at_line_start = true;
    let mut index = 0;
    while index < message.len() {
        let byte = message[index];
        if at_line_start && byte == b'.' {
            output.push(b'.');
        }
        match byte {
            b'\r' => {
                output.push(b'\r');
                if message.get(index + 1) == Some(&b'\n') {
                    output.push(b'\n');
                    index += 1;
                } else {
                    output.push(b'\n');
                }
                at_line_start = true;
            }
            b'\n' => {
                output.extend_from_slice(b"\r\n");
                at_line_start = true;
            }
            byte => {
                output.push(byte);
                at_line_start = false;
            }
        }
        index += 1;
    }
    if !at_line_start {
        output.extend_from_slice(b"\r\n");
    }
    Ok(output)
}
