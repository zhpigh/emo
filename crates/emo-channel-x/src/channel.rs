//! The X (Twitter) DM channel adapter.
//!
//! Inbound DMs arrive by bounded polling of the documented `api.x.com` read
//! endpoints. Outbound DMs require an explicit, one-time human confirmation
//! bound to the exact target and body.
//!
//! Privacy invariants:
//!
//! - Application-owned message-body buffers use zeroizing storage, and parsed
//!   inbound bodies live in [`SecretBytes`].
//! - Nothing is written to disk, to a log line, to a crash report, or to a
//!   telemetry stream.
//! - The only retained identifiers are event ids, conversation ids, and
//!   body hashes, all bounded and all content-free.
//! - A send that cannot be classified is never retried blindly; it is
//!   recorded as metadata-only pending reconciliation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender, EmoError, EmoResult,
    EventSource, InboundMessage, SecretBytes, SecretString, SendApprovalChannel, SendPreview,
    SentRef, now_unix_ms,
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::config::MAX_PAGES_PER_POLL;
use crate::config::XConfig;
use crate::cursor::{PollCursor, PollKind};
use crate::model::{
    DmEvent, EVENT_TYPE_MESSAGE_CREATE, InboundDisposition, SendTarget, classify_inbound,
    event_type_is_recognized, hash_text, is_valid_event_id, message_create_is_malformed,
    parse_created_at, parse_target,
};
use crate::transport::{EventQuery, XApiError, XTransport};

/// Bounded queue of inbound events waiting to be handed to the daemon.
pub const EVENT_QUEUE_CAPACITY: usize = 1_024;

/// Bounded set of seen DM event ids used for in-memory dedupe.
pub const SEEN_CAPACITY: usize = 4_096;

/// Bounded number of pending send confirmations.
pub const APPROVAL_CAPACITY: usize = 32;

/// Bounded number of sends whose outcome is unknown.
pub const AMBIGUOUS_CAPACITY: usize = 64;

/// Extra time beyond the worst-case newest-lane read cadence for an ambiguous
/// send's event to become visible. Newest and backlog reads alternate, so a
/// send just after a newest read may not be observed until the newest read two
/// configured polling intervals later. The interval is supplied by the poller.
const AMBIGUOUS_RECONCILE_MARGIN_MS: i64 = 60_000;

/// How long a prepared send confirmation stays valid.
pub const APPROVAL_TTL: Duration = Duration::from_secs(120);

/// Upper bound on a DM body emo accepts.
pub const MAX_TEXT_BYTES: usize = 10_000;

/// A prepared, not-yet-sent message waiting for human confirmation.
struct PendingApproval {
    conversation_id: String,
    body_hash: String,
    confirmation_code: SecretString,
    expires_at: Instant,
}

impl PendingApproval {
    fn matches(&self, conversation_id: &str, body_hash: &str, code: &str) -> bool {
        self.conversation_id == conversation_id
            && self.body_hash == body_hash
            && bool::from(self.confirmation_code.as_bytes().ct_eq(code.as_bytes()))
    }
}

/// A send whose outcome could not be determined.
///
/// Only metadata is retained: the target, authenticated user id, body hash,
/// size, and attempt time. The body itself is not kept, so a polled event can
/// still be reconciled by hashing its text in memory on arrival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousSend {
    pub target: SendTarget,
    pub authenticated_user_id: String,
    pub body_hash: String,
    pub body_size: usize,
    pub attempted_at_unix_ms: i64,
    pub reconciled_event_id: Option<String>,
}

/// Bounded, content-free log of seen event ids.
pub(crate) struct SeenIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenIds {
    pub(crate) fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns true when the id was already present.
    pub(crate) fn insert(&mut self, id: &str) -> bool {
        if self.ids.contains(id) {
            return true;
        }
        self.ids.insert(id.to_owned());
        self.order.push_back(id.to_owned());
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        false
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

/// Bounded map of pending approvals.
struct Approvals {
    pending: HashMap<String, PendingApproval>,
    order: VecDeque<String>,
}

impl Approvals {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, id: String, approval: PendingApproval) {
        if self.pending.insert(id.clone(), approval).is_none() {
            self.order.push_back(id);
        }
        while self.order.len() > APPROVAL_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.pending.remove(&old);
            }
        }
    }

    fn get(&self, id: &str) -> Option<&PendingApproval> {
        self.pending.get(id)
    }

    fn take(&mut self, id: &str) -> Option<PendingApproval> {
        let approval = self.pending.remove(id)?;
        self.order.retain(|entry| entry != id);
        Some(approval)
    }

    /// Atomically validate and consume a matching approval. A wrong target,
    /// body, code, or expired approval must not consume someone else's valid
    /// preparation, so validation and removal happen under the same lock.
    fn take_matching(
        &mut self,
        id: &str,
        conversation_id: &str,
        body_hash: &str,
        code: &str,
        now: Instant,
    ) -> Option<PendingApproval> {
        let approval = self.pending.get(id)?;
        if now > approval.expires_at || !approval.matches(conversation_id, body_hash, code) {
            return None;
        }
        self.take(id)
    }
}

/// One metadata-only ambiguous-send record.
struct AmbiguousEntry {
    id: u64,
    send: AmbiguousSend,
    /// The transport call has not returned yet. In-flight records must not be
    /// pruned or evicted before their outcome is classified.
    in_flight: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AmbiguousInsertError {
    Conflict,
    Capacity,
}

/// Marks a pending send as no longer in flight when its future is dropped.
/// Cancellation makes the network outcome unknown, so the metadata is retained
/// but must become eligible for normal expiry instead of blocking forever.
struct PendingAmbiguous {
    ambiguous: Arc<Mutex<Ambiguous>>,
    id: u64,
}

impl Drop for PendingAmbiguous {
    fn drop(&mut self) {
        self.ambiguous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish_ambiguous(self.id);
    }
}

/// Bounded list of sends with an unknown outcome.
struct Ambiguous {
    entries: VecDeque<AmbiguousEntry>,
    next_id: u64,
    /// Event ids returned by later confirmed sends. They must never reconcile
    /// an earlier ambiguous attempt with the same target and body.
    confirmed_event_ids: SeenIds,
}

impl Ambiguous {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            next_id: 0,
            confirmed_event_ids: SeenIds::new(),
        }
    }

    fn push_back(&mut self, send: AmbiguousSend, in_flight: bool) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.entries.push_back(AmbiguousEntry {
            id,
            send,
            in_flight,
        });
        id
    }

    fn prune_expired(&mut self, now_unix_ms: i64, poll_interval: Duration) {
        self.entries.retain(|entry| {
            entry.in_flight
                || entry.send.reconciled_event_id.is_some()
                || now_unix_ms <= ambiguous_reconcile_deadline(&entry.send, poll_interval)
        });
    }

    /// Register metadata before network I/O. A matching unresolved attempt is a
    /// conflict: allowing another identical send would let the later event
    /// falsely reconcile the earlier outcome. Expired records are pruned first
    /// so the conflict cannot block sends forever.
    fn insert_pending(
        &mut self,
        send: AmbiguousSend,
        now_unix_ms: i64,
        poll_interval: Duration,
    ) -> Result<u64, AmbiguousInsertError> {
        self.prune_expired(now_unix_ms, poll_interval);
        if self.entries.iter().any(|entry| {
            entry.send.reconciled_event_id.is_none()
                && entry.send.body_hash == send.body_hash
                && entry.send.authenticated_user_id == send.authenticated_user_id
                && targets_may_overlap(&entry.send.target, &send.target)
        }) {
            return Err(AmbiguousInsertError::Conflict);
        }
        if self.entries.len() >= AMBIGUOUS_CAPACITY {
            // Only reconciled records are safe to evict. Expired unresolved
            // records were pruned above, so evicting another unresolved entry
            // would forget a still-open outcome and could permit a duplicate.
            let Some(oldest_reconciled) = self
                .entries
                .iter()
                .position(|entry| !entry.in_flight && entry.send.reconciled_event_id.is_some())
            else {
                return Err(AmbiguousInsertError::Capacity);
            };
            self.entries.remove(oldest_reconciled);
        }
        Ok(self.push_back(send, true))
    }

    fn remove(&mut self, id: u64) {
        self.entries.retain(|entry| entry.id != id);
    }

    fn finish_ambiguous(&mut self, id: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.in_flight = false;
        }
    }

    fn record_confirmed_event(&mut self, event_id: &str) {
        self.confirmed_event_ids.insert(event_id);
    }

    #[cfg(test)]
    fn push(&mut self, send: AmbiguousSend) {
        if self.entries.len() >= AMBIGUOUS_CAPACITY {
            self.entries.pop_front();
        }
        self.push_back(send, false);
    }

    /// Try to match an inbound event against a pending ambiguous send.
    ///
    /// The comparison uses the body hash, so the body never has to be kept.
    /// Only a later event sent by the authenticated user can reconcile a send;
    /// this prevents old history or an inbound copy from marking the attempt as
    /// delivered. The body is rehashed in memory and never retained.
    fn reconcile_event(
        &mut self,
        event: &DmEvent,
        authenticated_user_id: &str,
        poll_interval: Duration,
    ) -> Option<AmbiguousSend> {
        if self.confirmed_event_ids.contains(&event.id) {
            return None;
        }
        let body_hash = event
            .text
            .as_ref()
            .map(SecretBytes::hash)
            .unwrap_or_else(|| hash_text(""));
        let entry = self.entries.iter_mut().find(|entry| {
            entry.send.reconciled_event_id.is_none()
                && entry.send.body_hash == body_hash
                && entry.send.authenticated_user_id == authenticated_user_id
                && target_matches_event(&entry.send.target, event, authenticated_user_id)
                && event.sender_id.as_deref() == Some(authenticated_user_id)
                && event.created_at.as_deref().is_some_and(|created_at| {
                    parse_created_at(created_at).is_some_and(|timestamp| {
                        // X timestamps have one-second precision; tolerate only
                        // that rounding before the attempt. After the attempt,
                        // cover two full configured poll intervals plus margin:
                        // newest/backlog alternation can put the next newest
                        // read two intervals after a send.
                        timestamp + 1_000 >= entry.send.attempted_at_unix_ms
                            && timestamp <= ambiguous_reconcile_deadline(&entry.send, poll_interval)
                    })
                })
        })?;
        entry.send.reconciled_event_id = Some(event.id.clone());
        Some(entry.send.clone())
    }
}

fn ambiguous_reconcile_deadline(entry: &AmbiguousSend, poll_interval: Duration) -> i64 {
    let poll_interval_ms = i64::try_from(poll_interval.as_millis()).unwrap_or(i64::MAX);
    entry
        .attempted_at_unix_ms
        .saturating_add(poll_interval_ms.saturating_mul(2))
        .saturating_add(AMBIGUOUS_RECONCILE_MARGIN_MS)
}

/// Whether two send targets can resolve to the same delivered event.
///
/// Participant and conversation endpoints are different ways to address the
/// same direct conversation. Without a local mapping between them, a pending
/// participant send and a conversation send with the same body must conflict
/// conservatively so the later event cannot falsely reconcile the earlier
/// attempt.
fn targets_may_overlap(a: &SendTarget, b: &SendTarget) -> bool {
    match (a, b) {
        (SendTarget::Participant(a), SendTarget::Participant(b)) => a == b,
        (SendTarget::Conversation(a), SendTarget::Conversation(b)) => a == b,
        (SendTarget::Participant(_), SendTarget::Conversation(_))
        | (SendTarget::Conversation(_), SendTarget::Participant(_)) => true,
    }
}

/// Does a delivered event belong to the target of an ambiguous send?
fn target_matches_event(target: &SendTarget, event: &DmEvent, authenticated_user_id: &str) -> bool {
    match target {
        SendTarget::Participant(participant) => {
            event.participant_ids.len() == 2
                && event.participant_ids.iter().any(|id| id == participant)
                && event
                    .participant_ids
                    .iter()
                    .any(|id| id == authenticated_user_id)
        }
        SendTarget::Conversation(conversation) => {
            event.dm_conversation_id.as_deref() == Some(conversation.as_str())
        }
    }
}

