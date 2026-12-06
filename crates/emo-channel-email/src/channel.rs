//! Unified `email` channel. Mailboxes, identities, and transports are internal.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmailApprovalReview, EmailPreparation,
    EmoError, EmoResult, EventSource, InboundMessage, SecretBytes, SentRef, hash_bytes,
    now_unix_ms,
};
use rand::RngCore;
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use zeroize::Zeroizing;

use crate::config::{EmailAccount, EmailConfig};
use crate::model::{
    EmailMessageMetadata, EmailSendRequest, RawEnvelope, address_list, parse_raw_envelope,
    sanitize_name, transport_copy_key, transport_space_key,
};
use crate::transport::{ImapConnector, MAX_MESSAGES_PER_POLL, SmtpConnector};

pub const CHANNEL_ID: &str = "email";
pub const DISPLAY_NAME: &str = "邮件";
const EVENT_QUEUE_CAPACITY: usize = 256;
const STATE_CAPACITY: usize = 2_048;
const METADATA_BYTE_CAPACITY: usize = 4 * 1024 * 1024;
const PENDING_BYTE_CAPACITY: usize = 8 * 1024 * 1024;
const MAX_FOLDER_WORKERS: usize = 4;
const CONNECTED_FAILURE_THRESHOLD: u32 = 3;
// Bound UID work even if a page contains no messages (expunged or sparse UIDs).
const MAX_UID_WINDOWS_PER_FOLDER_CYCLE: usize = 16;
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
            references: metadata.references.clone(),
            from,
            reply_to: metadata.reply_to.clone(),
        })
    }
}

/// The body is deliberately not retained: SHA-256 binds it to the pending
/// intent. Every external send, text or attachment, requires a host-issued,
/// exact-binding, single-use owner approval artifact.
struct PendingSend {
    account_id: String,
    request: EmailSendRequest,
    parent: Option<ThreadTarget>,
    body_hash: String,
    attachments: Vec<String>,
    expires_at_ms: i64,
    approval: Option<EmailApprovalArtifact>,
}

/// Host/daemon-owned proof of one owner approval. It is never accepted from an
/// IPC request and is consumed by the first delivery attempt.
#[derive(Debug, Clone)]
struct EmailApprovalArtifact {
    binding: String,
    approved_at_ms: i64,
    expires_at_ms: i64,
}

trait CacheValue {
    fn heap_bytes(&self) -> usize;
}

fn string_heap_bytes(value: &String) -> usize {
    value.capacity()
}

fn option_string_heap_bytes(value: Option<&String>) -> usize {
    value.map(string_heap_bytes).unwrap_or(0)
}

fn string_vec_heap_bytes(values: &Vec<String>) -> usize {
    values.capacity() * std::mem::size_of::<String>()
        + values.iter().map(string_heap_bytes).sum::<usize>()
}

