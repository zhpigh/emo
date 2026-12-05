//! Unified `email` channel. All internal accounts share this one channel id.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SentRef, now_unix_ms,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};

use crate::config::EmailConfig;
use crate::model::{
    ConfirmationDigest, EmailMessageMetadata, EmailSendRequest, RawEnvelope, parse_raw_envelope,
    sanitize_name,
};
use crate::transport::{ImapConnector, PollResult, SmtpConnector, mock};

pub const CHANNEL_ID: &str = "email";
pub const DISPLAY_NAME: &str = "邮件";
const EVENT_QUEUE_CAPACITY: usize = 256;
const STATE_CAPACITY: usize = 2_048;
const MAX_IDLE_SECONDS: u64 = 29 * 60;
const CONFIRM_CLOCK_SKEW_MS: i64 = 5_000;

#[derive(Debug)]
struct FolderState {
    uidvalidity: u64,
    last_uid: u64,
    idle_supported: bool,
    consecutive_failures: u32,
}

#[derive(Debug, Clone)]
struct ThreadTarget {
    #[allow(dead_code)]
    account_id: String,
    rfc_message_id: String,
}

pub struct EmailChannel {
    config: EmailConfig,
    imap: Arc<dyn ImapConnector>,
    smtp: Arc<dyn SmtpConnector>,
    sender: mpsc::Sender<InboundMessage>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<InboundMessage>>,
    state: Mutex<HashMap<(String, String), FolderState>>,
    dedupe: Mutex<HashSet<String>>,
    dedupe_order: Mutex<VecDeque<String>>,
    threads: Mutex<HashMap<String, ThreadTarget>>,
    metadata: Mutex<HashMap<String, EmailMessageMetadata>>,
    connected: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    weak: Mutex<Option<Weak<Self>>>,
    initial_backoff: Duration,
}

impl EmailChannel {
    pub fn new(config: EmailConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let imap = Arc::new(mock::MockImapConnector::default());
        let smtp = Arc::new(mock::MockSmtpConnector::default());
        Self::with_transports(config, imap, smtp, Duration::from_millis(10))
    }

    /// Test seam: inject mock IMAP/SMTP transports. No network I/O occurs.
    #[doc(hidden)]
    pub fn with_transports(
        config: EmailConfig,
        imap: Arc<dyn ImapConnector>,
        smtp: Arc<dyn SmtpConnector>,
        initial_backoff: Duration,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let channel = Arc::new(Self {
            config,
            imap,
            smtp,
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            state: Mutex::new(HashMap::new()),
            dedupe: Mutex::new(HashSet::new()),
            dedupe_order: Mutex::new(VecDeque::new()),
            threads: Mutex::new(HashMap::new()),
            metadata: Mutex::new(HashMap::new()),
            connected: Arc::new(AtomicBool::new(false)),
            stop: watch::channel(false).0,
            task: tokio::sync::Mutex::new(None),
            weak: Mutex::new(None),
            initial_backoff,
        });
        *channel.weak.lock().unwrap() = Some(Arc::downgrade(&channel));
        Ok(channel)
    }

    /// Test seam: enqueue a message as if the inbound poller had produced it.
    #[doc(hidden)]
    pub fn enqueue_inbound(&self, message: InboundMessage) -> bool {
        self.sender.try_send(message).is_ok()
    }

    /// Test seam: normalize raw MIME through the real parser.
    #[doc(hidden)]
    pub fn parse_inbound(
        &self,
        account_id: &str,
        raw: &RawEnvelope,
        uidvalidity: u64,
    ) -> EmoResult<(InboundMessage, EmailMessageMetadata)> {
        let _account = self
            .config
            .accounts
            .iter()
            .find(|account| account.account_id == account_id)
            .ok_or(EmoError::NotFound)?;
        let (envelope, body, attachments, metadata) = parse_raw_envelope(
            raw,
            account_id,
            uidvalidity,
            emo_core::DEFAULT_MAX_MESSAGE_BYTES,
            None,
        )?;
        let message_id = envelope.message_id.clone();
        let mut message = InboundMessage::new(envelope, body);
        message.attachments = attachments;
        self.remember_thread(&metadata);
        self.metadata
            .lock()
            .unwrap()
            .insert(message_id, metadata.clone());
        Ok((message, metadata))
    }

    fn remember_thread(&self, metadata: &EmailMessageMetadata) {
        if let Some(rfc_id) = metadata.rfc_message_id.as_deref() {
            self.threads.lock().unwrap().insert(
                metadata.thread_id.clone(),
                ThreadTarget {
                    account_id: metadata.account_id.clone(),
                    rfc_message_id: rfc_id.to_owned(),
                },
            );
        }
    }

