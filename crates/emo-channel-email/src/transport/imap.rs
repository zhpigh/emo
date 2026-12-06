//! Verified-TLS IMAP session: LOGIN/OAUTHBEARER, UID commands and bounded IDLE.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use emo_core::{EmoError, EmoResult, SecretBytes};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::Mutex;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use zeroize::Zeroizing;

use super::oauth::{
    ENV_IMAP_USERNAME, EnvOAuthTokenProvider, OAuthTokenProvider, validate_imap_username,
};
use super::wire::{self, ImapResponse, ImapStatus, Part};
use crate::transport::{
    AuthCredentials, Endpoint, IdleControl, ImapConnector, ImapSession, MAX_MESSAGES_PER_POLL,
    PollResult, RawEnvelope,
};

const MAX_FETCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_IDLE: Duration = Duration::from_secs(25);

#[derive(Clone)]
pub struct TlsImapConnector {
    username: Zeroizing<String>,
    oauth: Arc<dyn OAuthTokenProvider>,
    config: Arc<ClientConfig>,
}

impl std::fmt::Debug for TlsImapConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsImapConnector")
            .field("username", &"<redacted>")
            .field("oauth", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl TlsImapConnector {
    pub fn new(username: impl Into<String>) -> EmoResult<Self> {
        let username = Zeroizing::new(username.into());
        if validate_imap_username(&username).is_err() {
            return Err(EmoError::InvalidInput(
                "email IMAP username is invalid".into(),
            ));
        }
        Ok(Self::with_wiping_username(
            username,
            Arc::new(EnvOAuthTokenProvider::from_env()?),
            wire_roots(),
        ))
    }

    pub fn with_oauth(
        username: impl Into<String>,
        oauth: Arc<dyn OAuthTokenProvider>,
    ) -> EmoResult<Self> {
        let username = Zeroizing::new(username.into());
        if validate_imap_username(&username).is_err() {
            return Err(EmoError::InvalidInput(
                "email IMAP username is invalid".into(),
            ));
        }
        Ok(Self::with_wiping_username(username, oauth, wire_roots()))
    }

    /// Explicit roots are intended for a pinned private CA. Normal deployment
    /// uses production roots and still performs full chain/hostname checks.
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

impl TlsImapConnector {
    /// Fail-closed environment construction for production. Missing usernames
    /// and malformed selected OAuth settings are startup errors, not deferred
    /// authentication failures, and diagnostics contain no secret values.
    pub fn from_env(validate_oauth: bool) -> EmoResult<Self> {
        let username = super::oauth::optional_secret_env(ENV_IMAP_USERNAME)?
            .ok_or_else(|| EmoError::InvalidInput("email IMAP username is required".into()))?;
        if validate_imap_username(&username).is_err() {
            return Err(EmoError::InvalidInput(
                "email IMAP username is invalid".into(),
            ));
        }
        let oauth = if validate_oauth {
            EnvOAuthTokenProvider::from_env()?
        } else {
            EnvOAuthTokenProvider::from_env().unwrap_or_else(|_| super::oauth::unavailable())
        };
        Ok(Self::with_wiping_username(
            username,
            Arc::new(oauth),
            wire_roots(),
        ))
    }
}

fn wire_roots() -> RootCertStore {
    super::tls::production_roots()
}

impl TlsImapConnector {
    #[cfg(test)]
    pub(super) async fn connect_test(
        &self,
        endpoint: &Endpoint,
    ) -> EmoResult<Box<dyn ImapSession>> {
        self.open(endpoint, true).await
    }

    async fn open(&self, endpoint: &Endpoint, test: bool) -> EmoResult<Box<dyn ImapSession>> {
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
        let (reader, writer) = tokio::io::split(stream);
        let mut session = TlsImapSession {
            username: self.username.clone(),
            oauth: Arc::clone(&self.oauth),
            reader: wire::WipingReader::new(reader),
            writer: Arc::new(Mutex::new(writer)),
            idle_state: Arc::new(IdleState::default()),
            tag: 1,
            authenticated: false,
            capabilities: Vec::new(),
            selected: None,
            desynchronized: false,
            closed: false,
        };
        let greeting = super::tls::command_timeout(session.read_response(None)).await?;
        if greeting.tag.is_some()
            || greeting.status == ImapStatus::PreAuth
            || greeting.status == ImapStatus::Bye
        {
            return Err(EmoError::Channel("email IMAP greeting was rejected".into()));
        }
        Ok(Box::new(session))
    }
}

#[async_trait]
impl ImapConnector for TlsImapConnector {
    async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        self.open(endpoint, false).await
    }
}

struct Selection {
    folder: String,
    uidvalidity: u64,
}

#[derive(Default)]
struct IdleState {
    idling: AtomicBool,
    done_sent: AtomicBool,
    cancelled: AtomicBool,
}

pub struct TlsIdleControl {
    writer: Arc<Mutex<WriteHalf<TlsStream<tokio::net::TcpStream>>>>,
    state: Arc<IdleState>,
}

#[async_trait]
impl IdleControl for TlsIdleControl {
    async fn cancel(&self) -> EmoResult<()> {
        self.state.cancelled.store(true, Ordering::SeqCst);
        if self.state.idling.load(Ordering::SeqCst) {
            send_done(&self.writer, &self.state).await?;
        }
        Ok(())
    }
}

pub struct TlsImapSession {
    username: Zeroizing<String>,
    oauth: Arc<dyn OAuthTokenProvider>,
    reader: wire::WipingReader<ReadHalf<TlsStream<tokio::net::TcpStream>>>,
    writer: Arc<Mutex<WriteHalf<TlsStream<tokio::net::TcpStream>>>>,
    idle_state: Arc<IdleState>,
    tag: u32,
    authenticated: bool,
    capabilities: Vec<String>,
    selected: Option<Selection>,
    desynchronized: bool,
    closed: bool,
}

impl TlsImapSession {
    fn ensure_open(&self) -> EmoResult<()> {
        if self.closed {
            Err(EmoError::Channel("email IMAP session is closed".into()))
        } else if self.desynchronized {
            Err(EmoError::Channel(
                "email IMAP session must be reopened".into(),
            ))
        } else {
            Ok(())
        }
    }

    fn next_tag(&mut self) -> EmoResult<String> {
        self.tag = self
            .tag
            .checked_add(1)
            .ok_or_else(|| EmoError::Channel("email IMAP command budget exhausted".into()))?;
        Ok(format!("A{}", self.tag))
    }

    async fn command_raw(&mut self, command: &str) -> EmoResult<ImapResponse> {
        self.ensure_open()?;
        let tag = self.next_tag()?;
        let line = emo_core::join_secret_strings(&[&tag, " ", command]);
        super::tls::command_timeout(write_imap_command(&self.writer, line.as_bytes())).await?;
        super::tls::command_timeout(self.read_response(Some(&tag))).await
    }

    async fn command(&mut self, command: &str) -> EmoResult<ImapResponse> {
        let response = self.command_raw(command).await?;
        if response.status != ImapStatus::Ok {
            return Err(EmoError::Channel("email IMAP command was rejected".into()));
        }
        Ok(response)
    }

    async fn read_response(&mut self, expected: Option<&str>) -> EmoResult<ImapResponse> {
        let response = wire::read_imap_response(&mut self.reader, expected, None)
            .await
            .map_err(|error| wire::map_wire(error, "IMAP"))?;
        if response.status == ImapStatus::Bye {
            self.closed = true;
        }
        Ok(response)
    }

    async fn select_response(&mut self, folder: &str) -> EmoResult<ImapResponse> {
        let encoded = quote(folder)?;
        self.command(&format!("SELECT {encoded}")).await
    }

    async fn select_validity(&mut self, folder: &str) -> EmoResult<u64> {
        let response = self.select_response(folder).await?;
        let validity = parse_uidvalidity(&response)?;
        self.selected = Some(Selection {
            folder: folder.to_owned(),
            uidvalidity: validity,
        });
        Ok(validity)
    }

    async fn select_snapshot(&mut self, folder: &str, since_uid: u64) -> EmoResult<(u64, u64)> {
        let response = self.select_response(folder).await?;
        let validity = parse_uidvalidity(&response)?;
        if since_uid > u32::MAX as u64
            || self.selected.as_ref().is_some_and(|selection| {
                selection.folder != folder || selection.uidvalidity != validity
            })
        {
            // Check before the fallback's first UID command, even at cursor zero.
            return Err(EmoError::Channel(
                "email IMAP UID space changed before poll".into(),
            ));
        }
        self.selected = Some(Selection {
            folder: folder.to_owned(),
            uidvalidity: validity,
        });

        // UIDNEXT is required for a bounded snapshot. Never fall back to an
        // unbounded `UID FETCH *`; a server omitting it fails this poll closed.
        let snapshot_upper = parse_uidnext(&response)?
            .map(|uidnext| u64::from(uidnext - 1))
            .ok_or_else(|| EmoError::Channel("email IMAP UIDNEXT is missing".into()))?;
        Ok((validity, snapshot_upper))
    }
}

#[async_trait]
impl ImapSession for TlsImapSession {
    async fn authenticate(&mut self, credentials: &AuthCredentials) -> EmoResult<()> {
        self.ensure_open()?;
        if self.authenticated {
            return Ok(());
        }
        let credential = credentials.as_secret();
        if credential.is_empty() || credential.len() > 16 * 1024 {
            return Err(EmoError::Channel("email IMAP credential is invalid".into()));
        }
        let credential_text = std::str::from_utf8(credential.as_bytes())
            .map_err(|_| EmoError::Channel("email IMAP credential is invalid".into()))?;
        if credential_text
            .chars()
            .any(|character| character.is_control())
        {
            return Err(EmoError::Channel("email IMAP credential is invalid".into()));
        }
        if validate_imap_username(&self.username).is_err() {
            return Err(EmoError::Channel("email IMAP username is invalid".into()));
        }
        // Discover mechanisms before sending any identity or token.
        let capabilities = self.command("CAPABILITY").await?;
        let capabilities = parse_capabilities(&capabilities);
        let command: Zeroizing<String> = match credentials {
            AuthCredentials::AppPassword(_) => {
                let username = quote_login(&self.username);
                let password = quote_login(credential_text);
                emo_core::join_secret_strings(&["LOGIN ", &username, " ", &password])
            }
            AuthCredentials::OAuth2(_) => {
                let token = self.oauth.access_token(credential).await?;
                let token = std::str::from_utf8(token.as_bytes())
                    .map_err(|_| EmoError::Channel("email OAuth token is invalid".into()))?;
                let (mechanism, assertion) =
                    if capabilities.iter().any(|item| item == "AUTH=OAUTHBEARER") {
                        (
                            "OAUTHBEARER",
                            emo_core::join_secret_strings(&[
                                "n,a=",
                                &self.username,
                                ",\x01auth=Bearer ",
                                token,
                                "\x01\x01",
                            ]),
                        )
                    } else if capabilities.iter().any(|item| item == "AUTH=XOAUTH2") {
                        (
                            "XOAUTH2",
                            emo_core::join_secret_strings(&[
                                "user=",
                                &self.username,
                                "\x01auth=Bearer ",
                                token,
                                "\x01\x01",
                            ]),
                        )
                    } else {
                        return Err(EmoError::Channel(
                            "email IMAP OAuth mechanism is unsupported".into(),
                        ));
                    };
                let encoded = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD.encode(assertion.as_bytes()),
                );
                emo_core::join_secret_strings(&["AUTHENTICATE ", mechanism, " ", &encoded])
            }
        };
        let supported = match credentials {
            AuthCredentials::AppPassword(_) => {
                !capabilities.iter().any(|item| item == "LOGINDISABLED")
            }
            AuthCredentials::OAuth2(_) => capabilities
                .iter()
                .any(|item| item == "AUTH=OAUTHBEARER" || item == "AUTH=XOAUTH2"),
        };
        if !supported {
            return Err(EmoError::Channel(
                "email IMAP authentication mechanism is unsupported".into(),
            ));
        }
        self.command(command.as_str()).await?;
        self.authenticated = true;
        self.capabilities = capabilities;
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        self.ensure_open()?;
        if !self.authenticated {
            return Err(EmoError::Channel(
                "email IMAP session is not authenticated".into(),
            ));
        }
        let encoded = quote(folder)?;
        let response = self.command_raw(&format!("SELECT {encoded}")).await?;
        if response.status == ImapStatus::No {
            self.selected = None;
            return Ok(None);
        }
        if response.status != ImapStatus::Ok {
            return Err(EmoError::Channel(
                "email IMAP folder selection failed".into(),
            ));
        }
        let validity = parse_uidvalidity(&response)?;
        self.selected = Some(Selection {
            folder: folder.to_owned(),
            uidvalidity: validity,
        });
        Ok(Some(validity))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        let (validity, snapshot_upper) = self.select_snapshot(folder, since_uid).await?;

        let (search_cursor, uids) = if since_uid >= snapshot_upper {
            (since_uid, Vec::new())
        } else {
            let start = since_uid + 1;
            let end = start
                .saturating_add(MAX_MESSAGES_PER_POLL as u64 - 1)
                .min(snapshot_upper);
            let response = self
                .command(&format!("UID SEARCH UID {start}:{end}"))
                .await?;
            (end, parse_uid_search(&response, since_uid, start, end)?)
        };
        let idle_supported = self.capabilities.iter().any(|item| item == "IDLE");
        let mut envelopes = Vec::with_capacity(uids.len());
        let mut failed_uids = Vec::new();
        for uid in uids {
            let response = self
                .command_raw(&format!("UID FETCH {uid} (UID BODY.PEEK[])"))
                .await?;
            if response.status == ImapStatus::No {
                // A tagged NO is a deterministic rejection of this UID. Keep the
                // stream aligned, quarantine this copy, and continue later UIDs.
                failed_uids.push(uid);
                continue;
            }
            if response.status != ImapStatus::Ok {
                return Err(EmoError::Channel("email IMAP command was rejected".into()));
            }
            let fetched_uid = parse_fetch_uid(&response)?;
            if fetched_uid != Some(uid) {
                return Err(EmoError::Channel("email IMAP fetch UID mismatch".into()));
            }
            let raw = parse_fetch_literal(response)?;
            envelopes.push(RawEnvelope {
                folder: folder.to_owned(),
                uid,
                raw,
            });
        }
        // A server must not silently move UID space between search and fetch.
        let final_validity = self.select_validity(folder).await?;
        if final_validity != validity {
            return Err(EmoError::Channel(
                "email IMAP UIDVALIDITY changed during poll".into(),
            ));
        }
        Ok(PollResult {
            uidvalidity: validity,
            envelopes,
            failed_uids,
            search_cursor,
            backlog_remaining: search_cursor < snapshot_upper,
            idle_supported,
        })
    }

    async fn fetch_peek(&mut self, folder: &str, uid: u64) -> EmoResult<RawEnvelope> {
        if uid == 0 || uid > u32::MAX as u64 {
            return Err(EmoError::InvalidInput("email IMAP UID is invalid".into()));
        }
        let previous = self
            .selected
            .as_ref()
            .map(|selection| (selection.folder.clone(), selection.uidvalidity));
        let validity = self.select_validity(folder).await?;
        if previous.is_some_and(|(previous_folder, previous_validity)| {
            previous_folder == folder && previous_validity != validity
        }) {
            return Err(EmoError::Channel(
                "email IMAP UIDVALIDITY changed before fetch".into(),
            ));
        }
        let response = self
            .command(&format!("UID FETCH {uid} (UID BODY.PEEK[])"))
            .await?;
        if parse_fetch_uid(&response)? != Some(uid) {
            return Err(EmoError::Channel("email IMAP fetch UID mismatch".into()));
        }
        let raw = parse_fetch_literal(response)?;
        if self.select_validity(folder).await? != validity {
            return Err(EmoError::Channel(
                "email IMAP UIDVALIDITY changed during fetch".into(),
            ));
        }
        Ok(RawEnvelope {
            folder: folder.to_owned(),
            uid,
            raw,
        })
    }

    async fn idle(&mut self, folder: &str, timeout: Duration) -> EmoResult<bool> {
        self.ensure_open()?;
        if timeout.is_zero() || timeout > MAX_IDLE {
            return Err(EmoError::InvalidInput(
                "email IMAP idle timeout is invalid".into(),
            ));
        }
        if !self.capabilities.iter().any(|item| item == "IDLE") {
            return Ok(false);
        }
        let selected = self.selected.as_ref().ok_or(EmoError::Channel(
            "email IMAP folder is not selected".into(),
        ))?;
        if selected.folder != folder {
            return Err(EmoError::InvalidInput(
                "email IMAP idle folder is not selected".into(),
            ));
        }
        if self.idle_state.done_sent.swap(false, Ordering::SeqCst) {
            self.desynchronized = true;
            return Err(EmoError::Channel(
                "email IMAP session must be reopened".into(),
            ));
        }
        let tag = self.next_tag()?;
        super::tls::command_timeout(write_imap_command(
            &self.writer,
            format!("{tag} IDLE").as_bytes(),
        ))
        .await?;
        let deadline = Instant::now() + timeout;
        let continuation = super::tls::command_timeout(async {
            wire::read_with_deadline(&mut self.reader, Some(deadline))
                .await
                .map_err(|error| wire::map_wire(error, "IMAP idle"))
        })
        .await?;
        if !continuation.starts_with(b"+ ") {
            self.desynchronized = true;
            return Err(EmoError::Channel("email IMAP idle was rejected".into()));
        }
        self.idle_state.idling.store(true, Ordering::SeqCst);
        if self.idle_state.cancelled.load(Ordering::SeqCst) {
            send_done(&self.writer, &self.idle_state).await?;
        }
        let mut event = false;
        let result =
            loop {
                let response =
                    match wire::read_imap_response(&mut self.reader, Some(&tag), Some(deadline))
                        .await
                    {
                        Ok(response) => response,
                        Err(wire::WireError::Timeout) => {
                            // A timed-out partial line cannot safely be reused. DONE is
                            // best-effort; all later protocol operations fail closed.
                            self.desynchronized = true;
                            let _ = send_done(&self.writer, &self.idle_state).await;
                            break Ok(false);
                        }
                        Err(error) => {
                            self.desynchronized = true;
                            break Err(wire::map_wire(error, "IMAP idle"));
                        }
                    };
                if response.status != ImapStatus::PreAuth
                    && !matches!(
                        response.status,
                        ImapStatus::Ok | ImapStatus::No | ImapStatus::Bad
                    )
                {
                    self.desynchronized = true;
                    break Err(EmoError::Channel("email IMAP idle was rejected".into()));
                }
                if response.tag.is_some() {
                    self.idle_state.idling.store(false, Ordering::SeqCst);
                    // The tagged result consumes DONE and resynchronizes the
                    // session, so a later IDLE may reuse it.
                    self.idle_state.done_sent.store(false, Ordering::SeqCst);
                    if response.status != ImapStatus::Ok {
                        self.desynchronized = true;
                        break Err(EmoError::Channel("email IMAP idle was rejected".into()));
                    }
                    break Ok(event && !self.idle_state.cancelled.load(Ordering::SeqCst));
                }
                if response_is_event(&response) {
                    event = true;
                    send_done(&self.writer, &self.idle_state).await?;
                }
            };
        self.idle_state.idling.store(false, Ordering::SeqCst);
        result
    }

    fn idle_control(&self) -> Option<Box<dyn IdleControl>> {
        Some(Box::new(TlsIdleControl {
            writer: Arc::clone(&self.writer),
            state: Arc::clone(&self.idle_state),
        }))
    }

    async fn logout(&mut self) -> EmoResult<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if self.desynchronized {
            return Ok(());
        }
        let result = async {
            let tag = self.next_tag()?;
            write_imap_command(&self.writer, format!("{tag} LOGOUT").as_bytes()).await?;
            let response = wire::read_imap_response(&mut self.reader, Some(&tag), None)
                .await
                .map_err(|error| wire::map_wire(error, "IMAP logout"))?;
            if response.status != ImapStatus::Ok && response.status != ImapStatus::Bye {
                return Err(EmoError::Channel("email IMAP logout was rejected".into()));
            }
            Ok(())
        };
        super::tls::command_timeout(result).await
    }
}