impl CacheValue for () {
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl CacheValue for EmailMessageMetadata {
    fn heap_bytes(&self) -> usize {
        string_heap_bytes(&self.account_id)
            + string_heap_bytes(&self.folder)
            + option_string_heap_bytes(self.rfc_message_id.as_ref())
            + string_vec_heap_bytes(&self.references)
            + string_heap_bytes(&self.thread_id)
            + option_string_heap_bytes(self.from.as_ref())
            + string_vec_heap_bytes(&self.to)
            + string_vec_heap_bytes(&self.cc)
            + string_vec_heap_bytes(&self.reply_to)
            + option_string_heap_bytes(self.subject.as_ref())
            + string_vec_heap_bytes(&self.attachment_names)
            + option_string_heap_bytes(self.identity_hint.as_ref())
    }
}

impl CacheValue for ThreadTarget {
    fn heap_bytes(&self) -> usize {
        string_heap_bytes(&self.account_id)
            + string_heap_bytes(&self.rfc_message_id)
            + string_vec_heap_bytes(&self.references)
            + option_string_heap_bytes(self.from.as_ref())
            + string_vec_heap_bytes(&self.reply_to)
    }
}

impl CacheValue for EmailSendRequest {
    fn heap_bytes(&self) -> usize {
        option_string_heap_bytes(self.from.as_ref())
            + string_vec_heap_bytes(&self.to)
            + string_vec_heap_bytes(&self.cc)
            + string_vec_heap_bytes(&self.bcc)
            + option_string_heap_bytes(self.subject.as_ref())
            + option_string_heap_bytes(self.thread.as_ref())
            + string_vec_heap_bytes(&self.attachments)
            + option_string_heap_bytes(self.confirm.as_ref())
            + option_string_heap_bytes(self.draft.as_ref())
    }
}

impl CacheValue for PendingSend {
    fn heap_bytes(&self) -> usize {
        string_heap_bytes(&self.account_id)
            + self.request.heap_bytes()
            + self
                .parent
                .as_ref()
                .map(ThreadTarget::heap_bytes)
                .unwrap_or(0)
            + string_heap_bytes(&self.body_hash)
            + string_vec_heap_bytes(&self.attachments)
            + self
                .approval
                .as_ref()
                .map(|approval| string_heap_bytes(&approval.binding))
                .unwrap_or(0)
    }
}

struct CacheEntry<V> {
    value: V,
    bytes: usize,
}

/// Count- and byte-bounded in-memory cache with deterministic oldest-first
/// eviction. Replacing a key refreshes its age. Byte accounting includes both
/// key copies, value/vector inline storage, container capacity slack, and
/// conservative string capacities.
struct ByteBoundedCache<V: CacheValue> {
    entries: HashMap<String, CacheEntry<V>>,
    order: VecDeque<String>,
    bytes: usize,
    max_bytes: usize,
}

impl<V: CacheValue> ByteBoundedCache<V> {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.entries.get(key).map(|entry| &entry.value)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        self.entries.get_mut(key).map(|entry| &mut entry.value)
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.entries.iter().map(|(key, entry)| (key, &entry.value))
    }

    /// Returns false when the value alone exceeds the byte budget. Callers that
    /// expose a handle must fail closed instead of returning an unusable handle.
    fn insert(&mut self, key: String, value: V) -> bool {
        let bytes = Self::entry_bytes(&key, &value);
        if bytes > self.max_bytes {
            self.remove(&key);
            return false;
        }
        self.remove(&key);
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries
            .insert(key.clone(), CacheEntry { value, bytes });
        self.order.push_back(key);
        self.trim();
        true
    }

    fn remove(&mut self, key: &str) -> Option<V> {
        let position = self.order.iter().position(|candidate| candidate == key)?;
        self.order.remove(position);
        let entry = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        Some(entry.value)
    }

    fn refresh(&mut self, key: &str) {
        let Some((stored_key, entry)) = self.entries.get_key_value(key) else {
            return;
        };
        let bytes = Self::entry_bytes(stored_key, &entry.value);
        if bytes > self.max_bytes {
            self.remove(key);
            return;
        }
        let previous = entry.bytes;
        self.bytes = self.bytes.saturating_sub(previous).saturating_add(bytes);
        if let Some(entry) = self.entries.get_mut(key) {
            entry.bytes = bytes;
        }
        self.trim();
    }

    fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let keys = self.order.iter().cloned().collect::<Vec<_>>();
        for key in keys {
            if !keep(&key) {
                self.remove(&key);
            }
        }
    }

    fn trim(&mut self) {
        while self.order.len() > STATE_CAPACITY || self.bytes > self.max_bytes {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
        }
    }

    fn entry_bytes(key: &String, value: &V) -> usize {
        key.capacity()
            .saturating_mul(2)
            // One inline String in each live container, plus slack for the
            // hash table and deque capacities below the 2,048-entry count cap.
            .saturating_add(std::mem::size_of::<String>().saturating_mul(3))
            // One live CacheEntry plus hash-table capacity slack.
            .saturating_add(std::mem::size_of::<CacheEntry<V>>().saturating_mul(2))
            // Hash control bytes, alignment, and allocator rounding.
            .saturating_add(64)
            .saturating_add(value.heap_bytes())
    }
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
    /// Metadata-only poison keys. A failed UID is never fetched again in this
    /// UIDVALIDITY space, while the bounded cache prevents unbounded growth.
    quarantine: Mutex<ByteBoundedCache<()>>,
    threads: Mutex<ByteBoundedCache<ThreadTarget>>,
    metadata: Mutex<ByteBoundedCache<EmailMessageMetadata>>,
    pending: Mutex<ByteBoundedCache<PendingSend>>,
    // Production has no trustworthy owner-provenance surface, so this is always
    // false. The deterministic test seam may enable it without exposing an IPC
    // approval path; see `with_transports`.
    deterministic_owner_approval: bool,
    connected: Arc<AtomicBool>,
    healthy_folders: Arc<AtomicUsize>,
    stop: watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    weak: Mutex<Option<Weak<Self>>>,
    initial_backoff: Duration,
}