    fn is_duplicate(&self, key: &str) -> bool {
        let mut seen = self.dedupe.lock().unwrap();
        if !seen.insert(key.to_owned()) {
            return true;
        }
        let mut order = self.dedupe_order.lock().unwrap();
        order.push_back(key.to_owned());
        while order.len() > STATE_CAPACITY {
            if let Some(old) = order.pop_front() {
                seen.remove(&old);
            }
        }
        false
    }

    async fn run_poller(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let mut first = true;
        loop {
            if *stop.borrow() {
                break;
            }
            let delay = if first {
                first = false;
                Duration::ZERO
            } else {
                self.config.poll_interval
            };
            if !delay.is_zero() {
                tokio::select! {
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            let failed = self.poll_once().await.is_err();
            let backoff = self.backoff(failed);
            if failed {
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() { break; }
                    }
                }
            }
        }
        self.connected.store(false, Ordering::SeqCst);
    }

    fn backoff(&self, failed: bool) -> Duration {
        let failures = self
            .state
            .lock()
            .unwrap()
            .values()
            .map(|state| state.consecutive_failures)
            .max()
            .unwrap_or(0);
        if !failed || failures == 0 {
            return self.initial_backoff;
        }
        let multiplier = 1_u32 << failures.min(6);
        self.initial_backoff
            .saturating_mul(multiplier)
            .min(Duration::from_secs(60))
    }