fn response_is_event(response: &ImapResponse) -> bool {
    response.parts.iter().any(|part| match part {
        Part::Text(line) => {
            let upper = Zeroizing::new(line.to_ascii_uppercase());
            (upper.starts_with(b"* ") && upper[2..].starts_with(b"EXISTS"))
                || upper.starts_with(b"* EXPUNGE")
        }
        Part::Literal(_) => false,
    })
}

async fn send_done(
    writer: &Arc<Mutex<WriteHalf<TlsStream<tokio::net::TcpStream>>>>,
    state: &Arc<IdleState>,
) -> EmoResult<()> {
    if !state.done_sent.swap(true, Ordering::SeqCst) {
        super::tls::command_timeout(write_imap_command(writer, b"DONE")).await?;
    }
    Ok(())
}

async fn write_imap_command<W: tokio::io::AsyncWrite + Unpin>(
    writer: &Arc<Mutex<W>>,
    line: &[u8],
) -> EmoResult<()> {
    let mut guard = WriteGuard(writer.lock().await);
    wire::write_line(&mut guard, line)
        .await
        .map_err(|error| wire::map_wire(error, "IMAP command"))
}

struct WriteGuard<'a, W>(tokio::sync::MutexGuard<'a, W>);

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for WriteGuard<'_, W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

