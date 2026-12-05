//! Unified `email` channel. Mailboxes, identities, and transports are internal.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmailPreparation, EmoError, EmoResult,
    EventSource, InboundMessage, SecretBytes, SentRef, hash_bytes, now_unix_ms,
};
use rand::RngCore;
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use zeroize::Zeroizing;

use crate::config::{EmailAccount, EmailConfig};
use crate::model::{
    EmailMessageMetadata, EmailSendRequest, RawEnvelope, address_list, parse_raw_envelope,
    sanitize_name,
};
use crate::transport::{ImapConnector, MAX_MESSAGES_PER_POLL, SmtpConnector};

pub const CHANNEL_ID: &str = "email";
pub const DISPLAY_NAME: &str = "邮件";
const EVENT_QUEUE_CAPACITY: usize = 256;
const STATE_CAPACITY: usize = 2_048;
const MAX_FOLDER_WORKERS: usize = 4;
const MAX_MESSAGES_PER_FOLDER_CYCLE: usize = 4_096;
const MAX_IDLE: Duration = Duration::from_secs(25);
const MAX_ATTACHMENTS: usize = 16;

#[derive(Debug)]
struct FolderState {
    uidvalidity: u64,
    last_uid: u64,
}

#[derive(Debug, Clone)]
struct ThreadTarget {
    account_id: String,
    rfc_message_id: String,
    references: Vec<String>,
    from: Option<String>,
    reply_to: Vec<String>,
}

impl ThreadTarget {
    fn from_metadata(metadata: &EmailMessageMetadata) -> Option<Self> {
        let from_addresses = address_list(metadata.from.as_deref());
        let from = if from_addresses.len() == 1 {
            from_addresses.into_iter().next()
        } else {
            None
        };
        Some(Self {
            account_id: metadata.account_id.clone(),
            rfc_message_id: normalize_message_id(metadata.rfc_message_id.as_deref()?),
            references: Vec::new(),
            from,
            reply_to: metadata.reply_to.clone(),
        })
    }
}

/// The body is deliberately not retained: SHA-256 binds it to the pending
/// intent. Approval capabilities live only in this process's memory.
struct PendingSend {
    account_id: String,
    request: EmailSendRequest,
    parent: Option<ThreadTarget>,
    body_hash: String,
    attachments: Vec<String>,
    expires_at_ms: i64,
    sequence: u64,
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
    pending: Mutex<HashMap<String, PendingSend>>,
    approvals: Mutex<HashMap<String, String>>,
    pending_sequence: AtomicU64,
    connected: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    weak: Mutex<Option<Weak<Self>>>,
    initial_backoff: Duration,
}

impl EmailChannel {
    /// Production constructor: every connection uses the real TLS transport.
    pub fn new(config: EmailConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Self::with_transports(
            config,
            Arc::new(crate::transport::TlsImapConnector::default()),
            Arc::new(crate::transport::TlsSmtpConnector::default()),
            Duration::from_secs(1),
        )
    }