    async fn poll_once(self: &Arc<Self>) -> EmoResult<()> {
        let accounts: Vec<_> = self.config.accounts.clone();
        let mut any = false;
        let mut all_failed = true;
        for account in accounts {
            for folder in &account.watched_folders {
                let key = (account.account_id.clone(), folder.clone());
                let (uidvalidity, since_uid) = {
                    let state = self.state.lock().unwrap();
                    let state = state.get(&key);
                    (
                        state.map(|state| state.uidvalidity).unwrap_or(0),
                        state.map(|state| state.last_uid).unwrap_or(0),
                    )
                };
                let mut session =
                    self.imap.connect(&account.imap).await.map_err(|error| {
                        EmoError::Channel(format!("email IMAP connect: {error}"))
                    })?;
                let result = async {
                    session.authenticate(&account.credentials).await?;
                    let selected = session.select(folder).await?;
                    if selected.is_none() {
                        return Err(EmoError::NotFound);
                    }
                    let poll: PollResult = session.poll_new(folder, since_uid).await?;
                    Ok::<_, EmoError>(poll)
                }
                .await;
                let poll = match result {
                    Ok(poll) => poll,
                    Err(error) => {
                        tracing::warn!(
                            account_id = %account.account_id,
                            error = %category(&error),
                            "email inbound poll failed"
                        );
                        let mut state = self.state.lock().unwrap();
                        let entry = state.entry(key).or_insert(FolderState {
                            uidvalidity: 0,
                            last_uid: 0,
                            idle_supported: false,
                            consecutive_failures: 0,
                        });
                        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                        drop(state);
                        continue;
                    }
                };
                all_failed = false;
                any = true;
                if poll.uidvalidity != uidvalidity && uidvalidity != 0 {
                    // UIDVALIDITY changed: discard old state and rescan the
                    // newest bounded window. No bodies are cached.
                    self.state.lock().unwrap().remove(&key);
                }
                let mut envelopes = poll.envelopes.clone();
                envelopes.sort_by_key(|envelope| envelope.uid);
                for raw in envelopes {
                    let parsed = parse_raw_envelope(
                        &raw,
                        &account.account_id,
                        poll.uidvalidity,
                        emo_core::DEFAULT_MAX_MESSAGE_BYTES,
                        None,
                    );
                    let (envelope, body, attachments, metadata) = match parsed {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            tracing::warn!(
                                account_id = %account.account_id,
                                uid = raw.uid,
                                error = %category(&error),
                                "email message rejected"
                            );
                            continue;
                        }
                    };
                    let dedupe_key = format!(
                        "{}:{}:{}:{}",
                        account.account_id, folder, poll.uidvalidity, raw.uid
                    );
                    if self.is_duplicate(&dedupe_key) {
                        tracing::info!(message_id = %envelope.message_id, "Seen 2× duplicate email");
                        continue;
                    }
                    let message_id = envelope.message_id.clone();
                    let mut message = InboundMessage::new(envelope, body);
                    message.attachments = attachments;
                    self.remember_thread(&metadata);
                    self.metadata
                        .lock()
                        .unwrap()
                        .insert(message_id, metadata.clone());
                    if self.sender.send(message).await.is_err() {
                        break;
                    }
                }
                let newest_uid = poll
                    .envelopes
                    .iter()
                    .map(|envelope| envelope.uid)
                    .max()
                    .unwrap_or(since_uid);
                {
                    let mut state = self.state.lock().unwrap();
                    let entry = state.entry(key).or_insert(FolderState {
                        uidvalidity: poll.uidvalidity,
                        last_uid: 0,
                        idle_supported: false,
                        consecutive_failures: 0,
                    });
                    entry.uidvalidity = poll.uidvalidity;
                    entry.last_uid = newest_uid;
                    entry.idle_supported = poll.idle_supported;
                    entry.consecutive_failures = 0;
                }
                let _ = session
                    .idle(folder, Duration::from_secs(MAX_IDLE_SECONDS))
                    .await;
                let _ = session.logout().await;
            }
        }
        self.connected.store(any || !all_failed, Ordering::SeqCst);
        if all_failed {
            Err(EmoError::Channel("email inbound poll failed".into()))
        } else {
            Ok(())
        }
    }

    fn send_record(&self, conversation_id: &str, message_id: String, size: usize) -> SentRef {
        SentRef {
            channel: CHANNEL_ID.into(),
            conversation_id: conversation_id.to_owned(),
            message_id,
            timestamp: now_unix_ms(),
            size,
        }
    }

    async fn deliver(
        &self,
        account: &crate::config::EmailAccount,
        request: EmailSendRequest,
        body: &SecretBytes,
        reply_to: Option<&str>,
        conversation_id: &str,
        attachments: Vec<(String, Vec<u8>)>,
    ) -> EmoResult<SentRef> {
        // Resolve a reply target from either the namespaced thread field or
        // the common reply_to id. Only identifiers recorded from inbound mail
        // can supply a parent Message-ID; otherwise fail closed rather than
        // inventing threading headers.
        let thread_ref = request.thread.as_deref().or(reply_to);
        let parent = thread_ref.and_then(|id| self.threads.lock().unwrap().get(id).cloned());
        let to = if request.to.is_empty() {
            if let Some(parent) = &parent {
                vec![parent.rfc_message_id.clone()]
            } else {
                return Err(EmoError::InvalidInput(
                    "email send requires at least one recipient".into(),
                ));
            }
        } else {
            request.to.clone()
        };
        if to
            .iter()
            .any(|address| !crate::model::is_valid_address(address))
        {
            return Err(EmoError::InvalidInput(
                "email recipient address is invalid".into(),
            ));
        }
        if !request.bcc.is_empty() && !self.config.allow_bcc {
            return Err(EmoError::NotPermitted);
        }
        if !attachments.is_empty() && !self.config.allow_attachments {
            return Err(EmoError::NotPermitted);
        }
        let mut effective = request.clone();
        effective.to = to;
        let attachment_labels: Vec<String> = attachments
            .iter()
            .map(|(name, bytes)| format!("{}:{}", name, emo_core::hash_bytes(bytes)))
            .collect();
        let check = EmailSendRequest {
            from: Some(account.from.clone()),
            attachments: if effective.attachments.is_empty() {
                attachment_labels
            } else {
                effective.attachments.clone()
            },
            ..effective.clone()
        };
        if check.external() {
            let ttl = self.config.confirmation_ttl;
            let now = now_unix_ms();
            let mut valid = false;
            if let Some(confirm) = effective.confirm.as_deref() {
                let mut parts = confirm.split(':');
                let _prefix = parts.next();
                let digest_part = parts.next().unwrap_or("");
                let expires = parts.next().and_then(|value| value.parse::<i64>().ok());
                if let Some(expires) = expires
                    && expires > now.saturating_sub(CONFIRM_CLOCK_SKEW_MS)
                    && expires <= now.saturating_add(ttl.as_millis() as i64 + CONFIRM_CLOCK_SKEW_MS)
                {
                    for candidate in [
                        now_unix_ms().saturating_add(ttl.as_millis() as i64),
                        expires,
                    ] {
                        let expected = ConfirmationDigest::compute(&check, body, candidate);
                        let tail = expected
                            .token
                            .strip_prefix("email-send:")
                            .unwrap_or(&expected.token);
                        if tail == digest_part {
                            valid = true;
                            break;
                        }
                    }
                }
            }
            if !valid {
                return Err(EmoError::NotPermitted);
            }
        }
        let message_id_hash =
            &Sha256::digest(format!("{}:{}", account.from, now_unix_ms()).as_bytes())[..16];
        let message_id = format!("<{}@emo.local>", emo_core::hash_bytes(message_id_hash));
        let mut wire = String::new();
        let _ = writeln!(wire, "From: {}", account.from);
        let _ = writeln!(wire, "To: {}", effective.to.join(", "));
        if !effective.cc.is_empty() {
            let _ = writeln!(wire, "Cc: {}", effective.cc.join(", "));
        }
        if !effective.bcc.is_empty() {
            let _ = writeln!(wire, "Bcc: {}", effective.bcc.join(", "));
        }
        let _ = writeln!(
            wire,
            "Subject: {}",
            sanitize_header(effective.subject.as_deref().unwrap_or("(no subject)"))
        );
        let _ = writeln!(wire, "Message-ID: {message_id}");
        if let Some(parent) = &parent {
            let _ = writeln!(wire, "In-Reply-To: {}", parent.rfc_message_id);
            let _ = writeln!(wire, "References: {}", parent.rfc_message_id);
        }
        for (name, bytes) in &attachments {
            let _ = writeln!(
                wire,
                "X-Emo-Attachment-Name: {}; sha256={}",
                sanitize_name(name),
                emo_core::hash_bytes(bytes)
            );
        }
        wire.push_str("\r\n");
        let text = std::str::from_utf8(body.as_bytes())
            .map_err(|_| EmoError::InvalidInput("email body must be UTF-8".into()))?;
        wire.push_str(text);
        let wire = SecretBytes::from_text(wire);
        let mut session = self
            .smtp
            .connect(&account.smtp)
            .await
            .map_err(|error| EmoError::Channel(format!("email SMTP connect: {error}")))?;
        session.authenticate(&account.credentials).await?;
        let sent_id = session.submit(&wire).await?;
        let _ = session.quit().await;
        Ok(self.send_record(conversation_id, sent_id, body.len()))
    }
}