pub(super) fn quote(value: &str) -> EmoResult<String> {
    if value.is_empty()
        || value.len() > 255
        || value.chars().any(|character| character.is_control())
    {
        return Err(EmoError::InvalidInput(
            "email IMAP folder is invalid".into(),
        ));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

// LOGIN takes IMAP quoted strings, not Base64. Reserve the upper bound before
// writing so escaping never reallocates a partially populated secret.
fn quote_login(value: &str) -> Zeroizing<String> {
    let mut quoted = Zeroizing::new(String::with_capacity(value.len() * 2 + 2));
    quoted.push('"');
    for character in value.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

pub(super) fn parse_capabilities(response: &ImapResponse) -> Vec<String> {
    let mut capabilities = Vec::new();
    for part in &response.parts {
        if let Part::Text(line) = part {
            let upper = Zeroizing::new(line.to_ascii_uppercase());
            if upper.starts_with(b"* CAPABILITY ") {
                capabilities.extend(
                    line[12..]
                        .split(|byte| *byte == b' ')
                        .filter(|item| !item.is_empty())
                        .map(|item| String::from_utf8_lossy(item).to_ascii_uppercase()),
                );
            }
        }
    }
    capabilities.sort();
    capabilities.dedup();
    capabilities
}

pub(super) fn parse_uidvalidity(response: &ImapResponse) -> EmoResult<u64> {
    let mut validity = None;
    for part in &response.parts {
        if let Part::Text(line) = part {
            let upper = Zeroizing::new(line.to_ascii_uppercase());
            let mut remaining = upper.as_slice();
            while let Some(open) = remaining
                .windows(13)
                .position(|window| window == b"[UIDVALIDITY ")
            {
                remaining = &remaining[open + 13..];
                let Some(close) = remaining.iter().position(|byte| *byte == b']') else {
                    return Err(EmoError::Channel(
                        "email IMAP UIDVALIDITY is malformed".into(),
                    ));
                };
                let digits = &remaining[..close];
                if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                    return Err(EmoError::Channel(
                        "email IMAP UIDVALIDITY is malformed".into(),
                    ));
                }
                let value = std::str::from_utf8(digits)
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|value| *value > 0)
                    .ok_or_else(|| {
                        EmoError::Channel("email IMAP UIDVALIDITY is malformed".into())
                    })?;
                if validity.is_some_and(|previous| previous != value) {
                    return Err(EmoError::Channel(
                        "email IMAP UIDVALIDITY is ambiguous".into(),
                    ));
                }
                validity = Some(value);
                remaining = &remaining[close + 1..];
            }
        }
    }
    validity.ok_or_else(|| EmoError::Channel("email IMAP UIDVALIDITY is missing".into()))
}

pub(super) fn parse_uidnext(response: &ImapResponse) -> EmoResult<Option<u32>> {
    let mut uidnext = None;
    for part in &response.parts {
        let Part::Text(line) = part else {
            continue;
        };
        let upper = Zeroizing::new(line.to_ascii_uppercase());
        let mut remaining = upper.as_slice();
        while let Some(open) = remaining
            .windows(9)
            .position(|window| window == b"[UIDNEXT ")
        {
            remaining = &remaining[open + 9..];
            let Some(close) = remaining.iter().position(|byte| *byte == b']') else {
                return Err(EmoError::Channel("email IMAP UIDNEXT is malformed".into()));
            };
            let digits = &remaining[..close];
            let value = std::str::from_utf8(digits)
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value > 0 && *value <= u32::MAX as u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| EmoError::Channel("email IMAP UIDNEXT is malformed".into()))?;
            if uidnext.is_some_and(|previous| previous != value) {
                return Err(EmoError::Channel("email IMAP UIDNEXT is ambiguous".into()));
            }
            uidnext = Some(value);
            remaining = &remaining[close + 1..];
        }
    }
    Ok(uidnext)
}