pub struct XChannel {
    config: XConfig,
    transport: Arc<dyn XTransport>,
    sender: mpsc::Sender<InboundMessage>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<InboundMessage>>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    approvals: Mutex<Approvals>,
    ambiguous: Arc<Mutex<Ambiguous>>,
    stop: watch::Sender<bool>,
    cursor_path: Option<PathBuf>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl XChannel {
    /// Production constructor. No network I/O happens until
    /// [`Channel::connect`], after the daemon owns its exclusive lock.
    pub fn new(config: XConfig, transport: Arc<dyn XTransport>) -> EmoResult<Arc<Self>> {
        Self::new_with_cursor_path(config, transport, None)
    }

    /// Production constructor with a durable metadata-only polling cursor.
    pub fn new_with_cursor_path(
        config: XConfig,
        transport: Arc<dyn XTransport>,
        cursor_path: Option<PathBuf>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(SeenIds::new()),
            approvals: Mutex::new(Approvals::new()),
            ambiguous: Arc::new(Mutex::new(Ambiguous::new())),
            stop: watch::channel(false).0,
            cursor_path,
            poll_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &XConfig {
        &self.config
    }

    /// The effective readiness of the adapter.
    ///
    /// A missing access token always wins over an owner marker: without a
    /// credential the adapter cannot be live in any sense.
    pub fn readiness(&self) -> ChannelReadiness {
        if self.config.access_token().is_empty() {
            return ChannelReadiness::MissingCredentials;
        }
        self.config.readiness()
    }

    /// Apply the owner-attested local readiness gate before any read or send.
    /// `missing_entitlement` is deliberately not merely informational: without
    /// the required product/API entitlement, no polling or outbound capability
    /// is exposed and no request may leave the process.
    fn ensure_ready(&self) -> EmoResult<()> {
        match self.readiness() {
            ChannelReadiness::MissingCredentials => {
                Err(EmoError::Channel("X access token is not configured".into()))
            }
            ChannelReadiness::MissingEntitlement => Err(EmoError::Channel(
                "X access is disabled because the owner marked the required entitlement missing"
                    .into(),
            )),
            ChannelReadiness::ImplementedButUnverified | ChannelReadiness::LiveVerified => Ok(()),
        }
    }

    /// Start the bounded polling loop.
    pub async fn start_polling(&self) -> EmoResult<()> {
        self.ensure_ready()?;
        let mut poll_task = self.poll_task.lock().await;
        if let Some(task) = poll_task.as_mut()
            && task.is_finished()
        {
            *poll_task = None;
        }
        if poll_task.is_some() {
            return Ok(());
        }
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let ambiguous = Arc::clone(&self.ambiguous);
        let stop = self.stop.subscribe();
        let interval = self.config.poll_interval();
        let max_results = self.config.max_results();
        let user_id = self
            .config
            .user_id()
            .ok_or_else(|| EmoError::Channel("X authenticated user id is not configured".into()))?
            .to_owned();
        let cursor = match &self.cursor_path {
            Some(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || PollCursor::load(&path, &user_id))
                    .await
                    .map_err(|_| {
                        EmoError::Channel("X polling cursor load worker failed".into())
                    })??
            }
            None => PollCursor::new(user_id),
        };
        let cursor_path = self.cursor_path.clone();
        let task = tokio::spawn(async move {
            run_polling(PollingTask {
                transport,
                sender,
                connected: Arc::clone(&connected),
                ambiguous,
                stop,
                interval,
                max_results,
                cursor_path,
                cursor,
            })
            .await;
            connected.store(false, Ordering::SeqCst);
        });
        *poll_task = Some(task);
        Ok(())
    }

    /// Sends whose outcome is still unknown, oldest first.
    pub fn ambiguous_sends(&self) -> Vec<AmbiguousSend> {
        self.ambiguous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .iter()
            .map(|entry| entry.send.clone())
            .collect()
    }

    /// Test seam: deliver an inbound event as if the poller had.
    #[doc(hidden)]
    pub fn enqueue_event(&self, event: DmEvent) -> bool {
        let Some(user_id) = self.config.user_id() else {
            return false;
        };
        let InboundDisposition::Message(message) = classify_inbound(event, user_id) else {
            return false;
        };
        self.sender.try_send(*message).is_ok()
    }
}

struct PollingTask {
    transport: Arc<dyn XTransport>,
    sender: mpsc::Sender<InboundMessage>,
    connected: Arc<AtomicBool>,
    ambiguous: Arc<Mutex<Ambiguous>>,
    stop: watch::Receiver<bool>,
    interval: Duration,
    max_results: usize,
    cursor_path: Option<PathBuf>,
    cursor: PollCursor,
}

/// The bounded polling loop.
///
/// At most [`MAX_PAGES_PER_POLL`] request is made per cycle. With the default
/// three-minute interval that is five requests per quarter hour, below the
/// lowest documented 15-request quota. Newest and backlog polls alternate so
/// walking backward through history cannot starve new DMs. The metadata-only
/// checkpoint is saved only after events have been enqueued and the volatile
/// queue is empty; any cursor failure stops polling rather than silently
/// skipping unread pages.
async fn run_polling(task: PollingTask) {
    let PollingTask {
        transport,
        sender,
        connected,
        ambiguous,
        mut stop,
        interval,
        max_results,
        cursor_path,
        mut cursor,
    } = task;
    let query = EventQuery::AllConversations;
    let mut skip_interval_sleep = false;
    loop {
        if skip_interval_sleep {
            // A rate-limit backoff already delayed this poll. Sleeping the
            // normal interval again would stall the next read unnecessarily.
            skip_interval_sleep = false;
            if *stop.borrow() {
                break;
            }
        } else {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_ok() && *stop.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(interval) => {}
            }
        }

        for _ in 0..MAX_PAGES_PER_POLL {
            let poll_kind = cursor.next_poll();
            // Persist the request position, not the advanced position. A restart
            // then replays the last successful page. If the volatile queue is
            // still occupied, retain the older checkpoint so a crash cannot
            // advance past pages that have not been handed to the daemon.
            let checkpoint = cursor.clone();
            let pagination_token = match cursor.request_token() {
                Ok(token) => token,
                Err(error) => {
                    connected.store(false, Ordering::SeqCst);
                    tracing::warn!(error = %error, "X polling cursor is invalid; stopping");
                    return;
                }
            };
            let result = transport
                .fetch_events(&query, pagination_token, max_results)
                .await;
            match result {
                Ok((page, snapshot)) => {
                    connected.store(true, Ordering::SeqCst);
                    let page_full = page.data.len() >= max_results;
                    // Cursor boundaries must come only from validated event
                    // ids with structurally valid inbound identity fields. An
                    // invalid id or malformed MessageCreate makes the whole
                    // page fail closed before either lane advances; otherwise
                    // the event could be lost behind a high-water mark or page
                    // token that moves past it permanently.
                    let newest_event_id = page
                        .data
                        .iter()
                        .find(|event| {
                            is_valid_event_id(&event.id)
                                && event_type_is_recognized(event)
                                && !message_create_is_malformed(event)
                        })
                        .map(|event| event.id.clone());
                    let oldest_event_id = page
                        .data
                        .iter()
                        .rev()
                        .find(|event| {
                            is_valid_event_id(&event.id)
                                && event_type_is_recognized(event)
                                && !message_create_is_malformed(event)
                        })
                        .map(|event| event.id.clone());
                    let mut malformed_page = false;
                    // Results are reverse chronological. Deliver them oldest first
                    // so the daemon sees a conversation in reading order.
                    for event in page.data.into_iter().rev() {
                        if !is_valid_event_id(&event.id) {
                            // Event ids are numeric cursor keys. A page containing
                            // an invalid id cannot safely advance either lane.
                            malformed_page = true;
                            tracing::warn!(
                                "X DM event with invalid id found; valid neighbors may be delivered but polling will stop without advancing"
                            );
                            continue;
                        }
                        if !event_type_is_recognized(&event) {
                            // An absent or unknown type cannot be classified as
                            // intentional metadata. Fail the page before its id
                            // or token can become a durable cursor boundary.
                            malformed_page = true;
                            tracing::warn!(
                                "X DM event with an unrecognized type found; valid neighbors may be delivered but polling will stop without advancing"
                            );
                            continue;
                        }
                        if message_create_is_malformed(&event) {
                            // A malformed MessageCreate with a valid numeric id
                            // cannot safely be skipped: its id must not become a
                            // durable boundary and its page token must not move
                            // past it. Deliver safe valid neighbors, then fail
                            // the page before advancing either lane. Do not log
                            // untrusted fields or bodies.
                            malformed_page = true;
                            tracing::warn!(
                                "malformed X DM event found; valid neighbors may be delivered but polling will stop without advancing"
                            );
                            continue;
                        }
                        if event.event_type.as_deref() == Some(EVENT_TYPE_MESSAGE_CREATE)
                            && let Some(entry) = ambiguous
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .reconcile_event(&event, cursor.authenticated_user_id(), interval)
                        {
                            tracing::info!(
                                event_id = %event.id,
                                target = %entry.target.display(),
                                "ambiguous X send reconciled with an inbound event"
                            );
                        }
                        if poll_kind == PollKind::Newest && cursor.newest_event_is_seen(&event.id) {
                            continue;
                        }
                        match classify_inbound(event, cursor.authenticated_user_id()) {
                            InboundDisposition::Message(message) => {
                                if sender.send(*message).await.is_err() {
                                    return;
                                }
                            }
                            InboundDisposition::Ignored => {}
                            InboundDisposition::Malformed => {
                                // classify_inbound repeats the structural
                                // check above; keep this fail-closed if a new
                                // validation rule is added later.
                                malformed_page = true;
                                tracing::warn!(
                                    "malformed X DM event found after classification; polling will stop without advancing"
                                );
                            }
                        }
                    }
                    if malformed_page {
                        connected.store(false, Ordering::SeqCst);
                        return;
                    }
                    let advance = match poll_kind {
                        PollKind::Newest => cursor.after_newest(
                            page.meta.next_token,
                            page_full,
                            oldest_event_id.as_deref(),
                            newest_event_id.as_deref(),
                        ),
                        PollKind::Backlog => {
                            cursor.after_backlog(page.meta.next_token, newest_event_id.as_deref())
                        }
                    };
                    if let Err(error) = advance {
                        connected.store(false, Ordering::SeqCst);
                        tracing::warn!(error = %error, "X polling cursor advance failed; stopping");
                        return;
                    }
                    // The poller has no acceptance acknowledgment from the
                    // daemon. While the bounded queue is nonempty, keep the
                    // previous durable checkpoint instead of advancing past
                    // volatile pages. Restart may replay them; it must not skip
                    // them merely because they were enqueued.
                    let queue_empty = sender.capacity() == sender.max_capacity();
                    if let Some(path) = &cursor_path
                        && queue_empty
                    {
                        let path = path.clone();
                        let save_result =
                            tokio::task::spawn_blocking(move || checkpoint.save(&path)).await;
                        let error = match save_result {
                            Ok(Ok(())) => None,
                            Ok(Err(error)) => Some(error),
                            Err(_) => Some(EmoError::Channel(
                                "X polling cursor save worker failed".into(),
                            )),
                        };
                        if let Some(error) = error {
                            connected.store(false, Ordering::SeqCst);
                            tracing::warn!(error = %error, "X polling cursor save failed; stopping");
                            return;
                        }
                    }
                    if snapshot.exhausted()
                        && let Some(retry_after) =
                            snapshot.next_allowed_unix_seconds(emo_core::now_unix_ms() / 1_000)
                    {
                        let wait = retry_after.saturating_sub(emo_core::now_unix_ms() / 1_000);
                        tracing::info!(
                            retry_after_seconds = wait,
                            "X rate limit headers report the credential is exhausted; backing off"
                        );
                        tokio::select! {
                            changed = stop.changed() => {
                                if changed.is_ok() && *stop.borrow() {
                                    return;
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_secs(wait as u64)) => {}
                        }
                        skip_interval_sleep = true;
                        break;
                    }
                    if cursor.next_poll() == PollKind::Newest {
                        break;
                    }
                }
                Err(XApiError::RateLimited {
                    retry_after_seconds,
                    ..
                }) => {
                    connected.store(false, Ordering::SeqCst);
                    tracing::info!(retry_after_seconds, "X read was rate limited; backing off");
                    tokio::select! {
                        changed = stop.changed() => {
                            if changed.is_ok() && *stop.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(retry_after_seconds)) => {}
                    }
                    skip_interval_sleep = true;
                    break;
                }
                Err(XApiError::Rejected { status, .. })
                    if (400..500).contains(&status) && status != 408 =>
                {
                    connected.store(false, Ordering::SeqCst);
                    tracing::warn!(status, poll_kind = ?poll_kind, "X read was rejected; stopping without advancing the cursor");
                    return;
                }
                Err(XApiError::Malformed) => {
                    connected.store(false, Ordering::SeqCst);
                    tracing::warn!(poll_kind = ?poll_kind, "X read returned a malformed page; stopping without advancing the cursor");
                    return;
                }
                Err(error) => {
                    connected.store(false, Ordering::SeqCst);
                    // Transient failures leave both the lane and opaque token
                    // unchanged. Resetting to the newest page here could skip
                    // every unread page behind a failed backlog request.
                    tracing::warn!(error = %error, poll_kind = ?poll_kind, "X read failed; retaining cursor");
                    break;
                }
            }
        }
    }
}

#[async_trait]
impl EventSource for XChannel {
    fn id(&self) -> &str {
        "x"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        loop {
            let message = self.receiver.lock().await.recv().await?;
            let duplicate = {
                let mut seen = self
                    .seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                seen.insert(&message.envelope.message_id)
            };
            if duplicate {
                tracing::info!(
                    message_id = %message.envelope.message_id,
                    "duplicate X event dropped"
                );
                continue;
            }
            return Some(message);
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        let task = self.poll_task.lock().await.take();
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for XChannel {
    /// Direct sends are refused. X DMs go through
    /// [`SendApprovalChannel`], so every outbound message needs an explicit
    /// human confirmation first.
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        self.ensure_ready()?;
        Err(EmoError::SendConfirmationRequired)
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel(
            "X DM attachments are disabled in emo until media upload semantics are verified".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "X DM media download is disabled in emo until media handling is verified".into(),
        ))
    }
}

#[async_trait]
impl SendApprovalChannel for XChannel {
    /// Prepare a send. Nothing is transmitted; the caller receives a
    /// one-time confirmation code bound to this exact target and body.
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview> {
        self.ensure_ready()?;
        let target = parse_target(conversation_id)?;
        let body = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("X DM text must be UTF-8".into()))?;
        if body.is_empty() {
            return Err(EmoError::InvalidInput("X DM text is empty".into()));
        }
        if body.len() > MAX_TEXT_BYTES {
            return Err(EmoError::InvalidInput(format!(
                "X DM text is limited to {MAX_TEXT_BYTES} bytes"
            )));
        }
        let body_hash = text.hash();
        let approval_id = random_hex(16).as_str().to_owned();
        let confirmation_code = SecretString::from(random_hex(4));
        let expires_at_ms = now_unix_ms() + i64::try_from(APPROVAL_TTL.as_millis()).unwrap_or(0);
        self.approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                approval_id.clone(),
                PendingApproval {
                    conversation_id: conversation_id.to_owned(),
                    body_hash: body_hash.clone(),
                    confirmation_code: confirmation_code.clone(),
                    expires_at: Instant::now() + APPROVAL_TTL,
                },
            );
        Ok(SendPreview {
            channel: self.id().to_owned(),
            conversation_id: conversation_id.to_owned(),
            target_display: target.display(),
            body_size: text.len(),
            body_hash,
            approval_id,
            confirmation_code,
            expires_unix_ms: expires_at_ms,
        })
    }