    /// Deterministic network-free test seam.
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
            pending: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            pending_sequence: AtomicU64::new(0),
            connected: Arc::new(AtomicBool::new(false)),
            stop: watch::channel(false).0,
            task: tokio::sync::Mutex::new(None),
            weak: Mutex::new(None),
            initial_backoff,
        });
        *channel.weak.lock().unwrap() = Some(Arc::downgrade(&channel));
        Ok(channel)
    }

    #[doc(hidden)]
    pub fn enqueue_inbound(&self, message: InboundMessage) -> bool {
        self.sender.try_send(message).is_ok()
    }

    #[doc(hidden)]
    pub fn parse_inbound(
        &self,
        account_id: &str,
        raw: &RawEnvelope,
        uidvalidity: u64,
    ) -> EmoResult<(InboundMessage, EmailMessageMetadata)> {
        if !self
            .config
            .accounts
            .iter()
            .any(|account| account.account_id == account_id)
        {
            return Err(EmoError::NotFound);
        }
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
        self.remember_metadata(message_id, metadata.clone());
        Ok((message, metadata))
    }

    fn remember_thread(&self, metadata: &EmailMessageMetadata) {
        let Some(target) = ThreadTarget::from_metadata(metadata) else {
            return;
        };
        let mut threads = self.threads.lock().unwrap();
        threads.insert(metadata.thread_id.clone(), target);
        trim_map(&mut threads);
    }

    fn remember_metadata(&self, message_id: String, metadata: EmailMessageMetadata) {
        let mut map = self.metadata.lock().unwrap();
        map.insert(message_id, metadata);
        trim_map(&mut map);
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

    fn invalidate_uid_space(&self, account_id: &str, folder: &str) {
        let prefix = format!("{account_id}:{folder}:");
        let mut order = self.dedupe_order.lock().unwrap();
        order.retain(|key| !key.starts_with(&prefix));
        drop(order);
        let mut seen = self.dedupe.lock().unwrap();
        seen.retain(|key| !key.starts_with(&prefix));
    }

    async fn run_poller(self: Arc<Self>, stop: watch::Receiver<bool>) {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_FOLDER_WORKERS));
        let mut workers = JoinSet::new();
        for account in self.config.accounts.clone() {
            for folder in account.watched_folders.clone() {
                let channel = Arc::clone(&self);
                let account = account.clone();
                let permit = Arc::clone(&semaphore);
                let mut stopped = stop.clone();
                workers.spawn(async move {
                    let mut failures = 0_u32;
                    loop {
                        if *stopped.borrow() {
                            break;
                        }
                        let Ok(_permit) = permit.acquire().await else {
                            break;
                        };
                        if *stopped.borrow() {
                            break;
                        }
                        let result = channel.poll_folder(&account, &folder, &mut stopped).await;
                        drop(_permit);
                        match result {
                            Ok(true) => failures = 0,
                            Ok(false) => break,
                            Err(_) => failures = failures.saturating_add(1),
                        }
                        let delay = if failures == 0 {
                            channel.config.poll_interval
                        } else {
                            channel
                                .initial_backoff
                                .saturating_mul(1_u32 << (failures - 1).min(6))
                                .min(Duration::from_secs(60))
                        };
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            changed = stopped.changed() => {
                                if changed.is_err() || *stopped.borrow() { break; }
                            }
                        }
                    }
                });
            }
        }
        while workers.join_next().await.is_some() {}
        self.connected.store(false, Ordering::SeqCst);
    }

    /// Returns false on shutdown. IDLE is bounded to 25s and at most four
    /// folders hold a worker permit, so one silent mailbox cannot starve peers.
    async fn poll_folder(
        self: &Arc<Self>,
        account: &EmailAccount,
        folder: &str,
        stop: &mut watch::Receiver<bool>,
    ) -> EmoResult<bool> {
        let key = (account.account_id.clone(), folder.to_owned());
        let previous = {
            let state = self.state.lock().unwrap();
            state
                .get(&key)
                .map(|state| (state.uidvalidity, state.last_uid))
        };
        let mut session = self.imap.connect(&account.imap).await.map_err(|error| {
            EmoError::Channel(format!("email IMAP connect: {}", category(&error)))
        })?;
        session
            .authenticate(&account.credentials)
            .await
            .map_err(|error| EmoError::Channel(format!("email IMAP auth: {}", category(&error))))?;
        let selected = session.select(folder).await?.ok_or(EmoError::NotFound)?;
        let since_uid = match previous {
            Some((uidvalidity, last_uid)) if uidvalidity == selected => last_uid,
            Some(_) => {
                // Invalidate BEFORE issuing any UID command in the new space.
                self.state.lock().unwrap().remove(&key);
                self.invalidate_uid_space(&account.account_id, folder);
                0
            }
            None => 0,
        };
        let mut cursor = since_uid;
        let mut processed = 0_usize;
        let idle_supported;
        let backlog_remaining;
        loop {
            let poll = match session.poll_new(folder, cursor).await {
                Ok(poll) => poll,
                Err(error) => {
                    // A failed transition must never leave a cursor in an unproven
                    // UID space. Rebuild from zero on the next successful SELECT.
                    self.state.lock().unwrap().remove(&key);
                    self.invalidate_uid_space(&account.account_id, folder);
                    return Err(error);
                }
            };
            if poll.uidvalidity != selected {
                self.state.lock().unwrap().remove(&key);
                self.invalidate_uid_space(&account.account_id, folder);
                return Err(EmoError::Channel(
                    "email UIDVALIDITY changed during poll".into(),
                ));
            }
            self.connected.store(true, Ordering::SeqCst);
            let page_len = poll.envelopes.len();
            let page_full = page_len >= MAX_MESSAGES_PER_POLL;
            cursor = poll
                .envelopes
                .iter()
                .map(|envelope| envelope.uid)
                .max()
                .unwrap_or(cursor);
            let mut envelopes = poll.envelopes;
            envelopes.sort_by_key(|envelope| envelope.uid);
            for raw in envelopes {
                if *stop.borrow() {
                    let _ = session.logout().await;
                    return Ok(false);
                }
                match parse_raw_envelope(
                    &raw,
                    &account.account_id,
                    selected,
                    emo_core::DEFAULT_MAX_MESSAGE_BYTES,
                    None,
                ) {
                    Ok((envelope, body, attachments, metadata)) => {
                        let dedupe_key =
                            format!("{}:{}:{}:{}", account.account_id, folder, selected, raw.uid);
                        if self.is_duplicate(&dedupe_key) {
                            continue;
                        }
                        let message_id = envelope.message_id.clone();
                        let mut message = InboundMessage::new(envelope, body);
                        message.attachments = attachments;
                        self.remember_thread(&metadata);
                        self.remember_metadata(message_id, metadata);
                        if self.sender.send(message).await.is_err() {
                            let _ = session.logout().await;
                            return Ok(false);
                        }
                    }
                    Err(error) => tracing::warn!(account_id = %account.account_id,
                        uid = raw.uid, error = %category(&error), "email message rejected"),
                }
            }
            self.state.lock().unwrap().insert(
                key.clone(),
                FolderState {
                    uidvalidity: selected,
                    last_uid: cursor,
                },
            );
            processed = processed.saturating_add(page_len);
            if !page_full {
                idle_supported = poll.idle_supported;
                backlog_remaining = false;
                break;
            }
            if processed >= MAX_MESSAGES_PER_FOLDER_CYCLE {
                // Release the folder permit after a bounded burst. The advanced
                // cursor guarantees the next cycle resumes at the next UID.
                idle_supported = false;
                backlog_remaining = true;
                break;
            }
        }
        if backlog_remaining {
            let _ = session.logout().await;
            return Ok(true);
        }
        if idle_supported {
            let stop_requested = {
                let idle_control = session.idle_control();
                let idle = session.idle(folder, MAX_IDLE);
                tokio::pin!(idle);
                loop {
                    tokio::select! {
                        result = &mut idle => {
                            result?;
                            break false;
                        }
                        changed = stop.changed() => {
                            if changed.is_err() || *stop.borrow() {
                                let Some(control) = idle_control.as_ref() else {
                                    // Without cooperative cancellation, dropping the
                                    // session is the only safe way to leave IDLE.
                                    return Ok(false);
                                };
                                control.cancel().await?;
                                // Keep the same IDLE future alive until its tagged
                                // OK; dropping it would leave the server waiting.
                                let _ = idle.as_mut().await;
                                break true;
                            }
                        }
                    }
                }
            };
            if stop_requested {
                let _ = session.logout().await;
                return Ok(false);
            }
        }
        let _ = session.logout().await;
        Ok(true)
    }

    fn resolve_reply(
        &self,
        request: &EmailSendRequest,
        reply_to: Option<&str>,
    ) -> EmoResult<Option<ThreadTarget>> {
        let reference = request.thread.as_deref().or(reply_to);
        match reference {
            None => Ok(None),
            Some(reference) => {
                let target = if reference.starts_with("email:msg:") {
                    // A message reference is an exact reply target. Do not map it
                    // through the conversation id: a newer message may already
                    // occupy that thread's latest-target slot.
                    self.metadata
                        .lock()
                        .unwrap()
                        .get(reference)
                        .and_then(ThreadTarget::from_metadata)
                } else if reference.starts_with("email:conv:") {
                    self.threads.lock().unwrap().get(reference).cloned()
                } else {
                    None
                };
                target.map(Some).ok_or_else(|| {
                    EmoError::InvalidInput(
                        "email reply thread is unknown; provide explicit recipients".into(),
                    )
                })
            }
        }
    }

    fn recipients(
        &self,
        request: &EmailSendRequest,
        parent: Option<&ThreadTarget>,
    ) -> EmoResult<(Vec<String>, Vec<String>)> {
        if !request.to.is_empty() {
            return Ok((request.to.clone(), request.cc.clone()));
        }
        let parent = parent.ok_or_else(|| {
            EmoError::InvalidInput("email send requires at least one recipient".into())
        })?;
        // Reply-To is preferred, then From. Never reply-all: To/Cc are retained
        // for context only. The account identity itself is excluded.
        let mut to = if !parent.reply_to.is_empty() {
            parent.reply_to.clone()
        } else {
            parent.from.iter().cloned().collect::<Vec<_>>()
        };
        let identity = self
            .config
            .accounts
            .iter()
            .find(|account| account.account_id == parent.account_id)
            .map(|account| account.from.as_str())
            .unwrap_or_default();
        to.retain(|address| !address.eq_ignore_ascii_case(identity));
        if to.is_empty() {
            return Err(EmoError::InvalidInput(
                "email reply has no unambiguous external recipient; provide To explicitly".into(),
            ));
        }
        Ok((to, Vec::new()))
    }

    async fn prepare_email(
        &self,
        request: EmailSendRequest,
        body: &SecretBytes,
        attachments: Vec<(String, SecretBytes)>,
    ) -> EmoResult<EmailPreparation> {
        if request.draft.is_some() || request.confirm.is_some() {
            return Err(EmoError::InvalidInput(
                "email request is already prepared".into(),
            ));
        }
        if !attachments.is_empty() && !self.config.allow_attachments {
            return Err(EmoError::NotPermitted);
        }
        if !request.bcc.is_empty() && !self.config.allow_bcc {
            return Err(EmoError::NotPermitted);
        }
        let account = self.config.resolve_identity(request.from.as_deref())?;
        let parent = self.resolve_reply(&request, None)?;
        if parent
            .as_ref()
            .is_some_and(|parent| parent.account_id != account.account_id)
        {
            return Err(EmoError::NotPermitted);
        }
        let (to, cc) = self.recipients(&request, parent.as_ref())?;
        let mut bound = request.clone();
        bound.to = to;
        bound.cc = cc;
        bound.from = Some(account.from.clone());
        bound.confirm = None;
        bound.draft = None;
        validate_addresses(&bound)?;
        if !account.external_recipients.is_empty()
            && bound
                .to
                .iter()
                .chain(&bound.cc)
                .chain(&bound.bcc)
                .any(|address| !account.allows_external_recipient(address))
        {
            return Err(EmoError::NotPermitted);
        }
        if bound.to.is_empty() {
            return Err(EmoError::InvalidInput(
                "email send requires a recipient".into(),
            ));
        }
        let labels = attachments
            .iter()
            .map(|(name, bytes)| {
                format!("{}:{}", sanitize_name(name), hash_bytes(bytes.as_bytes()))
            })
            .collect::<Vec<_>>();
        if !bound.attachments.is_empty() && labels != bound.attachments {
            return Err(EmoError::InvalidInput(
                "email attachment labels do not match bytes".into(),
            ));
        }
        if labels.len() > MAX_ATTACHMENTS {
            return Err(EmoError::MessageTooLarge {
                size: labels.len(),
                limit: MAX_ATTACHMENTS,
            });
        }
        let draft_id = format!("email:draft:{}", random_handle());
        let confirmation = format!("email:approval:{}", random_handle());
        let expires_at_ms =
            now_unix_ms().saturating_add(self.config.confirmation_ttl.as_millis() as i64);
        self.prune_pending(now_unix_ms());
        self.pending.lock().unwrap().insert(
            draft_id.clone(),
            PendingSend {
                account_id: account.account_id.clone(),
                request: bound,
                parent,
                body_hash: hash_bytes(body.as_bytes()),
                attachments: labels,
                expires_at_ms,
                sequence: self.pending_sequence.fetch_add(1, Ordering::Relaxed),
            },
        );
        self.approvals
            .lock()
            .unwrap()
            .insert(confirmation.clone(), draft_id.clone());
        self.trim_pending();
        Ok(EmailPreparation {
            conversation_id: draft_id,
            confirmation,
        })
    }

    fn trim_pending(&self) {
        loop {
            let excess = {
                let pending = self.pending.lock().unwrap();
                if pending.len() <= STATE_CAPACITY {
                    break;
                }
                pending
                    .iter()
                    .min_by_key(|(_, pending)| pending.sequence)
                    .map(|(draft, _)| draft.clone())
            };
            let Some(draft) = excess else { break };
            self.pending.lock().unwrap().remove(&draft);
            self.approvals
                .lock()
                .unwrap()
                .retain(|_, target| *target != draft);
        }
    }

    fn prune_pending(&self, now: i64) {
        let mut expired = Vec::new();
        for (draft, pending) in self.pending.lock().unwrap().iter() {
            if pending.expires_at_ms <= now {
                expired.push(draft.clone());
            }
        }
        for draft in expired {
            self.pending.lock().unwrap().remove(&draft);
            self.approvals
                .lock()
                .unwrap()
                .retain(|_, target| *target != draft);
        }
    }

    async fn deliver_prepared(
        &self,
        draft_id: &str,
        confirmation: Option<&str>,
        body: &SecretBytes,
        attachments: Vec<(String, SecretBytes)>,
    ) -> EmoResult<SentRef> {
        self.prune_pending(now_unix_ms());
        let confirmation = confirmation.ok_or(EmoError::NotPermitted)?;
        {
            let mut approvals = self.approvals.lock().unwrap();
            let approved_draft = approvals
                .get(confirmation)
                .cloned()
                .ok_or(EmoError::NotPermitted)?;
            if approved_draft.as_str() != draft_id {
                return Err(EmoError::NotPermitted);
            }
            // Consume before any network operation: retries require a fresh approval.
            approvals.remove(confirmation);
        }
        let pending = self
            .pending
            .lock()
            .unwrap()
            .remove(draft_id)
            .ok_or(EmoError::NotPermitted)?;
        let actual = attachments
            .iter()
            .map(|(name, bytes)| {
                format!("{}:{}", sanitize_name(name), hash_bytes(bytes.as_bytes()))
            })
            .collect::<Vec<_>>();
        if pending.expires_at_ms <= now_unix_ms()
            || !bool::from(
                pending
                    .body_hash
                    .as_bytes()
                    .ct_eq(hash_bytes(body.as_bytes()).as_bytes()),
            )
            || actual != pending.attachments
        {
            return Err(EmoError::NotPermitted);
        }
        let account = self
            .config
            .accounts
            .iter()
            .find(|account| account.account_id == pending.account_id)
            .ok_or(EmoError::NotPermitted)?;
        let request = pending.request;
        let (to, cc) = self.recipients(&request, pending.parent.as_ref())?;
        let sent_id = submit(
            self,
            account,
            &request,
            &to,
            &cc,
            pending.parent.as_ref(),
            body,
            &attachments,
        )
        .await?;
        Ok(self.send_record(draft_id, sent_id, body.len()))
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
}