fn category(error: &EmoError) -> &'static str {
    match error {
        EmoError::MessageTooLarge { .. } => "oversize",
        EmoError::NotPermitted => "not_permitted",
        EmoError::NotFound => "not_found",
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::BudgetExceeded { .. } => "budget",
        _ => "channel_error",
    }
}

fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

#[async_trait]
impl EventSource for EmailChannel {
    fn id(&self) -> &str {
        CHANNEL_ID
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        self.receiver.lock().await.recv().await
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        let task = self.task.lock().await.take();
        if let Some(task) = task {
            task.abort();
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for EmailChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let request = parse_conversation(conversation_id)?;
        let account = self.config.resolve_identity(request.from.as_deref())?;
        self.deliver(
            account,
            request,
            text,
            reply_to,
            conversation_id,
            Vec::new(),
        )
        .await
    }

    async fn send_file(
        &self,
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if !self.config.allow_attachments {
            return Err(EmoError::NotPermitted);
        }
        let request = parse_conversation(conversation_id)?;
        let account = self.config.resolve_identity(request.from.as_deref())?;
        self.deliver(
            account,
            request,
            bytes,
            reply_to,
            conversation_id,
            vec![(sanitize_name(file_name), bytes.as_bytes().to_vec())],
        )
        .await
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "email attachment download is not enabled in the first version".into(),
        ))
    }
}

#[async_trait]
impl Channel for EmailChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: CHANNEL_ID.into(),
            display_name: DISPLAY_NAME.into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: !self.config.accounts.is_empty(),
            can_send_file: self.config.allow_attachments && !self.config.accounts.is_empty(),
            can_download: false,
        }
    }

    fn email_metadata(&self, message_id: &str) -> Option<serde_json::Value> {
        self.metadata
            .lock()
            .unwrap()
            .get(message_id)
            .and_then(|metadata| serde_json::to_value(metadata).ok())
    }

    async fn connect(&self) -> EmoResult<()> {
        let Some(channel) = self.weak.lock().unwrap().as_ref().and_then(Weak::upgrade) else {
            return Err(EmoError::Channel("email channel is being shut down".into()));
        };
        let stop = self.stop.subscribe();
        let task = tokio::spawn(async move { channel.run_poller(stop).await });
        *self.task.lock().await = Some(task);
        Ok(())
    }
}

/// Email conversation references are opaque to Harnesses. `to:` form carries
/// a JSON namespaced request; thread references resolve from the ring.
fn parse_conversation(conversation_id: &str) -> EmoResult<EmailSendRequest> {
    let Some(encoded) = conversation_id.strip_prefix("to:") else {
        return Err(EmoError::InvalidInput(
            "email conversation must be a thread id or to:<json>".into(),
        ));
    };
    let bytes = base64_decode(encoded)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| EmoError::InvalidInput("invalid email request".into()))
}

fn base64_decode(value: &str) -> EmoResult<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| EmoError::InvalidInput("invalid base64 email request".into()))
}

/// Public helper used by MCP/CLI to encode a namespaced email request.
pub fn encode_conversation(request: &EmailSendRequest) -> EmoResult<String> {
    use base64::Engine as _;
    let bytes = serde_json::to_vec(request)?;
    Ok(format!(
        "to:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    ))
}

/// Build a short-lived confirmation token for a send request.
pub fn confirmation_token(request: &EmailSendRequest, body: &SecretBytes, ttl: Duration) -> String {
    let expires = now_unix_ms().saturating_add(ttl.as_millis() as i64);
    let digest = ConfirmationDigest::compute(request, body, expires);
    format!("{}:{}", digest.token, expires)
}