    /// Validate a prepared message without consuming its one-time approval.
    /// The daemon uses this before attempting atomic shared-budget admission.
    async fn validate_send_confirmation(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<()> {
        self.ensure_ready()?;
        parse_target(conversation_id)?;
        let body = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("X DM text must be UTF-8".into()))?;
        if body.is_empty() {
            return Err(EmoError::InvalidInput("X DM text is empty".into()));
        }
        let body_hash = text.hash();
        let approvals = self
            .approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let approval = approvals
            .get(approval_id)
            .ok_or(EmoError::InvalidSendConfirmation)?;
        if Instant::now() > approval.expires_at
            || !approval.matches(conversation_id, &body_hash, confirmation_code)
        {
            return Err(EmoError::InvalidSendConfirmation);
        }
        Ok(())
    }

    /// Atomically consume a matching approval, then perform budget admission
    /// before any network I/O. A losing replay never invokes `admit`; an
    /// admission failure still consumes the approval and sends nothing.
    async fn send_text_confirmed_with_admission<'a>(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
        admit: Box<dyn FnOnce() -> EmoResult<()> + Send + 'a>,
    ) -> EmoResult<SentRef> {
        self.validate_send_confirmation(conversation_id, text, approval_id, confirmation_code)
            .await?;
        let target = parse_target(conversation_id)?;
        let body = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("X DM text must be UTF-8".into()))?;
        let body_hash = text.hash();
        {
            let mut approvals = self
                .approvals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            approvals
                .take_matching(
                    approval_id,
                    conversation_id,
                    &body_hash,
                    confirmation_code,
                    Instant::now(),
                )
                .ok_or(EmoError::InvalidSendConfirmation)?;
        }
        let attempted_at_unix_ms = now_unix_ms();
        let pending = AmbiguousSend {
            target: target.clone(),
            authenticated_user_id: self.config.user_id().unwrap_or_default().to_owned(),
            body_hash,
            body_size: body.len(),
            attempted_at_unix_ms,
            reconciled_event_id: None,
        };
        // Register before network I/O so polling can reconcile an own event
        // that becomes visible before the send response returns. The same lock
        // also prevents a later identical send from falsely reconciling this
        // attempt with its own event.
        let pending_id = self
            .ambiguous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert_pending(pending, attempted_at_unix_ms, self.config.poll_interval())
            .map_err(|error| match error {
                AmbiguousInsertError::Conflict => EmoError::Channel(
                    "another X send with the same body and an overlapping target is still awaiting reconciliation"
                        .into(),
                ),
                AmbiguousInsertError::Capacity => EmoError::Channel(
                    "X ambiguous-send reconciliation buffer is full; wait for existing attempts to reconcile or expire"
                        .into(),
                ),
            })?;
        let _pending_guard = PendingAmbiguous {
            ambiguous: Arc::clone(&self.ambiguous),
            id: pending_id,
        };
        if let Err(error) = admit() {
            self.ambiguous
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(pending_id);
            return Err(error);
        }

        match self.transport.send_text(&target, body).await {
            Ok(sent) => {
                let mut ambiguous = self
                    .ambiguous
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // A later confirmed event must never reconcile an earlier
                // ambiguous attempt with identical metadata.
                ambiguous.record_confirmed_event(&sent.dm_event_id);
                ambiguous.remove(pending_id);
                Ok(SentRef {
                    channel: self.id().to_owned(),
                    conversation_id: conversation_id.to_owned(),
                    message_id: sent.dm_event_id,
                    timestamp: now_unix_ms(),
                    size: body.len(),
                })
            }
            Err(XApiError::Ambiguous { detail }) => {
                // The message may or may not exist on X. Keep the metadata
                // registered before I/O and refuse to retry: the caller must
                // reconcile first. If polling already observed the own event,
                // its reconciled event id remains attached to this record.
                self.ambiguous
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finish_ambiguous(pending_id);
                Err(EmoError::Channel(format!(
                    "X send outcome is ambiguous and was not retried: {detail}"
                )))
            }
            Err(error) => {
                self.ambiguous
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(pending_id);
                Err(EmoError::Channel(error.to_string()))
            }
        }
    }

    /// Send a prepared message without shared daemon budget admission.
    async fn send_text_confirmed(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<SentRef> {
        self.send_text_confirmed_with_admission(
            conversation_id,
            text,
            approval_id,
            confirmation_code,
            Box::new(|| Ok(())),
        )
        .await
    }
}

#[async_trait]
impl Channel for XChannel {
    fn info(&self) -> ChannelInfo {
        let readiness = self.readiness();
        ChannelInfo {
            id: self.id().into(),
            display_name: "X".into(),
            connected: self.connected.load(Ordering::SeqCst),
            // An unresolved ambiguous send means work was skipped whose
            // outcome is still unknown, so the channel is degraded until the
            // attempt reconciles or expires. A reconciled attempt keeps its
            // metadata record but is no longer an open outcome.
            degraded: self
                .ambiguous_sends()
                .iter()
                .any(|send| send.reconciled_event_id.is_none()),
            can_send_text: !matches!(
                readiness,
                ChannelReadiness::MissingCredentials | ChannelReadiness::MissingEntitlement
            ),
            can_send_file: false,
            can_download: false,
            readiness: Some(readiness),
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        // Readiness is a per-channel operational state, not a daemon startup
        // failure. A partial X configuration or an explicit missing-entitlement
        // marker must not take down unrelated channels; X operations still fail
        // closed through ensure_ready().
        match self.readiness() {
            ChannelReadiness::MissingCredentials | ChannelReadiness::MissingEntitlement => Ok(()),
            ChannelReadiness::ImplementedButUnverified | ChannelReadiness::LiveVerified => {
                match self.start_polling().await {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        // Cursor/configuration failures are local to X. Keep the
                        // channel disconnected and fail its operations closed,
                        // but do not abort daemon startup or unrelated channels.
                        self.connected.store(false, Ordering::SeqCst);
                        tracing::warn!(
                            error = %error,
                            "X polling could not start; leaving the X channel disconnected"
                        );
                        Ok(())
                    }
                }
            }
        }
    }

    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

/// Random lowercase hex of `bytes` bytes.
///
/// Both the random bytes and the encoded representation are zeroizing. Hex
/// digits are appended directly to the protected string so no plaintext scratch
/// copy is produced by a generic encoder.
fn random_hex(bytes: usize) -> Zeroizing<String> {
    use rand::RngCore;

    const HEX: &[u8; 16] = b"0123456789abcdef";

    let mut buffer = Zeroizing::new(vec![0_u8; bytes]);
    rand::rng().fill_bytes(buffer.as_mut_slice());
    let mut encoded = Zeroizing::new(String::with_capacity(bytes.saturating_mul(2)));
    for &byte in buffer.iter() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MAX_POLL_INTERVAL_SECONDS, MIN_POLL_INTERVAL_SECONDS};
    use crate::transport::{DM_EVENT_EXPANSIONS, DM_EVENT_FIELDS, RateLimitSnapshot};

    /// The wall-clock bound a test wait honors before it fails.
    ///
    /// The waits are bounded by time rather than by an iteration count, so
    /// they no longer depend on how busy the host is. The bound is still a
    /// real deadline: a condition that never holds fails the test rather than
    /// passing because enough time was allowed.
    const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    struct MockTransport {
        pages: std::sync::Mutex<Vec<crate::model::DmEventPage>>,
        sends: std::sync::Mutex<Vec<(SendTarget, String)>>,
        send_result: std::sync::Mutex<Option<Result<String, XApiError>>>,
        fetches: std::sync::atomic::AtomicUsize,
    }

    impl MockTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pages: std::sync::Mutex::new(Vec::new()),
                sends: std::sync::Mutex::new(Vec::new()),
                send_result: std::sync::Mutex::new(None),
                fetches: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl XTransport for MockTransport {
        async fn fetch_events(
            &self,
            _query: &EventQuery,
            _pagination_token: Option<&str>,
            _max_results: usize,
        ) -> Result<(crate::model::DmEventPage, RateLimitSnapshot), XApiError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let mut pages = self.pages.lock().unwrap();
            let page = if pages.is_empty() {
                crate::model::DmEventPage::default()
            } else {
                pages.remove(0)
            };
            Ok((page, RateLimitSnapshot::default()))
        }