pub(super) fn parse_uid_search(
    response: &ImapResponse,
    since_uid: u64,
    start: u64,
    end: u64,
) -> EmoResult<Vec<u64>> {
    if start == 0
        || start > end
        || end > u32::MAX as u64
        || end - start + 1 > MAX_MESSAGES_PER_POLL as u64
    {
        return Err(EmoError::Channel(
            "email IMAP search range is invalid".into(),
        ));
    }
    let mut result = None;
    for part in &response.parts {
        let Part::Text(line) = part else {
            continue;
        };
        let is_search = line.len() >= 8
            && line[..8].eq_ignore_ascii_case(b"* SEARCH")
            && (line.len() == 8 || line[8] == b' ');
        if !is_search {
            continue;
        }
        if result.is_some() {
            return Err(EmoError::Channel(
                "email IMAP search result is ambiguous".into(),
            ));
        }
        let mut uids = Vec::new();
        for item in line[8..].split(|byte| *byte == b' ') {
            if item.is_empty() {
                continue;
            }
            if uids.len() >= MAX_MESSAGES_PER_POLL {
                return Err(EmoError::Channel(
                    "email IMAP search result is too large".into(),
                ));
            }
            let uid = std::str::from_utf8(item)
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|uid| *uid > 0 && *uid > since_uid && *uid >= start && *uid <= end)
                .filter(|uid| *uid <= u32::MAX as u64)
                .ok_or_else(|| EmoError::Channel("email IMAP search UID is invalid".into()))?;
            uids.push(uid);
        }
        uids.sort_unstable();
        uids.dedup();
        result = Some(uids);
    }
    result.ok_or_else(|| EmoError::Channel("email IMAP search result is missing".into()))
}