impl EmailChannel {
    /// Production constructor: every connection uses the real TLS transport.
    /// No owner-provenance surface is installed, so external sends fail closed
    /// with [`EmoError::HumanApprovalUnavailable`].
    pub fn new(config: EmailConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        if config.accounts.is_empty() {
            return Self::construct(
                config,
                Arc::new(crate::transport::mock::MockImapConnector::default()),
                Arc::new(crate::transport::mock::MockSmtpConnector::default()),
                Duration::from_secs(1),
                false,
            );
        }
        // OAuth settings are global process configuration. Validate them at
        // startup whenever any configured account selects OAuth2; app-password
        // accounts never consume or silently degrade an invalid OAuth provider.
        let oauth_selected = config.accounts.iter().any(|account| {
            matches!(
                &account.credentials,
                crate::transport::AuthCredentials::OAuth2(_)
            )
        });
        let imap = crate::transport::TlsImapConnector::from_env(oauth_selected)?;
        let smtp = crate::transport::TlsSmtpConnector::from_env(oauth_selected)?;
        Self::construct(
            config,
            Arc::new(imap),
            Arc::new(smtp),
            Duration::from_secs(1),
            false,
        )
    }

    pub(crate) fn construct(
        mut config: EmailConfig,
        imap: Arc<dyn ImapConnector>,
        smtp: Arc<dyn SmtpConnector>,
        initial_backoff: Duration,
        deterministic_owner_approval: bool,
    ) -> EmoResult<Arc<Self>> {
        crate::config::canonicalize_watched_folders(&mut config);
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
            quarantine: Mutex::new(ByteBoundedCache::new(METADATA_BYTE_CAPACITY)),
            threads: Mutex::new(ByteBoundedCache::new(METADATA_BYTE_CAPACITY)),
            metadata: Mutex::new(ByteBoundedCache::new(METADATA_BYTE_CAPACITY)),
            pending: Mutex::new(ByteBoundedCache::new(PENDING_BYTE_CAPACITY)),
            deterministic_owner_approval,
            connected: Arc::new(AtomicBool::new(false)),
            healthy_folders: Arc::new(AtomicUsize::new(0)),
            stop: watch::channel(false).0,
            task: tokio::sync::Mutex::new(None),
            weak: Mutex::new(None),
            initial_backoff,
        });
        *channel.weak.lock().unwrap() = Some(Arc::downgrade(&channel));
        Ok(channel)
    }

    /// Deterministic network-free test seam. This symbol is compiled only for
    /// this crate's tests or the explicit `test-support` feature. It installs a
    /// deterministic in-process owner approval stub for transport regressions;
    /// it is not a human-provenance mechanism and is never used by production.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_transports(
        config: EmailConfig,
        imap: Arc<dyn ImapConnector>,
        smtp: Arc<dyn SmtpConnector>,
        initial_backoff: Duration,
    ) -> EmoResult<Arc<Self>> {
        Self::construct(config, imap, smtp, initial_backoff, true)
    }

    /// Deterministic approval seam for cross-crate transport regressions. Like
    /// [`Self::with_transports`], it exists only with `test-support` and cannot
    /// be reached through production IPC or a Harness-facing command.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn approve_email_for_test(&self, draft_id: &str) -> EmoResult<()> {
        self.approve_email(draft_id).await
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
    }

    fn remember_metadata(&self, message_id: String, metadata: EmailMessageMetadata) {
        let mut map = self.metadata.lock().unwrap();
        map.insert(message_id, metadata);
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

    fn is_quarantined(&self, key: &str) -> bool {
        self.quarantine.lock().unwrap().contains_key(key)
    }

    fn quarantine_uid(&self, key: String) {
        self.quarantine.lock().unwrap().insert(key, ());
    }

    fn has_quarantined_uids(&self) -> bool {
        !self.quarantine.lock().unwrap().is_empty()
    }

    fn invalidate_uid_space(&self, account_id: &str, folder: &str) {
        let prefix = format!("{}:", transport_space_key(account_id, folder));
        let mut order = self.dedupe_order.lock().unwrap();
        order.retain(|key| !key.starts_with(&prefix));
        drop(order);
        let mut seen = self.dedupe.lock().unwrap();
        seen.retain(|key| !key.starts_with(&prefix));
        drop(seen);
        self.quarantine
            .lock()
            .unwrap()
            .retain(|key| !key.starts_with(&prefix));
    }

    async fn run_poller(self: Arc<Self>, stop: watch::Receiver<bool>) {
        self.healthy_folders.store(0, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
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
                    let mut healthy = false;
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
                            Ok(true) => {
                                failures = 0;
                                if !healthy {
                                    healthy = true;
                                    channel.healthy_folders.fetch_add(1, Ordering::SeqCst);
                                    channel.connected.store(true, Ordering::SeqCst);
                                }
                            }
                            Ok(false) => break,
                            Err(_) => {
                                failures = failures.saturating_add(1);
                                if healthy && failures >= CONNECTED_FAILURE_THRESHOLD {
                                    healthy = false;
                                    channel.healthy_folders.fetch_sub(1, Ordering::SeqCst);
                                    channel.connected.store(
                                        channel.healthy_folders.load(Ordering::SeqCst) > 0,
                                        Ordering::SeqCst,
                                    );
                                }
                            }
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
                    if healthy {
                        channel.healthy_folders.fetch_sub(1, Ordering::SeqCst);
                        channel.connected.store(
                            channel.healthy_folders.load(Ordering::SeqCst) > 0,
                            Ordering::SeqCst,
                        );
                    }
                });
            }
        }
        while workers.join_next().await.is_some() {}
        self.healthy_folders.store(0, Ordering::SeqCst);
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
        let folder = crate::config::canonical_folder_name(folder);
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
        let mut idle_supported = false;
        let mut backlog_remaining = false;
        for _ in 0..MAX_UID_WINDOWS_PER_FOLDER_CYCLE {
            if *stop.borrow() {
                let _ = session.logout().await;
                return Ok(false);
            }
            let poll = match session.poll_new(folder, cursor).await {
                Ok(poll) => poll,
                Err(error) => {
                    // SELECT already proved the UID space. A transient poll
                    // failure does not invalidate the last committed cursor or
                    // dedupe state; retry from that cursor after reconnecting.
                    let _ = session.logout().await;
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
            if poll.failed_uids.len() > MAX_MESSAGES_PER_POLL
                || poll
                    .failed_uids
                    .iter()
                    .any(|uid| *uid <= cursor || *uid > poll.search_cursor)
            {
                let _ = session.logout().await;
                return Err(EmoError::Channel(
                    "email IMAP fetch failure set is invalid".into(),
                ));
            }
            for uid in poll.failed_uids {
                let quarantine_key = transport_copy_key(&account.account_id, folder, selected, uid);
                tracing::warn!(account_id = %account.account_id, uid,
                    error = %"fetch_rejected", "email message quarantined");
                self.quarantine_uid(quarantine_key);
            }
            backlog_remaining = poll.backlog_remaining;
            if poll.search_cursor < cursor || (backlog_remaining && poll.search_cursor == cursor) {
                // The server reported no forward progress in an already proven
                // UID space. Keep the last committed state and fail this cycle
                // rather than replaying delivered mail from zero.
                let _ = session.logout().await;
                return Err(EmoError::Channel(
                    "email IMAP search cursor did not advance".into(),
                ));
            }
            cursor = poll.search_cursor;
            let mut envelopes = poll.envelopes;
            envelopes.sort_by_key(|envelope| envelope.uid);
            for raw in envelopes {
                if *stop.borrow() {
                    let _ = session.logout().await;
                    return Ok(false);
                }
                let dedupe_key = transport_copy_key(&account.account_id, folder, selected, raw.uid);
                if self.is_quarantined(&dedupe_key) {
                    continue;
                }
                match parse_raw_envelope(
                    &raw,
                    &account.account_id,
                    selected,
                    emo_core::DEFAULT_MAX_MESSAGE_BYTES,
                    None,
                ) {
                    Ok((envelope, body, attachments, metadata)) => {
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
                    Err(error) => {
                        tracing::warn!(account_id = %account.account_id,
                            uid = raw.uid, error = %category(&error), "email message quarantined");
                        self.quarantine_uid(dedupe_key);
                    }
                }
            }
            self.state.lock().unwrap().insert(
                key.clone(),
                FolderState {
                    uidvalidity: selected,
                    last_uid: cursor,
                },
            );
            if !backlog_remaining {
                idle_supported = poll.idle_supported;
                break;
            }
        }
        if backlog_remaining {
            // Yield the permit and resume at the committed cursor next cycle.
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
        if account.external_recipients.is_empty()
            || bound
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
        let now_ms = now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(self.config.confirmation_ttl.as_millis() as i64);
        self.prune_pending(now_ms);
        let pending = PendingSend {
            account_id: account.account_id.clone(),
            request: bound,
            parent,
            body_hash: hash_bytes(body.as_bytes()),
            attachments: labels,
            expires_at_ms,
            approval: None,
        };
        let size = ByteBoundedCache::<PendingSend>::entry_bytes(&draft_id, &pending);
        if !self
            .pending
            .lock()
            .unwrap()
            .insert(draft_id.clone(), pending)
        {
            return Err(EmoError::MessageTooLarge {
                size,
                limit: PENDING_BYTE_CAPACITY,
            });
        }
        Ok(EmailPreparation {
            conversation_id: draft_id,
        })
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
        }
    }

    fn approval_review(&self, draft_id: &str) -> Option<EmailApprovalReview> {
        self.prune_pending(now_unix_ms());
        let pending = self.pending.lock().unwrap();
        let send = pending.get(draft_id)?;
        Some(EmailApprovalReview {
            account_id: send.account_id.clone(),
            from: send.request.from.clone().unwrap_or_default(),
            to: send.request.to.clone(),
            cc: send.request.cc.clone(),
            bcc: send.request.bcc.clone(),
            subject: send.request.subject.clone(),
            body_sha256: send.body_hash.clone(),
            attachments: send.attachments.clone(),
            expires_at_ms: send.expires_at_ms,
        })
    }

    async fn approve_email(&self, draft_id: &str) -> EmoResult<()> {
        // There is no production surface that can prove a human made this
        // decision. The deterministic stub exists only for network-free tests.
        if !self.deterministic_owner_approval {
            return Err(EmoError::HumanApprovalUnavailable);
        }
        let now_ms = now_unix_ms();
        self.prune_pending(now_ms);
        let mut pending = self.pending.lock().unwrap();
        let send = pending.get_mut(draft_id).ok_or(EmoError::NotPermitted)?;
        if send.approval.is_some() || send.expires_at_ms <= now_ms {
            return Err(EmoError::NotPermitted);
        }
        let binding = approval_binding(draft_id, send);
        let expires_at_ms = send.expires_at_ms;
        send.approval = Some(EmailApprovalArtifact {
            binding,
            approved_at_ms: now_ms,
            expires_at_ms,
        });
        pending.refresh(draft_id);
        if !pending.contains_key(draft_id) {
            return Err(EmoError::NotPermitted);
        }
        Ok(())
    }

    fn missing_approval_error() -> EmoError {
        // The typed result is part of the Harness-facing contract even when a
        // deterministic test seam can install an approval in process.
        EmoError::HumanApprovalUnavailable
    }

    fn authorize_email_send(
        &self,
        draft_id: &str,
        body: &SecretBytes,
        attachments: &[(String, SecretBytes)],
    ) -> EmoResult<()> {
        let now_ms = now_unix_ms();
        self.prune_pending(now_ms);
        let pending = self.pending.lock().unwrap();
        let send = pending.get(draft_id).ok_or(EmoError::NotPermitted)?;
        if send.approval.is_none() {
            return Err(Self::missing_approval_error());
        }
        self.validate_pending_send(draft_id, send, body, attachments, now_ms)
    }

    fn validate_pending_send(
        &self,
        draft_id: &str,
        pending: &PendingSend,
        body: &SecretBytes,
        attachments: &[(String, SecretBytes)],
        now_ms: i64,
    ) -> EmoResult<()> {
        let approval = pending
            .approval
            .as_ref()
            .ok_or_else(Self::missing_approval_error)?;
        let actual = attachments
            .iter()
            .map(|(name, bytes)| {
                format!("{}:{}", sanitize_name(name), hash_bytes(bytes.as_bytes()))
            })
            .collect::<Vec<_>>();
        if approval.binding != approval_binding(draft_id, pending)
            || approval.expires_at_ms <= now_ms
            || approval.approved_at_ms > now_ms
            || pending.expires_at_ms <= now_ms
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
        Ok(())
    }

    async fn deliver_prepared(
        &self,
        draft_id: &str,
        body: &SecretBytes,
        attachments: Vec<(String, SecretBytes)>,
    ) -> EmoResult<SentRef> {
        let now_ms = now_unix_ms();
        self.prune_pending(now_ms);
        let pending = {
            let mut pending = self.pending.lock().unwrap();
            let send = pending.get(draft_id).ok_or(EmoError::NotPermitted)?;
            // Validate the exact approved intent before consuming it. A
            // mismatched body, attachment, destination, or binding must leave
            // the pending intent intact and must never become a send attempt.
            self.validate_pending_send(draft_id, send, body, &attachments, now_ms)?;
            pending.remove(draft_id).ok_or(EmoError::NotPermitted)?
        };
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

fn approval_binding(draft_id: &str, pending: &PendingSend) -> String {
    let mut binding = Zeroizing::new(String::from("email-approval-v1\n"));
    let mut append = |label: &str, value: &str| {
        binding.push_str(label);
        binding.push_str(&hash_bytes(value.as_bytes()));
        binding.push('\n');
    };
    append("draft:", draft_id);
    append("account:", &pending.account_id);
    append("from:", pending.request.from.as_deref().unwrap_or_default());
    append(
        "subject:",
        pending.request.subject.as_deref().unwrap_or_default(),
    );
    append("body:", &pending.body_hash);
    append("expires:", &pending.expires_at_ms.to_string());
    for (kind, addresses) in [
        ("to", &pending.request.to),
        ("cc", &pending.request.cc),
        ("bcc", &pending.request.bcc),
    ] {
        for address in addresses {
            append(&format!("{kind}:"), address);
        }
    }
    for label in &pending.attachments {
        append("attachment:", label);
    }
    if let Some(parent) = &pending.parent {
        append("parent-account:", &parent.account_id);
        append("parent-message:", &parent.rfc_message_id);
        for reference in &parent.references {
            append("parent-reference:", reference);
        }
    }
    binding.as_str().to_owned()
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
                .map(|value| format!("<{}>", sanitize_header(value)))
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
    result?;
    Ok(format!("email:sent:{nonce}"))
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
        self.healthy_folders.store(0, Ordering::SeqCst);
        self.pending.lock().unwrap().clear();
        self.quarantine.lock().unwrap().clear();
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
            degraded: self.has_quarantined_uids(),
            can_send_text: !self.config.accounts.is_empty(),
            can_send_file: self.config.allow_attachments && !self.config.accounts.is_empty(),
            can_download: false,
            // Email reports no operational readiness marker. An empty account
            // set already makes `can_send_text` false, and the remaining
            // provider-specific behavior (SMTP/IMAP refresh, IDLE, provider
            // limits) is unverified, so the marker stays unset.
            readiness: None,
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
    fn email_approval_review(&self, conversation_id: &str) -> Option<EmailApprovalReview> {
        self.approval_review(conversation_id)
    }
    async fn approve_email(&self, conversation_id: &str) -> EmoResult<()> {
        self.approve_email(conversation_id).await
    }
    fn authorize_email_send(
        &self,
        conversation_id: &str,
        body: &SecretBytes,
        file_name: Option<&str>,
    ) -> EmoResult<()> {
        let attachments = file_name
            .map(|name| vec![(sanitize_name(name), body.clone())])
            .unwrap_or_default();
        self.authorize_email_send(conversation_id, body, &attachments)
    }
    async fn send_email_prepared(
        &self,
        conversation_id: &str,
        body: &SecretBytes,
        file_name: Option<&str>,
    ) -> EmoResult<SentRef> {
        let attachments = file_name
            .map(|name| vec![(sanitize_name(name), body.clone())])
            .unwrap_or_default();
        self.deliver_prepared(conversation_id, body, attachments)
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