        async fn send_text(
            &self,
            target: &SendTarget,
            text: &str,
        ) -> Result<crate::transport::SendOutcome, XApiError> {
            self.sends
                .lock()
                .unwrap()
                .push((target.clone(), text.to_owned()));
            let forced = self.send_result.lock().unwrap().clone();
            match forced {
                Some(Err(error)) => Err(error),
                Some(Ok(id)) => Ok(crate::transport::SendOutcome {
                    dm_conversation_id: "123456789012345".into(),
                    dm_event_id: id,
                }),
                None => Ok(crate::transport::SendOutcome {
                    dm_conversation_id: "123456789012345".into(),
                    dm_event_id: "1900000000000000001".into(),
                }),
            }
        }
    }

    struct BlockingSendTransport {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        result: Mutex<Result<crate::transport::SendOutcome, XApiError>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl BlockingSendTransport {
        fn new(result: Result<crate::transport::SendOutcome, XApiError>) -> Arc<Self> {
            Arc::new(Self {
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                result: Mutex::new(result),
                calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl XTransport for BlockingSendTransport {
        async fn fetch_events(
            &self,
            _query: &EventQuery,
            _pagination_token: Option<&str>,
            _max_results: usize,
        ) -> Result<(crate::model::DmEventPage, RateLimitSnapshot), XApiError> {
            Ok((
                crate::model::DmEventPage::default(),
                RateLimitSnapshot::default(),
            ))
        }

        async fn send_text(
            &self,
            _target: &SendTarget,
            _text: &str,
        ) -> Result<crate::transport::SendOutcome, XApiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;
            self.result.lock().unwrap().clone()
        }
    }

    type PollResult = Result<(crate::model::DmEventPage, RateLimitSnapshot), XApiError>;

    struct PollingTransport {
        calls: std::sync::Mutex<Vec<Option<String>>>,
        results: std::sync::Mutex<std::collections::VecDeque<PollResult>>,
        call_notify: tokio::sync::Notify,
        send_calls: std::sync::atomic::AtomicUsize,
    }

    impl PollingTransport {
        fn new(results: Vec<PollResult>) -> Arc<Self> {
            Arc::new(Self {
                calls: std::sync::Mutex::new(Vec::new()),
                results: std::sync::Mutex::new(results.into()),
                call_notify: tokio::sync::Notify::new(),
                send_calls: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn tokens(&self) -> Vec<Option<String>> {
            self.calls.lock().unwrap().clone()
        }

        fn send_call_count(&self) -> usize {
            self.send_calls.load(Ordering::SeqCst)
        }

        async fn wait_for_calls(&self, count: usize) {
            loop {
                let notified = self.call_notify.notified();
                if self.tokens().len() >= count {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait]
    impl XTransport for PollingTransport {
        async fn fetch_events(
            &self,
            _query: &EventQuery,
            pagination_token: Option<&str>,
            _max_results: usize,
        ) -> PollResult {
            self.calls
                .lock()
                .unwrap()
                .push(pagination_token.map(str::to_owned));
            let result = self.results.lock().unwrap().pop_front().unwrap_or_else(|| {
                Ok((
                    crate::model::DmEventPage::default(),
                    RateLimitSnapshot::default(),
                ))
            });
            self.call_notify.notify_one();
            result
        }

        async fn send_text(
            &self,
            _target: &SendTarget,
            _text: &str,
        ) -> Result<crate::transport::SendOutcome, XApiError> {
            self.send_calls.fetch_add(1, Ordering::SeqCst);
            Ok(crate::transport::SendOutcome {
                dm_conversation_id: "123456789012345".into(),
                dm_event_id: "1900000000000000001".into(),
            })
        }
    }

    fn polling_task(
        transport: Arc<dyn XTransport>,
        cursor_path: Option<PathBuf>,
        cursor: PollCursor,
    ) -> (
        PollingTask,
        watch::Sender<bool>,
        mpsc::Receiver<InboundMessage>,
    ) {
        polling_task_with_max_results(transport, cursor_path, cursor, 2)
    }

    fn polling_task_with_max_results(
        transport: Arc<dyn XTransport>,
        cursor_path: Option<PathBuf>,
        cursor: PollCursor,
        max_results: usize,
    ) -> (
        PollingTask,
        watch::Sender<bool>,
        mpsc::Receiver<InboundMessage>,
    ) {
        polling_task_with_interval(
            transport,
            cursor_path,
            cursor,
            max_results,
            Duration::from_millis(1),
        )
    }

    fn polling_task_with_interval(
        transport: Arc<dyn XTransport>,
        cursor_path: Option<PathBuf>,
        cursor: PollCursor,
        max_results: usize,
        interval: Duration,
    ) -> (
        PollingTask,
        watch::Sender<bool>,
        mpsc::Receiver<InboundMessage>,
    ) {
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (stop, stop_rx) = watch::channel(false);
        let task = PollingTask {
            transport,
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            ambiguous: Arc::new(Mutex::new(Ambiguous::new())),
            stop: stop_rx,
            interval,
            max_results,
            cursor_path,
            cursor,
        };
        (task, stop, receiver)
    }

    async fn wait_for_calls(transport: &PollingTransport, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), transport.wait_for_calls(count))
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for {count} polls; saw {:?}",
                    transport.tokens()
                )
            });
    }

    /// Wait without advancing a paused test clock. A busy yield loop also lets
    /// loopback HTTP I/O make progress while keeping the clock frozen.
    ///
    /// The wait is bounded by wall-clock time rather than by an iteration
    /// count. The condition can depend on a blocking-pool task (the durable
    /// cursor checkpoint is written through `spawn_blocking`), and how many
    /// yields that takes depends on the host's load. A fixed iteration cap
    /// therefore failed on a loaded machine even though the work was about to
    /// land.
    ///
    /// The bound is a real deadline, not "wait long enough to pass": when the
    /// condition never holds, this panics after `TEST_WAIT_TIMEOUT`. The
    /// `a_wait_that_never_satisfies_its_condition_fails` test proves that.
    async fn yield_until(mut condition: impl FnMut() -> bool, context: &str) {
        let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("timed out waiting for {context}");
    }

    /// Advance a paused clock until the transport observes `count` requests.
    /// The poller may still be finishing the preceding page when the clock
    /// moves, so allow its next sleep to be registered before advancing again.
    async fn advance_until_calls(transport: &PollingTransport, count: usize, interval: Duration) {
        // The poller may still be finishing the preceding page when the clock
        // moves, so allow its next sleep to be registered before advancing
        // again. The bound is wall-clock time rather than an iteration count,
        // because how quickly the poller observes the clock depends on the
        // host's load.
        let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            tokio::time::advance(interval).await;
            tokio::task::yield_now().await;
            if transport.tokens().len() >= count {
                return;
            }
        }
        panic!(
            "timed out waiting for {count} polls; saw {:?}",
            transport.tokens()
        );
    }

    async fn receive_event(receiver: &mut mpsc::Receiver<InboundMessage>) -> InboundMessage {
        let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            match receiver.try_recv() {
                Ok(message) => return message,
                Err(mpsc::error::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("event source closed before delivering an event")
                }
            }
        }
        panic!("timed out waiting for an inbound event");
    }

    async fn finish_task(task: tokio::task::JoinHandle<()>, context: &str) {
        yield_until(|| task.is_finished(), context).await;
        task.await.unwrap();
    }

    /// A wait whose condition never holds must still fail.
    ///
    /// The waits are bounded by wall-clock time so they no longer depend on
    /// how busy the host is. This proves the bound is a real deadline and not
    /// "wait long enough to pass": the condition never becomes true, so the
    /// wait must panic with the context it was given, within the bound.
    #[tokio::test]
    async fn a_wait_that_never_satisfies_its_condition_fails() {
        let started = Instant::now();
        let result = tokio::spawn(async {
            yield_until(|| false, "never-satisfied-condition").await;
        })
        .await;
        let elapsed = started.elapsed();
        assert!(
            result.is_err(),
            "a wait whose condition never holds must fail"
        );
        let join_error = result.expect_err("the wait must panic");
        let payload = join_error.into_panic();
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_default();
        assert!(
            message.contains("timed out waiting for never-satisfied-condition"),
            "the failure must name the condition it was waiting for: {message}"
        );
        assert!(
            elapsed < TEST_WAIT_TIMEOUT + Duration::from_secs(5),
            "the failure must arrive within the bound, took {elapsed:?}"
        );
    }

    fn page(next_token: Option<&str>) -> crate::model::DmEventPage {
        crate::model::DmEventPage {
            data: Vec::new(),
            meta: crate::model::DmMeta {
                next_token: next_token.map(str::to_owned),
                ..Default::default()
            },
        }
    }

    fn event(id: &str, text: &str) -> DmEvent {
        DmEvent {
            id: id.into(),
            created_at: None,
            dm_conversation_id: Some("123456789012345".into()),
            event_type: Some(EVENT_TYPE_MESSAGE_CREATE.into()),
            sender_id: Some("42".into()),
            participant_ids: vec!["42".into()],
            text: Some(SecretBytes::from_text(text)),
            attachments: vec![],
        }
    }

    fn self_event(id: &str) -> DmEvent {
        let mut event = event(id, "self");
        event.sender_id = Some("99".into());
        event
    }

    fn malformed_event(id: &str) -> DmEvent {
        let mut event = event(id, "malformed");
        event.sender_id = None;
        event
    }

    fn malformed_participant_event(id: &str) -> DmEvent {
        let mut event = event(id, "malformed participant");
        event.participant_ids = vec!["42".into(), "not-numeric".into()];
        event
    }

    /// Mirror X's documented DM-event selector contract in the hermetic HTTP
    /// fixture. Invalid selectors receive HTTP 400, which makes cursor-save
    /// regressions fail visibly instead of silently accepting a bad request.
    fn dm_event_query_is_documented(request_line: &str) -> bool {
        let Some(target) = request_line.split_whitespace().nth(1) else {
            return false;
        };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if !(path.starts_with("/2/dm_events")
            || (path.starts_with("/2/dm_conversations/") && path.ends_with("/dm_events")))
        {
            return true;
        }
        let query = url::form_urlencoded::parse(query.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect::<Vec<_>>();
        let fields = query
            .iter()
            .find(|(name, _)| name == "dm_event.fields")
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        let expansions = query
            .iter()
            .find(|(name, _)| name == "expansions")
            .map(|(_, value)| value.as_str())
            .unwrap_or_default();
        fields == DM_EVENT_FIELDS && expansions == DM_EVENT_EXPANSIONS
    }

    async fn spawn_http_server(
        responses: Vec<(u16, String, Option<usize>)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            for (status, body, declared_length) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 2_048];
                while request.len() < 16_384
                    && !request.windows(4).any(|window| window == b"\r\n\r\n")
                {
                    let read = socket.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let header_end = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .map_or(request.len(), |position| position + 4);
                let request_text = String::from_utf8_lossy(&request[..header_end]).into_owned();
                let content_length = request_text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            value.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while request.len() < header_end + content_length && request.len() < 65_536 {
                    let read = socket.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request_line = request_text.lines().next().unwrap_or_default().to_owned();
                server_requests.lock().unwrap().push(request_line.clone());

                let (status, body) = if dm_event_query_is_documented(&request_line) {
                    (status, body)
                } else {
                    (
                        400,
                        r#"{"errors":[{"type":"about:blank","title":"Invalid Request","detail":"invalid dm_event selectors","status":400}]}"#.into(),
                    )
                };
                let reason = reqwest::StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("Error");
                let length = declared_length.unwrap_or(body.len());
                let headers = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(headers.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{address}"), requests, server)
    }

    fn channel(transport: Arc<dyn XTransport>) -> Arc<XChannel> {
        let config = XConfig::new("token").with_user_id("99");
        XChannel::new(config, transport).unwrap()
    }

    #[test]
    fn random_hex_is_lowercase_and_keeps_its_buffer_zeroizing() {
        use zeroize::Zeroize;

        let mut generated = random_hex(4);
        assert_eq!(generated.len(), 8);
        assert!(
            generated
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );

        generated.zeroize();
        assert!(generated.is_empty());
    }

    #[tokio::test]
    async fn preparing_an_approval_does_not_send_and_redacts_diagnostics() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("synthetic-body");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();

        assert!(transport.sends.lock().unwrap().is_empty());
        assert_eq!(channel.approvals.lock().unwrap().pending.len(), 1);
        let debug = format!("{preview:?}");
        for private in [
            "user:42",
            "participant 42",
            "synthetic-body",
            preview.approval_id.as_str(),
            preview.confirmation_code.as_str(),
            preview.body_hash.as_str(),
        ] {
            assert!(!debug.contains(private));
        }
    }

    #[tokio::test]
    async fn invalid_approval_preparation_returns_without_approval_or_send() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("synthetic-body");

        let error = channel
            .prepare_send("not-a-target", &text)
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidInput(_)));
        assert!(channel.approvals.lock().unwrap().pending.is_empty());
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn direct_sends_are_refused() {
        let channel = channel(MockTransport::new());
        let error = channel
            .send_text("user:42", &SecretBytes::from_text("hi"), None)
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::SendConfirmationRequired));
    }

    #[tokio::test]
    async fn a_confirmed_send_transmits_once() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        assert!(preview.confirmation_code.len() >= 8);
        assert_eq!(preview.target_display, "X direct message to participant 42");

        let sent = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap();
        assert_eq!(sent.message_id, "1900000000000000001");
        assert_eq!(sent.channel, "x");
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
        assert!(channel.ambiguous_sends().is_empty());
        assert!(
            channel
                .ambiguous
                .lock()
                .unwrap()
                .confirmed_event_ids
                .contains(&sent.message_id)
        );
    }

    #[tokio::test]
    async fn a_confirmation_code_cannot_be_replayed() {
        let channel = channel(MockTransport::new());
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap();
        let error = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
    }

    #[tokio::test]
    async fn concurrent_confirmation_replay_admits_and_sends_only_once() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let first = channel.send_text_confirmed_with_admission(
            "user:42",
            &text,
            &preview.approval_id,
            &preview.confirmation_code,
            Box::new(|| {
                admissions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        );
        let second = channel.send_text_confirmed_with_admission(
            "user:42",
            &text,
            &preview.approval_id,
            &preview.confirmation_code,
            Box::new(|| {
                admissions.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        );
        let (first, second) = tokio::join!(first, second);
        let results = [first, second];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(EmoError::InvalidSendConfirmation)))
                .count(),
            1
        );
        assert_eq!(admissions.load(Ordering::SeqCst), 1);
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn failed_admission_consumes_the_approval_without_sending() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed_with_admission(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
                Box::new(|| Err(EmoError::BudgetExceeded { scope: "send" })),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::BudgetExceeded { scope: "send" }));
        assert!(transport.sends.lock().unwrap().is_empty());

        let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let replay = channel
            .send_text_confirmed_with_admission(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
                Box::new(|| {
                    admissions.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(replay, EmoError::InvalidSendConfirmation));
        assert_eq!(admissions.load(Ordering::SeqCst), 0);
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_confirmation_is_bound_to_the_exact_body_and_target() {
        let channel = channel(MockTransport::new());
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();

        let other_body = SecretBytes::from_text("different");
        let error = channel
            .send_text_confirmed(
                "user:42",
                &other_body,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));

        let error = channel
            .send_text_confirmed(
                "user:43",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
    }

    #[tokio::test]
    async fn a_wrong_code_is_rejected_without_diagnostic_leaks_or_sending() {
        let transport = MockTransport::new();
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("synthetic-private-body");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed("user:42", &text, &preview.approval_id, "wrong-secret-code")
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
        let diagnostics = error.to_string();
        assert!(!diagnostics.contains("wrong-secret-code"));
        assert!(!diagnostics.contains("user:42"));
        assert!(!diagnostics.contains("synthetic-private-body"));
        assert!(transport.sends.lock().unwrap().is_empty());
        assert_eq!(channel.approvals.lock().unwrap().pending.len(), 1);
    }

    #[tokio::test]
    async fn an_ambiguous_send_is_recorded_and_never_retried() {
        let transport = MockTransport::new();
        *transport.send_result.lock().unwrap() = Some(Err(XApiError::Ambiguous {
            detail: "the request timed out after it was sent",
        }));
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
        assert_eq!(transport.sends.lock().unwrap().len(), 1);

        let ambiguous = channel.ambiguous_sends();
        assert_eq!(ambiguous.len(), 1);
        assert_eq!(ambiguous[0].target, SendTarget::Participant("42".into()));
        assert_eq!(ambiguous[0].body_size, 5);
        assert!(ambiguous[0].reconciled_event_id.is_none());
        // The body itself is not retained.
        assert!(!format!("{ambiguous:?}").contains("hello"));
    }

    #[tokio::test]
    async fn a_pending_send_reconciles_an_own_event_observed_before_its_result() {
        let transport = BlockingSendTransport::new(Err(XApiError::Ambiguous {
            detail: "response delayed after X accepted the event",
        }));
        let channel = channel(transport.clone() as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let send_channel = Arc::clone(&channel);
        let approval_id = preview.approval_id.clone();
        let confirmation_code = preview.confirmation_code.clone();
        let send = tokio::spawn(async move {
            send_channel
                .send_text_confirmed("user:42", &text, &approval_id, &confirmation_code)
                .await
        });

        tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
            .await
            .expect("send transport did not start");
        let pending = channel.ambiguous_sends();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].reconciled_event_id.is_none());

        let attempt_time = "2099-01-02T03:04:05Z";
        channel.ambiguous.lock().unwrap().entries[0]
            .send
            .attempted_at_unix_ms = parse_created_at(attempt_time).expect("valid fixed timestamp");
        let mut observed = event("110", "hello");
        observed.participant_ids = vec!["42".into(), "99".into()];
        observed.sender_id = Some("99".into());
        observed.created_at = Some(attempt_time.into());
        let reconciled = channel.ambiguous.lock().unwrap().reconcile_event(
            &observed,
            "99",
            Duration::from_secs(MIN_POLL_INTERVAL_SECONDS),
        );
        assert_eq!(
            reconciled.and_then(|entry| entry.reconciled_event_id),
            Some("110".into())
        );

        transport.release.notify_one();
        let error = tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .expect("send did not finish")
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
        let ambiguous = channel.ambiguous_sends();
        assert_eq!(ambiguous.len(), 1);
        assert_eq!(ambiguous[0].reconciled_event_id.as_deref(), Some("110"));
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_definite_send_error_removes_pending_metadata() {
        let transport = MockTransport::new();
        *transport.send_result.lock().unwrap() = Some(Err(XApiError::NotSent {
            detail: "connection refused before transmission".into(),
        }));
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not sent"));
        assert!(channel.ambiguous_sends().is_empty());
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unresolved_identical_send_blocks_a_later_send_until_expiry() {
        let transport = MockTransport::new();
        *transport.send_result.lock().unwrap() = Some(Err(XApiError::Ambiguous {
            detail: "connection lost",
        }));
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let first = channel.prepare_send("user:42", &text).await.unwrap();
        let _ = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &first.approval_id,
                &first.confirmation_code,
            )
            .await;

        let second = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &second.approval_id,
                &second.confirmation_code,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("awaiting reconciliation"));
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
        assert_eq!(channel.ambiguous_sends().len(), 1);

        let interval_ms = i64::try_from(channel.config().poll_interval().as_millis())
            .expect("poll interval fits in i64");
        channel.ambiguous.lock().unwrap().entries[0]
            .send
            .attempted_at_unix_ms = now_unix_ms()
            .saturating_sub(interval_ms.saturating_mul(2))
            .saturating_sub(AMBIGUOUS_RECONCILE_MARGIN_MS)
            .saturating_sub(1);
        *transport.send_result.lock().unwrap() = None;
        let third = channel.prepare_send("user:42", &text).await.unwrap();
        channel
            .send_text_confirmed(
                "user:42",
                &text,
                &third.approval_id,
                &third.confirmation_code,
            )
            .await
            .unwrap();
        assert_eq!(transport.sends.lock().unwrap().len(), 2);
        assert!(channel.ambiguous_sends().is_empty());
    }

    #[tokio::test]
    async fn same_body_sends_through_overlapping_target_forms_conflict() {
        for (first_target, second_target) in [
            ("user:42", "conversation:123456789012345"),
            ("conversation:123456789012345", "user:42"),
        ] {
            let transport = MockTransport::new();
            *transport.send_result.lock().unwrap() = Some(Err(XApiError::Ambiguous {
                detail: "connection lost",
            }));
            let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
            let text = SecretBytes::from_text("hello");
            let first = channel.prepare_send(first_target, &text).await.unwrap();
            let _ = channel
                .send_text_confirmed(
                    first_target,
                    &text,
                    &first.approval_id,
                    &first.confirmation_code,
                )
                .await;

            let second = channel.prepare_send(second_target, &text).await.unwrap();
            let error = channel
                .send_text_confirmed(
                    second_target,
                    &text,
                    &second.approval_id,
                    &second.confirmation_code,
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("overlapping target"));
            assert_eq!(transport.sends.lock().unwrap().len(), 1);
            assert_eq!(channel.ambiguous_sends().len(), 1);
        }
    }

    #[test]
    fn ambiguous_capacity_never_evicts_an_unresolved_attempt() {
        let mut ambiguous = Ambiguous::new();
        let now = now_unix_ms();
        let interval = Duration::from_secs(MIN_POLL_INTERVAL_SECONDS);
        for value in 0..AMBIGUOUS_CAPACITY {
            let id = ambiguous
                .insert_pending(
                    AmbiguousSend {
                        target: SendTarget::Participant(value.to_string()),
                        authenticated_user_id: "99".into(),
                        body_hash: hash_text("hello"),
                        body_size: 5,
                        attempted_at_unix_ms: now,
                        reconciled_event_id: None,
                    },
                    now,
                    interval,
                )
                .unwrap();
            ambiguous.finish_ambiguous(id);
        }
        let first_id = ambiguous.entries[0].id;
        let error = ambiguous
            .insert_pending(
                AmbiguousSend {
                    target: SendTarget::Participant("64".into()),
                    authenticated_user_id: "99".into(),
                    body_hash: hash_text("hello"),
                    body_size: 5,
                    attempted_at_unix_ms: now,
                    reconciled_event_id: None,
                },
                now,
                interval,
            )
            .unwrap_err();
        assert_eq!(error, AmbiguousInsertError::Capacity);
        assert_eq!(ambiguous.entries.len(), AMBIGUOUS_CAPACITY);
        assert!(ambiguous.entries.iter().any(|entry| entry.id == first_id));
    }

    #[tokio::test]
    async fn cancelling_a_send_allows_its_pending_metadata_to_expire() {
        let transport = BlockingSendTransport::new(Ok(crate::transport::SendOutcome {
            dm_conversation_id: "123456789012345".into(),
            dm_event_id: "110".into(),
        }));
        let channel = channel(transport.clone() as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let send_channel = Arc::clone(&channel);
        let approval_id = preview.approval_id.clone();
        let confirmation_code = preview.confirmation_code.clone();
        let send = tokio::spawn(async move {
            send_channel
                .send_text_confirmed("user:42", &text, &approval_id, &confirmation_code)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), transport.started.notified())
            .await
            .expect("send transport did not start");

        send.abort();
        assert!(send.await.unwrap_err().is_cancelled());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

        let now = now_unix_ms();
        let interval = channel.config().poll_interval();
        let interval_ms = i64::try_from(interval.as_millis()).unwrap();
        {
            let mut ambiguous = channel.ambiguous.lock().unwrap();
            assert_eq!(ambiguous.entries.len(), 1);
            assert!(!ambiguous.entries[0].in_flight);
            ambiguous.entries[0].send.attempted_at_unix_ms = now
                .saturating_sub(interval_ms.saturating_mul(2))
                .saturating_sub(AMBIGUOUS_RECONCILE_MARGIN_MS)
                .saturating_sub(1);
            ambiguous.prune_expired(now, interval);
        }
        assert!(channel.ambiguous_sends().is_empty());
    }

    #[tokio::test]
    async fn confirmed_event_ids_cannot_reconcile_an_earlier_ambiguous_send() {
        let mut ambiguous = Ambiguous::new();
        ambiguous.push(AmbiguousSend {
            target: SendTarget::Participant("42".into()),
            authenticated_user_id: "99".into(),
            body_hash: hash_text("hello"),
            body_size: 5,
            attempted_at_unix_ms: parse_created_at("2099-01-02T03:04:05Z")
                .expect("valid fixed timestamp"),
            reconciled_event_id: None,
        });
        ambiguous.record_confirmed_event("111");
        let mut confirmed = event("111", "hello");
        confirmed.participant_ids = vec!["42".into(), "99".into()];
        confirmed.sender_id = Some("99".into());
        confirmed.created_at = Some("2099-01-02T03:04:05Z".into());
        assert!(
            ambiguous
                .reconcile_event(
                    &confirmed,
                    "99",
                    Duration::from_secs(MIN_POLL_INTERVAL_SECONDS),
                )
                .is_none()
        );

        let mut candidate = event("112", "hello");
        candidate.participant_ids = vec!["42".into(), "99".into()];
        candidate.sender_id = Some("99".into());
        candidate.created_at = Some("2099-01-02T03:04:05Z".into());
        assert!(
            ambiguous
                .reconcile_event(
                    &candidate,
                    "99",
                    Duration::from_secs(MIN_POLL_INTERVAL_SECONDS),
                )
                .is_some()
        );
    }

    #[tokio::test]
    async fn an_ambiguous_send_only_reconciles_after_a_matching_own_event() {
        let transport = MockTransport::new();
        *transport.send_result.lock().unwrap() = Some(Err(XApiError::Ambiguous {
            detail: "connection lost",
        }));
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let _ = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await;

        let mut ambiguous = channel
            .ambiguous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let attempt_time = "2099-01-02T03:04:05Z";
        ambiguous.entries[0].send.attempted_at_unix_ms =
            parse_created_at(attempt_time).expect("valid fixed timestamp");
        let mut inbound = event("108", "hello");
        inbound.created_at = Some("2020-01-01T00:00:00Z".into());
        let poll_interval = Duration::from_secs(MIN_POLL_INTERVAL_SECONDS);
        assert!(
            ambiguous
                .reconcile_event(&inbound, "99", poll_interval)
                .is_none()
        );
        let mut recipient_copy = event("108", "hello");
        recipient_copy.participant_ids = vec!["42".into(), "99".into()];
        recipient_copy.created_at = Some(attempt_time.into());
        assert!(
            ambiguous
                .reconcile_event(&recipient_copy, "99", poll_interval)
                .is_none()
        );

        let mut group_copy = event("109", "hello");
        group_copy.participant_ids = vec!["42".into(), "99".into(), "77".into()];
        group_copy.sender_id = Some("99".into());
        group_copy.created_at = Some(attempt_time.into());
        assert!(
            ambiguous
                .reconcile_event(&group_copy, "99", poll_interval)
                .is_none()
        );

        let mut late_event = event("110", "hello");
        late_event.participant_ids = vec!["42".into(), "99".into()];
        late_event.sender_id = Some("99".into());
        late_event.created_at = Some("2099-01-02T03:11:06Z".into());
        assert!(
            ambiguous
                .reconcile_event(&late_event, "99", poll_interval)
                .is_none()
        );

        let mut candidate = event("111", "hello");
        candidate.participant_ids = vec!["42".into(), "99".into()];
        candidate.sender_id = Some("99".into());
        candidate.created_at = Some(attempt_time.into());
        let reconciled = ambiguous.reconcile_event(&candidate, "99", poll_interval);
        assert_eq!(
            reconciled.and_then(|entry| entry.reconciled_event_id),
            Some("111".to_owned())
        );
        // A second event with the same body does not reconcile twice.
        assert!(
            ambiguous
                .reconcile_event(&candidate, "99", poll_interval)
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_unrelated_event_does_not_reconcile() {
        let transport = MockTransport::new();
        *transport.send_result.lock().unwrap() = Some(Err(XApiError::Ambiguous {
            detail: "connection lost",
        }));
        let channel = channel(Arc::clone(&transport) as Arc<dyn XTransport>);
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let _ = channel
            .send_text_confirmed(
                "user:42",
                &text,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await;

        let mut ambiguous = channel
            .ambiguous
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            ambiguous
                .reconcile_event(
                    &event("109", "different"),
                    "99",
                    Duration::from_secs(MIN_POLL_INTERVAL_SECONDS),
                )
                .is_none()
        );
    }

    #[tokio::test]
    async fn ambiguous_reconciliation_covers_each_configured_polling_cadence() {
        for (interval_seconds, at_deadline, one_second_late) in [
            (
                MIN_POLL_INTERVAL_SECONDS,
                "2099-01-02T03:11:05Z",
                "2099-01-02T03:11:06Z",
            ),
            (
                MAX_POLL_INTERVAL_SECONDS,
                "2099-01-02T05:05:05Z",
                "2099-01-02T05:05:06Z",
            ),
        ] {
            let interval = Duration::from_secs(interval_seconds);
            let attempted_at_unix_ms =
                parse_created_at("2099-01-02T03:04:05Z").expect("valid fixed timestamp");
            let mut ambiguous = Ambiguous::new();
            ambiguous.push(AmbiguousSend {
                target: SendTarget::Participant("42".into()),
                authenticated_user_id: "99".into(),
                body_hash: hash_text("hello"),
                body_size: 5,
                attempted_at_unix_ms,
                reconciled_event_id: None,
            });
            let mut on_time = event("111", "hello");
            on_time.participant_ids = vec!["42".into(), "99".into()];
            on_time.sender_id = Some("99".into());
            on_time.created_at = Some(at_deadline.into());
            assert!(
                ambiguous
                    .reconcile_event(&on_time, "99", interval)
                    .is_some(),
                "the event at the exact {interval_seconds}s cadence deadline must reconcile"
            );

            let mut late = Ambiguous::new();
            late.push(AmbiguousSend {
                target: SendTarget::Participant("42".into()),
                authenticated_user_id: "99".into(),
                body_hash: hash_text("hello"),
                body_size: 5,
                attempted_at_unix_ms,
                reconciled_event_id: None,
            });
            let mut late_event = event("112", "hello");
            late_event.participant_ids = vec!["42".into(), "99".into()];
            late_event.sender_id = Some("99".into());
            late_event.created_at = Some(one_second_late.into());
            assert!(
                late.reconcile_event(&late_event, "99", interval).is_none(),
                "an event beyond the bounded cadence window must not reconcile"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_reconciliation_covers_an_intervening_backlog_poll_without_resending() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(MIN_POLL_INTERVAL_SECONDS);
        let mut newest = page(Some("OLDER"));
        newest.data = vec![event("101", "first")];
        let backlog = page(None);
        let mut matching_newest = page(None);
        let mut matching_event = event("110", "hello");
        matching_event.participant_ids = vec!["42".into(), "99".into()];
        matching_event.sender_id = Some("99".into());
        // Two intervals after the fixed attempt time, plus one second. This
        // is outside the old one-interval-plus-margin deadline.
        matching_event.created_at = Some("2099-01-02T03:07:06Z".into());
        matching_newest.data = vec![matching_event];
        let transport = PollingTransport::new(vec![
            Ok((newest, RateLimitSnapshot::default())),
            Ok((backlog, RateLimitSnapshot::default())),
            Ok((matching_newest, RateLimitSnapshot::default())),
        ]);
        let ambiguous = Arc::new(Mutex::new(Ambiguous::new()));
        let (sender, mut receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let (stop, stop_rx) = watch::channel(false);
        let task = PollingTask {
            transport: transport.clone(),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            ambiguous: Arc::clone(&ambiguous),
            stop: stop_rx,
            interval,
            max_results: 2,
            cursor_path: Some(path.clone()),
            cursor: PollCursor::new("99".into()),
        };
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        advance_until_calls(&transport, 1, interval).await;
        let first = receive_event(&mut receiver).await;
        assert_eq!(first.envelope.message_id, "101");

        // Insert the ambiguous send immediately after the newest read. The
        // next cycle is a backlog read; only the following newest read can
        // observe the matching own event.
        ambiguous.lock().unwrap().push(AmbiguousSend {
            target: SendTarget::Participant("42".into()),
            authenticated_user_id: "99".into(),
            body_hash: hash_text("hello"),
            body_size: 5,
            attempted_at_unix_ms: parse_created_at("2099-01-02T03:04:05Z")
                .expect("valid fixed timestamp"),
            reconciled_event_id: None,
        });

        advance_until_calls(&transport, 2, interval).await;
        // The durable file is the pre-request replay checkpoint. After the
        // backlog request it therefore still names that backlog token, rather
        // than the advanced newest-lane position.
        yield_until(
            || {
                PollCursor::load(&path, "99").is_ok_and(|cursor| {
                    cursor.next_poll() == PollKind::Backlog
                        && cursor.request_token().ok().flatten() == Some("OLDER")
                })
            },
            "pre-request backlog checkpoint",
        )
        .await;

        advance_until_calls(&transport, 3, interval).await;
        yield_until(
            || {
                let entries = ambiguous.lock().unwrap();
                entries.entries[0].send.reconciled_event_id.as_deref() == Some("110")
            },
            "ambiguous send reconciliation",
        )
        .await;
        // The matching own event is excluded from delivery, and the next
        // durable checkpoint deliberately remains at the pre-request position.
        yield_until(
            || {
                PollCursor::load(&path, "99").is_ok_and(|cursor| {
                    cursor.next_poll() == PollKind::Newest
                        && cursor.request_token().ok().flatten().is_none()
                        && cursor.newest_event_is_seen("101")
                        && !cursor.newest_event_is_seen("110")
                })
            },
            "pre-request newest checkpoint",
        )
        .await;
        assert_eq!(transport.send_call_count(), 0);
        assert_eq!(transport.tokens(), vec![None, Some("OLDER".into()), None]);

        let _ = stop.send(true);
        finish_task(handle, "polling shutdown after reconciliation").await;
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn duplicate_events_are_dropped_without_closing_the_event_source() {
        let channel = channel(MockTransport::new());
        assert!(channel.enqueue_event(event("201", "hello")));
        let first = channel.next_event().await.unwrap();
        assert_eq!(first.envelope.message_id, "201");
        assert!(channel.enqueue_event(event("201", "hello")));
        assert!(channel.enqueue_event(event("202", "another")));
        let next = channel.next_event().await.unwrap();
        assert_eq!(next.envelope.message_id, "202");
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_newest_event_does_not_advance_and_corrected_event_is_delivered() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let mut malformed_newest = page(Some("OLDER"));
        malformed_newest.data = vec![
            malformed_participant_event("105"),
            malformed_event("104"),
            event("103", "three"),
            event("101", "one"),
        ];
        let mut corrected_newest = page(Some("OLDER"));
        corrected_newest.data = vec![
            event("105", "five"),
            event("104", "four"),
            event("103", "three"),
            event("101", "one"),
        ];
        let transport = PollingTransport::new(vec![
            Ok((malformed_newest, RateLimitSnapshot::default())),
            Ok((corrected_newest, RateLimitSnapshot::default())),
        ]);
        let (task, _stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            4,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        tokio::time::advance(interval).await;
        let first = receive_event(&mut receiver).await;
        let second = receive_event(&mut receiver).await;
        assert_eq!(first.envelope.message_id, "101");
        assert_eq!(second.envelope.message_id, "103");
        finish_task(handle, "malformed newest page shutdown").await;

        // The malformed newest id never became a high-water mark and the
        // returned backlog token was not persisted.
        assert!(!path.exists());
        assert_eq!(transport.tokens(), vec![None]);

        // A corrected page is readable from the same untouched position. The
        // formerly malformed newest event is delivered rather than suppressed
        // as already seen.
        let (task, stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            4,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "103", "104", "105"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected newest page shutdown").await;

        // Whether the empty queue allowed a save or not, the durable file is
        // the pre-request untouched cursor, never the advanced high-water mark.
        assert_eq!(
            PollCursor::load(&path, "99").unwrap(),
            PollCursor::new("99".into())
        );
        assert_eq!(transport.tokens(), vec![None, None]);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn missing_event_type_fails_newest_page_without_advancing_and_replays() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let mut missing_type = event("102", "two");
        missing_type.event_type = None;
        let mut malformed_newest = page(Some("OLDER"));
        malformed_newest.data = vec![event("103", "three"), missing_type, event("101", "one")];
        let mut corrected_newest = page(Some("OLDER"));
        corrected_newest.data = vec![
            event("103", "three"),
            event("102", "two"),
            event("101", "one"),
        ];
        let transport = PollingTransport::new(vec![
            Ok((malformed_newest, RateLimitSnapshot::default())),
            Ok((corrected_newest, RateLimitSnapshot::default())),
        ]);
        let (task, _stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        tokio::time::advance(interval).await;
        let first = receive_event(&mut receiver).await;
        let second = receive_event(&mut receiver).await;
        assert_eq!(first.envelope.message_id, "101");
        assert_eq!(second.envelope.message_id, "103");
        finish_task(handle, "missing event type newest page shutdown").await;
        assert!(!path.exists());
        assert_eq!(transport.tokens(), vec![None]);

        // The corrected type is delivered from the untouched newest position.
        let (task, stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "102", "103"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected missing event type page shutdown").await;
        assert_eq!(transport.tokens(), vec![None, None]);
        assert_eq!(
            PollCursor::load(&path, "99").unwrap(),
            PollCursor::new("99".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_event_type_fails_backlog_page_without_advancing_and_replays() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let mut cursor = PollCursor::new("99".into());
        cursor
            .after_newest(Some("UNREAD".into()), true, Some("100"), Some("100"))
            .unwrap();
        cursor.save(&path).unwrap();
        let before = cursor.clone();

        let mut unknown_type = event("101", "one");
        unknown_type.event_type = Some("FutureEventType".into());
        let mut malformed_backlog = page(Some("OLDER-2"));
        malformed_backlog.data = vec![event("102", "two"), unknown_type];
        let mut corrected_backlog = page(Some("OLDER-2"));
        corrected_backlog.data = vec![event("102", "two"), event("101", "one")];
        let transport = PollingTransport::new(vec![
            Ok((malformed_backlog, RateLimitSnapshot::default())),
            Ok((corrected_backlog, RateLimitSnapshot::default())),
        ]);
        let (task, _stop, mut receiver) =
            polling_task_with_interval(transport.clone(), Some(path.clone()), cursor, 2, interval);
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        tokio::time::advance(interval).await;
        let valid_neighbor = receive_event(&mut receiver).await;
        assert_eq!(valid_neighbor.envelope.message_id, "102");
        finish_task(handle, "unknown event type backlog page shutdown").await;
        assert_eq!(PollCursor::load(&path, "99").unwrap(), before);
        assert_eq!(transport.tokens(), vec![Some("UNREAD".into())]);

        // The same unread backlog token is requested again, and the corrected
        // event is delivered rather than hidden by an advanced page token.
        let (task, stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            before.clone(),
            2,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "102"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected unknown event type page shutdown").await;
        assert_eq!(
            transport.tokens(),
            vec![Some("UNREAD".into()), Some("UNREAD".into())]
        );
        assert_eq!(PollCursor::load(&path, "99").unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_backoff_replaces_the_normal_poll_interval() {
        let interval = Duration::from_secs(3_600);
        let transport = PollingTransport::new(vec![
            Err(XApiError::RateLimited {
                retry_after_seconds: 60,
                reset_unix_seconds: None,
            }),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let (task, stop, _receiver) = polling_task_with_interval(
            transport.clone(),
            None,
            PollCursor::new("99".into()),
            2,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        tokio::time::advance(interval).await;
        yield_until(|| transport.tokens().len() == 1, "first rate-limited poll").await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::task::yield_now().await;
        assert_eq!(transport.tokens().len(), 1);

        // The retry window itself is the delay. The poller must not add another
        // full configured interval after the 60-second backoff.
        tokio::time::advance(Duration::from_secs(1)).await;
        yield_until(
            || transport.tokens().len() == 2,
            "poll after rate-limit backoff",
        )
        .await;
        let _ = stop.send(true);
        finish_task(handle, "rate-limit backoff shutdown").await;
    }

    #[tokio::test(start_paused = true)]
    async fn invalid_event_id_fails_the_page_and_the_corrected_page_replays() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let mut malformed_newest = page(Some("OLDER"));
        malformed_newest.data = vec![
            event("103", "three"),
            event("not-numeric", "must not be delivered or reconciled"),
            event("101", "one"),
        ];
        let mut corrected_newest = page(None);
        corrected_newest.data = vec![
            event("103", "three"),
            event("102", "two"),
            event("101", "one"),
        ];
        let transport = PollingTransport::new(vec![
            Ok((malformed_newest, RateLimitSnapshot::default())),
            Ok((corrected_newest, RateLimitSnapshot::default())),
        ]);
        let (task, _stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;

        // Safe valid neighbors are still delivered oldest-first, but the
        // invalid id prevents either cursor lane or the page token advancing.
        let first = receive_event(&mut receiver).await;
        let second = receive_event(&mut receiver).await;
        assert_eq!(first.envelope.message_id, "101");
        assert_eq!(second.envelope.message_id, "103");
        finish_task(handle, "invalid event id page shutdown").await;
        assert!(!path.exists());
        assert_eq!(transport.tokens(), vec![None]);

        // A corrected page replays from the untouched position and delivers
        // every event, including the formerly invalid middle event.
        let (task, stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "102", "103"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected invalid event id page shutdown").await;
        assert_eq!(transport.tokens(), vec![None, None]);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn http_transport_retains_backlog_after_a_malformed_event_and_delivers_its_correction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let mut cursor = PollCursor::new("99".into());
        cursor
            .after_newest(Some("UNREAD".into()), true, Some("100"), Some("100"))
            .unwrap();
        cursor.save(&path).unwrap();
        let before = cursor.clone();

        let malformed_backlog = serde_json::json!({
            "data": [
                {
                    "id": "102",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "participant_ids": ["42"],
                    "text": "malformed"
                },
                {
                    "id": "101",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "one"
                }
            ],
            "meta": { "next_token": "OLDER-2" }
        })
        .to_string();
        let corrected_backlog = serde_json::json!({
            "data": [
                {
                    "id": "102",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "two"
                },
                {
                    "id": "101",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "one"
                }
            ],
            "meta": { "next_token": "OLDER-2" }
        })
        .to_string();
        let (base, requests, server) = spawn_http_server(vec![
            (200, malformed_backlog, None),
            (200, corrected_backlog, None),
        ])
        .await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(base);
        let transport = Arc::new(crate::transport::HttpTransport::new(config).unwrap());
        let (task, _stop, mut receiver) =
            polling_task_with_interval(transport.clone(), Some(path.clone()), cursor, 2, interval);
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;

        tokio::time::advance(interval).await;
        let valid_neighbor = receive_event(&mut receiver).await;
        assert_eq!(valid_neighbor.envelope.message_id, "101");
        finish_task(handle, "malformed backlog page shutdown").await;
        assert_eq!(PollCursor::load(&path, "99").unwrap(), before);

        // The same unread token is requested again. The corrected event is
        // delivered instead of being skipped by an advanced backlog position.
        let (task, stop, mut receiver) =
            polling_task_with_interval(transport, Some(path.clone()), before.clone(), 2, interval);
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "102"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected backlog page shutdown").await;
        finish_task(server, "HTTP fixture shutdown").await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("pagination_token=UNREAD"));
        assert!(requests[1].contains("pagination_token=UNREAD"));
        drop(requests);

        // The poller persists the pre-request replay checkpoint, so a
        // corrected page cannot make the durable cursor skip its own events.
        assert_eq!(PollCursor::load(&path, "99").unwrap(), before);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn http_transport_rejects_undecodable_items_and_replays_the_corrected_page() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let interval = Duration::from_secs(60);
        let malformed = serde_json::json!({
            "data": [
                {
                    "id": "103",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "three"
                },
                { "id": 102, "text": "wrong typed id" },
                {
                    "id": "101",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "one"
                }
            ],
            "meta": { "next_token": "OLDER" }
        })
        .to_string();
        let corrected = serde_json::json!({
            "data": [
                {
                    "id": "103",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "three"
                },
                {
                    "id": "102",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "two"
                },
                {
                    "id": "101",
                    "event_type": "MessageCreate",
                    "dm_conversation_id": "123456789012345",
                    "sender_id": "42",
                    "participant_ids": ["42"],
                    "text": "one"
                }
            ],
            "meta": { "next_token": "OLDER" }
        })
        .to_string();
        let (base, requests, server) =
            spawn_http_server(vec![(200, malformed, None), (200, corrected, None)]).await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(base);
        let transport = Arc::new(crate::transport::HttpTransport::new(config).unwrap());

        let (task, _stop, mut receiver) = polling_task_with_interval(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        finish_task(handle, "undecodable page shutdown").await;
        assert!(!path.exists());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));

        // The raw id on the undecodable item never became a cursor boundary.
        // Restarting from the untouched position replays the corrected item
        // together with its valid neighbors instead of permanently losing it.
        let (task, stop, mut receiver) = polling_task_with_interval(
            transport,
            Some(path.clone()),
            PollCursor::new("99".into()),
            3,
            interval,
        );
        let handle = tokio::spawn(run_polling(task));
        tokio::task::yield_now().await;
        tokio::time::advance(interval).await;
        for expected in ["101", "102", "103"] {
            let message = receive_event(&mut receiver).await;
            assert_eq!(message.envelope.message_id, expected);
        }
        let _ = stop.send(true);
        finish_task(handle, "corrected page shutdown").await;
        finish_task(server, "HTTP fixture shutdown").await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].contains("pagination_token"));
        assert!(!requests[1].contains("pagination_token"));
        drop(requests);

        assert_eq!(
            PollCursor::load(&path, "99").unwrap(),
            PollCursor::new("99".into())
        );
    }

    #[tokio::test]
    async fn http_transport_keeps_page_level_structural_failures_closed() {
        let (base, requests, server) =
            spawn_http_server(vec![(200, r#"{"data":{}}"#.into(), None)]).await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(base);
        let transport = crate::transport::HttpTransport::new(config).unwrap();
        let error = transport
            .fetch_events(&EventQuery::AllConversations, None, 2)
            .await
            .unwrap_err();
        assert_eq!(error, XApiError::Malformed);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn documented_dm_event_query_avoids_http_400_and_saves_the_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let empty: String = r#"{"data":[],"meta":{}}"#.into();
        let (base, requests, server) =
            spawn_http_server(vec![(200, empty.clone(), None), (200, empty, None)]).await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(base);
        let transport = Arc::new(crate::transport::HttpTransport::new(config).unwrap());
        let (task, stop, _receiver) = polling_task_with_max_results(
            transport,
            Some(path.clone()),
            PollCursor::new("99".into()),
            2,
        );
        let handle = tokio::spawn(run_polling(task));

        tokio::time::timeout(Duration::from_secs(2), async {
            while requests.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("documented selectors must keep polling instead of receiving HTTP 400");
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| dm_event_query_is_documented(request))
        );
        drop(requests);

        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
    }

    #[tokio::test]
    async fn http_server_errors_are_ambiguous_and_never_retried() {
        for (status, declared_length) in
            [(500, None), (502, None), (503, None), (503, Some(10_000))]
        {
            let body = serde_json::json!({
                "errors": [{
                    "type": "https://api.x.com/2/problems/private-response-body",
                    "detail": "private-response-body"
                }]
            })
            .to_string();
            let (base, requests, server) =
                spawn_http_server(vec![(status, body, declared_length)]).await;
            let config = XConfig::new("test-token")
                .with_user_id("99")
                .with_api_base(base);
            let transport = Arc::new(crate::transport::HttpTransport::new(config).unwrap());
            let channel = channel(transport);
            let text = SecretBytes::from_text("hello");
            let preview = channel.prepare_send("user:42", &text).await.unwrap();
            let error = channel
                .send_text_confirmed(
                    "user:42",
                    &text,
                    &preview.approval_id,
                    &preview.confirmation_code,
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("ambiguous"));
            assert!(!error.to_string().contains("private-response-body"));

            let ambiguous = channel.ambiguous_sends();
            assert_eq!(ambiguous.len(), 1);
            assert_eq!(ambiguous[0].target, SendTarget::Participant("42".into()));
            assert_eq!(ambiguous[0].body_size, 5);
            assert!(!format!("{ambiguous:?}").contains("hello"));

            let replay = channel
                .send_text_confirmed(
                    "user:42",
                    &text,
                    &preview.approval_id,
                    &preview.confirmation_code,
                )
                .await
                .unwrap_err();
            assert!(matches!(replay, EmoError::InvalidSendConfirmation));
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn polling_alternates_newest_and_backlog_without_starving_new_dms() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut overflow = page(Some("OVERFLOW"));
        overflow.data = vec![event("102", "two"), event("101", "one")];
        let mut initial = page(Some("OLDER-1"));
        initial.data = vec![self_event("100")];
        let mut drained = page(None);
        drained.data = vec![self_event("100")];
        let transport = PollingTransport::new(vec![
            Ok((initial, RateLimitSnapshot::default())),
            Ok((page(Some("OLDER-2")), RateLimitSnapshot::default())),
            Ok((page(Some("IGNORED")), RateLimitSnapshot::default())),
            Ok((drained, RateLimitSnapshot::default())),
            Ok((page(Some("HISTORY")), RateLimitSnapshot::default())),
            Ok((overflow, RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let (task, stop, receiver) = polling_task(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 7).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        assert_eq!(
            transport.tokens(),
            vec![
                None,
                Some("OLDER-1".into()),
                None,
                Some("OLDER-2".into()),
                None,
                None,
                Some("OVERFLOW".into()),
            ]
        );
        let cursor = PollCursor::load(&path, "99").unwrap();
        // The overflow events are still in the volatile queue, so the durable
        // checkpoint remains at the older newest-page position rather than
        // advancing to the backlog request that produced those events.
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
    }

    #[tokio::test]
    async fn polling_does_not_restart_backlog_while_the_newest_page_remains_full() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut newest = page(Some("OLD-HISTORY"));
        newest.data = vec![self_event("101"), self_event("100")];
        let transport = PollingTransport::new(vec![
            Ok((newest.clone(), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
            Ok((newest.clone(), RateLimitSnapshot::default())),
            Ok((newest.clone(), RateLimitSnapshot::default())),
            Ok((newest, RateLimitSnapshot::default())),
        ]);
        let (task, stop, receiver) = polling_task(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 5).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        let tokens = transport.tokens();
        assert!(tokens.len() >= 5);
        assert_eq!(
            &tokens[..5],
            &[None, Some("OLD-HISTORY".into()), None, None, None]
        );
        assert!(tokens.iter().skip(2).all(Option::is_none));
        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
    }

    #[tokio::test]
    async fn polling_does_not_reenqueue_history_after_seen_id_eviction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut cursor = PollCursor::new("99".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("200"), Some("200"))
            .unwrap();
        cursor.after_backlog(None, Some("100")).unwrap();
        for id in 201..=(200 + SEEN_CAPACITY) {
            let id = id.to_string();
            cursor
                .after_newest(None, false, Some(&id), Some(&id))
                .unwrap();
        }
        cursor.save(&path).unwrap();
        let cursor = PollCursor::load(&path, "99").unwrap();

        // These normal events would be enqueued if polling relied only on
        // the volatile SeenIds window, which has already evicted ids 100/101.
        let mut old_history = page(Some("OLD-HISTORY"));
        old_history.data = vec![event("101", "one"), event("100", "zero")];
        let transport =
            PollingTransport::new(vec![Ok((old_history, RateLimitSnapshot::default()))]);
        let (task, stop, mut receiver) = polling_task(transport.clone(), Some(path), cursor);
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 1).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(transport.tokens().iter().all(Option::is_none));
    }

    #[tokio::test]
    async fn polling_restarts_backlog_only_for_unseen_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut seen_newest = page(Some("OLD-HISTORY"));
        seen_newest.data = vec![self_event("101"), self_event("100")];
        let mut overflow = page(Some("OVERFLOW"));
        overflow.data = vec![event("103", "two"), event("102", "one")];
        let mut drained = page(None);
        drained.data = vec![self_event("100")];
        let transport = PollingTransport::new(vec![
            Ok((seen_newest.clone(), RateLimitSnapshot::default())),
            Ok((drained, RateLimitSnapshot::default())),
            Ok((seen_newest, RateLimitSnapshot::default())),
            Ok((overflow, RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let (task, stop, receiver) = polling_task(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 5).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        assert_eq!(
            transport.tokens(),
            vec![
                None,
                Some("OLD-HISTORY".into()),
                None,
                None,
                Some("OVERFLOW".into()),
            ]
        );
        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("seen_through_event_id\":null")
        );
    }

    #[tokio::test]
    async fn fresh_cursor_checks_overflow_after_an_initially_empty_newest_page() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut overflow = page(Some("OVERFLOW"));
        overflow.data = vec![event("102", "two"), event("101", "one")];
        let transport = PollingTransport::new(vec![
            Ok((page(None), RateLimitSnapshot::default())),
            Ok((overflow.clone(), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
            Ok((overflow, RateLimitSnapshot::default())),
        ]);
        let (task, stop, mut receiver) = polling_task(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));

        let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.envelope.message_id, "101");
        assert_eq!(second.envelope.message_id, "102");
        wait_for_calls(&transport, 4).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            transport.tokens(),
            vec![None, None, Some("OVERFLOW".into()), None]
        );
        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn legacy_cursor_without_a_high_water_mark_checks_overflow_once() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        std::fs::write(
            &path,
            br#"{"version":1,"authenticated_user_id":"99","next_poll":"newest","backlog_token":null,"backlog_initialized":true}"#,
        )
        .unwrap();
        let mut overflow = page(Some("OVERFLOW"));
        overflow.data = vec![event("102", "two"), event("101", "one")];
        let transport = PollingTransport::new(vec![
            Ok((overflow.clone(), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
            Ok((overflow, RateLimitSnapshot::default())),
        ]);
        let cursor = PollCursor::load(&path, "99").unwrap();
        let (task, stop, mut receiver) = polling_task(transport.clone(), Some(path), cursor);
        let handle = tokio::spawn(run_polling(task));

        let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.envelope.message_id, "101");
        assert_eq!(second.envelope.message_id, "102");
        wait_for_calls(&transport, 3).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            transport.tokens(),
            vec![None, Some("OVERFLOW".into()), None]
        );
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn http_missing_data_rejects_the_page_without_advancing_or_delivering() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let (base, requests, server) = spawn_http_server(vec![(200, "{}".into(), None)]).await;
        let config = XConfig::new("test-token")
            .with_user_id("99")
            .with_api_base(base);
        let transport = Arc::new(crate::transport::HttpTransport::new(config).unwrap());
        let (task, _stop, mut receiver) =
            polling_task(transport, Some(path.clone()), PollCursor::new("99".into()));
        tokio::time::timeout(Duration::from_secs(2), run_polling(task))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(!path.exists());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn full_newest_page_without_valid_ids_stops_without_advancing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let legacy = br#"{"version":1,"authenticated_user_id":"99","next_poll":"newest","backlog_token":null,"backlog_initialized":true}"#;
        std::fs::write(&path, legacy).unwrap();
        let cursor = PollCursor::load(&path, "99").unwrap();
        let mut invalid = page(Some("OLDER"));
        invalid.data = vec![
            event("not-numeric", "invalid one"),
            event("12345678901234567890", "invalid two"),
        ];
        let transport = PollingTransport::new(vec![Ok((invalid, RateLimitSnapshot::default()))]);
        let (task, _stop, mut receiver) =
            polling_task(transport.clone(), Some(path.clone()), cursor);

        tokio::time::timeout(Duration::from_secs(2), run_polling(task))
            .await
            .unwrap();

        assert_eq!(transport.tokens(), vec![None]);
        assert_eq!(std::fs::read(&path).unwrap(), legacy.to_vec());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn unconsumed_events_keep_the_previous_durable_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut backlog = page(Some("OLDER"));
        backlog.data = vec![event("100", "one")];
        let transport = PollingTransport::new(vec![
            Ok((page(Some("BACKLOG")), RateLimitSnapshot::default())),
            Ok((backlog, RateLimitSnapshot::default())),
        ]);
        let (task, stop, receiver) = polling_task(
            transport.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 2).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
    }

    #[tokio::test]
    async fn transient_backlog_failure_retries_the_same_cursor() {
        let transport = PollingTransport::new(vec![
            Err(XApiError::NotSent {
                detail: "connection failed before the request".into(),
            }),
            Ok((page(Some("OLDER-2")), RateLimitSnapshot::default())),
            Ok((page(Some("IGNORED")), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let mut cursor = PollCursor::new("99".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("100"), Some("100"))
            .unwrap();
        let (task, stop, receiver) = polling_task(transport.clone(), None, cursor);
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&transport, 4).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        assert_eq!(
            transport.tokens(),
            vec![
                Some("BACKLOG".into()),
                Some("BACKLOG".into()),
                None,
                Some("OLDER-2".into()),
            ]
        );
    }

    #[tokio::test]
    async fn restart_resumes_the_persisted_backlog_lane() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let first = PollingTransport::new(vec![
            Ok((page(Some("RESTART-TOKEN")), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let (task, stop, receiver) = polling_task(
            first.clone(),
            Some(path.clone()),
            PollCursor::new("99".into()),
        );
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&first, 2).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);

        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        let second = PollingTransport::new(vec![Ok((page(None), RateLimitSnapshot::default()))]);
        let (task, stop, receiver) = polling_task(second.clone(), Some(path), cursor);
        let handle = tokio::spawn(run_polling(task));
        wait_for_calls(&second, 1).await;
        let _ = stop.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
        drop(receiver);
        assert_eq!(second.tokens(), vec![Some("RESTART-TOKEN".into())]);
    }

    #[tokio::test]
    async fn cursor_save_failure_stops_instead_of_advancing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing").join("x-poll-cursor.json");
        let transport = PollingTransport::new(vec![
            Ok((page(Some("OLDER")), RateLimitSnapshot::default())),
            Ok((page(None), RateLimitSnapshot::default())),
        ]);
        let (task, _stop, _receiver) =
            polling_task(transport.clone(), Some(path), PollCursor::new("99".into()));
        tokio::time::timeout(Duration::from_secs(2), run_polling(task))
            .await
            .expect("polling stops when the cursor cannot be saved");
        assert_eq!(transport.tokens(), vec![None]);
    }

    #[tokio::test]
    async fn rejected_backlog_stops_without_resetting_to_newest() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut cursor = PollCursor::new("99".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("100"), Some("100"))
            .unwrap();
        cursor.save(&path).unwrap();
        let transport = PollingTransport::new(vec![Err(XApiError::Rejected {
            status: 400,
            problem: Some("invalid-pagination-token".into()),
        })]);
        let (task, _stop, _receiver) = polling_task(transport.clone(), Some(path.clone()), cursor);
        tokio::time::timeout(Duration::from_secs(2), run_polling(task))
            .await
            .expect("polling stops on explicit backlog rejection");
        assert_eq!(transport.tokens(), vec![Some("BACKLOG".into())]);
        let cursor = PollCursor::load(&path, "99").unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("BACKLOG"));
    }

    #[tokio::test]
    async fn readiness_reflects_missing_credentials_and_polling_fails_closed() {
        let transport = MockTransport::new();
        let config = XConfig::new("");
        let channel = XChannel::new(config, Arc::clone(&transport) as Arc<dyn XTransport>).unwrap();
        assert_eq!(channel.readiness(), ChannelReadiness::MissingCredentials);
        assert_eq!(
            channel.info().readiness,
            Some(ChannelReadiness::MissingCredentials)
        );
        assert!(channel.connect().await.is_ok());
        assert!(channel.start_polling().await.is_err());
        assert_eq!(transport.fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cursor_load_failure_leaves_x_disconnected_without_aborting_startup() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        std::fs::write(&path, b"not-json").unwrap();
        let transport = MockTransport::new();
        let config = XConfig::new("token").with_user_id("99");
        let channel = XChannel::new_with_cursor_path(
            config,
            Arc::clone(&transport) as Arc<dyn XTransport>,
            Some(path),
        )
        .unwrap();

        assert!(channel.connect().await.is_ok());
        assert!(!channel.info().connected);
        assert!(channel.start_polling().await.is_err());
        assert_eq!(transport.fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn missing_entitlement_disables_capabilities_reads_and_sends() {
        let transport = MockTransport::new();
        let config = XConfig::new("token")
            .with_user_id("99")
            .with_readiness(ChannelReadiness::MissingEntitlement);
        let channel = XChannel::new(config, Arc::clone(&transport) as Arc<dyn XTransport>).unwrap();
        let info = channel.info();
        assert_eq!(info.readiness, Some(ChannelReadiness::MissingEntitlement));
        assert!(!info.connected);
        assert!(!info.can_send_text);

        assert!(channel.connect().await.is_ok());
        assert!(channel.start_polling().await.is_err());
        assert_eq!(transport.fetches.load(Ordering::SeqCst), 0);

        let text = SecretBytes::from_text("hello");
        assert!(channel.prepare_send("user:42", &text).await.is_err());
        assert!(
            channel
                .validate_send_confirmation("user:42", &text, "synthetic", "synthetic")
                .await
                .is_err()
        );
        assert!(channel.send_text("user:42", &text, None).await.is_err());
        assert!(
            channel
                .send_text_confirmed("user:42", &text, "synthetic", "synthetic")
                .await
                .is_err()
        );
        assert_eq!(transport.fetches.load(Ordering::SeqCst), 0);
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn readiness_defaults_to_implemented_but_unverified() {
        let channel = channel(MockTransport::new());
        assert_eq!(
            channel.readiness(),
            ChannelReadiness::ImplementedButUnverified
        );
        assert_eq!(
            channel.info().readiness,
            Some(ChannelReadiness::ImplementedButUnverified)
        );
    }
}