fn trim_map<K: Clone + Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    if map.len() > STATE_CAPACITY {
        let excess = map.len() - STATE_CAPACITY;
        let keys = map.keys().take(excess).cloned().collect::<Vec<_>>();
        for key in keys {
            map.remove(&key);
        }
    }
}

fn validate_addresses(request: &EmailSendRequest) -> EmoResult<()> {
    for address in request.to.iter().chain(&request.cc).chain(&request.bcc) {
        if !crate::model::is_valid_address(address) {
            return Err(EmoError::InvalidInput(
                "email recipient address is invalid".into(),
            ));
        }
    }
    if request.to.is_empty() {
        return Err(EmoError::InvalidInput(
            "email send requires at least one To recipient".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn submit(
    channel: &EmailChannel,
    account: &EmailAccount,
    request: &EmailSendRequest,
    to: &[String],
    cc: &[String],
    parent: Option<&ThreadTarget>,
    body: &SecretBytes,
    attachments: &[(String, SecretBytes)],
) -> EmoResult<String> {
    // A file send carries its bytes solely in the attachment part; text sends
    // require UTF-8. Raw non-UTF-8 attachment bytes are never interpreted.
    let text = if attachments.is_empty() {
        std::str::from_utf8(body.as_bytes())
            .map_err(|_| EmoError::InvalidInput("email text must be UTF-8".into()))?
    } else {
        ""
    };
    let nonce = random_handle();
    let message_id = format!("<{nonce}@emo.local>");
    let boundary = format!("emo-{nonce}");
    // Compute an upper bound before allocating: a growing `Zeroizing<String>`
    // would otherwise free an unzeroized copy of the MIME body on reallocation.
    let mut wire_capacity = 1_024_usize;
    wire_capacity = wire_capacity.saturating_add(account.from.len());
    wire_capacity = wire_capacity.saturating_add(to.iter().map(String::len).sum::<usize>());
    wire_capacity = wire_capacity.saturating_add(cc.iter().map(String::len).sum::<usize>());
    wire_capacity = wire_capacity.saturating_add(
        request
            .subject
            .as_deref()
            .map(str::len)
            .unwrap_or("(no subject)".len()),
    );
    wire_capacity = wire_capacity.saturating_add(message_id.len());
    wire_capacity = wire_capacity.saturating_add(boundary.len());
    if let Some(parent) = parent {
        wire_capacity = wire_capacity.saturating_add(parent.rfc_message_id.len());
        wire_capacity =
            wire_capacity.saturating_add(parent.references.iter().map(String::len).sum::<usize>());
    }
    wire_capacity = wire_capacity.saturating_add(text.len());
    for (name, bytes) in attachments {
        let encoded_len = bytes
            .len()
            .checked_add(2)
            .and_then(|value| value.checked_div(3))
            .and_then(|value| value.checked_mul(4))
            .ok_or_else(|| EmoError::InvalidInput("email attachment is too large".into()))?;
        let wrapped_len = encoded_len.saturating_add(encoded_len.saturating_add(75) / 76 * 2);
        wire_capacity = wire_capacity
            .saturating_add(wrapped_len)
            .saturating_add(name.len())
            .saturating_add(256);
    }
    let mut wire = Zeroizing::new(String::with_capacity(wire_capacity));
    let _ = writeln!(wire, "From: {}\r", account.from);
    let _ = writeln!(wire, "To: {}\r", to.join(", "));
    if !cc.is_empty() {
        let _ = writeln!(wire, "Cc: {}\r", cc.join(", "));
    }
    let _ = writeln!(
        wire,
        "Subject: {}\r",
        sanitize_header(request.subject.as_deref().unwrap_or("(no subject)"))
    );
    let _ = writeln!(wire, "Message-ID: {message_id}\r");
    let _ = writeln!(wire, "MIME-Version: 1.0\r");
    if let Some(parent) = parent {
        let rfc_id = format!("<{}>", sanitize_header(&parent.rfc_message_id));
        let _ = writeln!(wire, "In-Reply-To: {rfc_id}\r");
        if parent.references.is_empty() {
            let _ = writeln!(wire, "References: {rfc_id}\r");
        } else {
            let references = parent
                .references
                .iter()
                .map(|value| sanitize_header(value))
                .collect::<Vec<_>>()
                .join(" ");
            let _ = writeln!(wire, "References: {references} {rfc_id}\r");
        }
    }
    if attachments.is_empty() {
        let _ = write!(wire, "Content-Type: text/plain; charset=utf-8\r\n\r\n");
        wire.push_str(text);
    } else {
        let _ = write!(
            wire,
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n"
        );
        let _ = write!(
            wire,
            "--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n"
        );
        for (name, bytes) in attachments {
            let encoded =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes()));
            let _ = write!(
                wire,
                "--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"{}\"\r\n\r\n",
                sanitize_name(name)
            );
            for line in encoded.as_bytes().chunks(76) {
                wire.push_str(
                    std::str::from_utf8(line)
                        .map_err(|_| EmoError::InvalidInput("attachment encoding failed".into()))?,
                );
                wire.push_str("\r\n");
            }
        }
        let _ = write!(wire, "--{boundary}--\r\n");
    }
    let wire = SecretBytes::from_zeroizing(Zeroizing::new(std::mem::take(&mut *wire).into_bytes()));
    let mut session =
        channel.smtp.connect(&account.smtp).await.map_err(|error| {
            EmoError::Channel(format!("email SMTP connect: {}", category(&error)))
        })?;
    session
        .authenticate(&account.credentials)
        .await
        .map_err(|error| EmoError::Channel(format!("email SMTP auth: {}", category(&error))))?;
    let mut recipients = to.to_vec();
    recipients.extend(cc.iter().cloned());
    recipients.extend(request.bcc.iter().cloned());
    let result = session
        .submit(&wire, account.from.as_str(), &recipients)
        .await;
    let _ = session.quit().await;
    result
}

fn random_handle() -> String {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn normalize_message_id(value: &str) -> String {
    // Message-ID local parts are case-sensitive; only framing is normalized.
    value
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned()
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
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.connected.store(false, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        self.approvals.lock().unwrap().clear();
    }
}

#[async_trait]
impl ChannelSender for EmailChannel {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let _ = reply_to;
        Err(EmoError::InvalidInput(
            "email send requires an IPC prepared request".into(),
        ))
    }
    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::InvalidInput(
            "email send requires an IPC prepared request".into(),
        ))
    }
    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::NotPermitted)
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
    async fn prepare_email(
        &self,
        request: &serde_json::Value,
        body: &SecretBytes,
        file_name: Option<&str>,
    ) -> EmoResult<EmailPreparation> {
        let request = serde_json::from_value::<EmailSendRequest>(request.clone())
            .map_err(|_| EmoError::InvalidInput("invalid email request".into()))?;
        let attachments = file_name
            .map(|name| vec![(sanitize_name(name), body.clone())])
            .unwrap_or_default();
        self.prepare_email(request, body, attachments).await
    }
    async fn send_email_prepared(
        &self,
        conversation_id: &str,
        confirmation: &str,
        body: &SecretBytes,
        file_name: Option<&str>,
    ) -> EmoResult<SentRef> {
        let attachments = file_name
            .map(|name| vec![(sanitize_name(name), body.clone())])
            .unwrap_or_default();
        self.deliver_prepared(conversation_id, Some(confirmation), body, attachments)
            .await
    }
    async fn connect(&self) -> EmoResult<()> {
        // Serialize the entire lifecycle transition. Otherwise concurrent
        // callers can both observe no task and leave an untracked poller alive.
        let mut slot = self.task.lock().await;
        if slot.is_some() {
            return Ok(());
        }
        let Some(channel) = self.weak.lock().unwrap().as_ref().and_then(Weak::upgrade) else {
            return Err(EmoError::Channel("email channel is being shut down".into()));
        };
        let stop = self.stop.subscribe();
        let task = tokio::spawn(async move { channel.run_poller(stop).await });
        *slot = Some(task);
        Ok(())
    }
}