fn parse_fetch_uid_line(line: &[u8]) -> EmoResult<Option<u64>> {
    let Some(fetch_start) = line.windows(6).position(|window| window == b"FETCH ") else {
        return Ok(None);
    };
    let tokens = line[fetch_start..]
        .split(|byte| *byte == b' ')
        .collect::<Vec<_>>();
    let mut found = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.strip_prefix(b"(").unwrap_or(token) != b"UID" {
            continue;
        }
        let value = tokens
            .get(index + 1)
            .and_then(|value| std::str::from_utf8(value).ok())
            .map(|value| value.trim_end_matches(')'))
            .filter(|value| !value.is_empty())
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|uid| *uid > 0 && *uid <= u32::MAX as u64)
            .ok_or_else(|| EmoError::Channel("email IMAP fetch UID is invalid".into()))?;
        if found.is_some_and(|previous| previous != value) {
            return Err(EmoError::Channel(
                "email IMAP fetch UID is ambiguous".into(),
            ));
        }
        found = Some(value);
    }
    Ok(found)
}

pub(super) fn parse_fetch_uid(response: &ImapResponse) -> EmoResult<Option<u64>> {
    let mut found = None;
    for part in &response.parts {
        let Part::Text(line) = part else {
            continue;
        };
        if !line.starts_with(b"* ") {
            continue;
        }
        let upper = Zeroizing::new(line.to_ascii_uppercase());
        let Some(uid) = parse_fetch_uid_line(&upper)? else {
            continue;
        };
        if found.is_some_and(|previous| previous != uid) {
            return Err(EmoError::Channel(
                "email IMAP fetch UID is ambiguous".into(),
            ));
        }
        found = Some(uid);
    }
    Ok(found)
}

pub(super) fn parse_fetch_literal(response: ImapResponse) -> EmoResult<SecretBytes> {
    let mut literals = response.parts.into_iter().filter_map(|part| match part {
        Part::Literal(bytes) => Some(bytes),
        Part::Text(_) => None,
    });
    let mut raw = literals
        .next()
        .ok_or_else(|| EmoError::Channel("email IMAP message body is missing".into()))?;
    if literals.next().is_some() || raw.len() > MAX_FETCH_BYTES {
        return Err(EmoError::MessageTooLarge {
            size: raw.len(),
            limit: MAX_FETCH_BYTES,
        });
    }
    // Transfer the allocation without cloning it. SecretBytes immediately
    // restores zeroizing ownership for the message's remaining lifetime.
    Ok(SecretBytes::new(std::mem::take(&mut *raw)))
}
