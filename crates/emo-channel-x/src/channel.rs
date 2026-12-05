//! The X (Twitter) DM channel adapter.
//!
//! Inbound DMs arrive by bounded polling of the documented `api.x.com` read
//! endpoints. Outbound DMs require an explicit, one-time human confirmation
//! bound to the exact target and body.
//!
//! Privacy invariants:
//!
//! - Message bodies exist only in [`SecretBytes`] for the lifetime of the
//!   request that produced them.
//! - Nothing is written to disk, to a log line, to a crash report, or to a
//!   telemetry stream.
//! - The only retained identifiers are event ids, conversation ids, and
//!   body hashes, all bounded and all content-free.
//! - A send that cannot be classified is never retried blindly; it is
//!   recorded as metadata-only pending reconciliation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender, EmoError, EmoResult,
    EventSource, InboundMessage, SecretBytes, SendApprovalChannel, SendPreview, SentRef,
    now_unix_ms,
};
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::config::MAX_PAGES_PER_POLL;
use crate::config::XConfig;
use crate::model::{DmEvent, SendTarget, hash_text, into_inbound, parse_target};
use crate::transport::{EventQuery, XApiError, XTransport};

/// Bounded queue of inbound events waiting to be handed to the daemon.
pub const EVENT_QUEUE_CAPACITY: usize = 1_024;

/// Bounded set of seen DM event ids used for in-memory dedupe.
pub const SEEN_CAPACITY: usize = 4_096;

/// Bounded number of pending send confirmations.
pub const APPROVAL_CAPACITY: usize = 32;

/// Bounded number of sends whose outcome is unknown.
pub const AMBIGUOUS_CAPACITY: usize = 64;

/// How long a prepared send confirmation stays valid.
pub const APPROVAL_TTL: Duration = Duration::from_secs(120);

/// Upper bound on a DM body emo accepts.
pub const MAX_TEXT_BYTES: usize = 10_000;

/// A prepared, not-yet-sent message waiting for human confirmation.
struct PendingApproval {
    conversation_id: String,
    body_hash: String,
    confirmation_code: Zeroizing<String>,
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
/// Only metadata is retained: the target, the body hash, and the size. The
/// body itself is not kept, so an inbound event can still be reconciled by
/// hashing its text on arrival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousSend {
    pub target: SendTarget,
    pub body_hash: String,
    pub body_size: usize,
    pub attempted_at_unix_ms: i64,
    pub reconciled_event_id: Option<String>,
}

/// Bounded, content-free log of seen event ids.
struct SeenIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns true when the id was already present.
    fn insert(&mut self, id: &str) -> bool {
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

    fn take(&mut self, id: &str) -> Option<PendingApproval> {
        let approval = self.pending.remove(id)?;
        self.order.retain(|entry| entry != id);
        Some(approval)
    }
}

/// Bounded list of sends with an unknown outcome.
struct Ambiguous {
    entries: VecDeque<AmbiguousSend>,
}

impl Ambiguous {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }

    fn push(&mut self, entry: AmbiguousSend) {
        self.entries.push_back(entry);
        while self.entries.len() > AMBIGUOUS_CAPACITY {
            self.entries.pop_front();
        }
    }

    /// Try to match an inbound event against a pending ambiguous send.
    ///
    /// The comparison uses the body hash, so the body never has to be kept,
    /// and the target is matched against the event's own participants or
    /// conversation id.
    fn reconcile_event(&mut self, event: &DmEvent) -> Option<AmbiguousSend> {
        let body_hash = hash_text(event.text.as_deref().unwrap_or_default());
        let position = self.entries.iter().position(|entry| {
            entry.reconciled_event_id.is_none()
                && entry.body_hash == body_hash
                && target_matches_event(&entry.target, event)
        })?;
        let mut entry = self.entries[position].clone();
        entry.reconciled_event_id = Some(event.id.clone());
        self.entries[position] = entry.clone();
        Some(entry)
    }
}

/// Does a delivered event belong to the target of an ambiguous send?
fn target_matches_event(target: &SendTarget, event: &DmEvent) -> bool {
    match target {
        SendTarget::Participant(participant) => {
            event.sender_id.as_deref() == Some(participant.as_str())
                || event.participant_ids.iter().any(|id| id == participant)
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
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl XChannel {
    /// Production constructor. No network I/O happens until
    /// [`Channel::connect`], after the daemon owns its exclusive lock.
    pub fn new(config: XConfig, transport: Arc<dyn XTransport>) -> EmoResult<Arc<Self>> {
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

    /// Start the bounded polling loop.
    pub async fn start_polling(&self) -> EmoResult<()> {
        if self.config.access_token().is_empty() {
            return Err(EmoError::Channel("X access token is not configured".into()));
        }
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
        let user_id = self.config.user_id().map(str::to_owned);
        let task = tokio::spawn(async move {
            run_polling(PollingTask {
                transport,
                sender,
                connected: Arc::clone(&connected),
                ambiguous,
                stop,
                interval,
                max_results,
                user_id,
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
            .cloned()
            .collect()
    }

    /// Test seam: deliver an inbound event as if the poller had.
    #[doc(hidden)]
    pub fn enqueue_event(&self, event: DmEvent) -> bool {
        let user_id = self.config.user_id();
        let Some(message) = into_inbound(event, user_id) else {
            return false;
        };
        self.sender.try_send(message).is_ok()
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
    user_id: Option<String>,
}

/// The bounded polling loop.
///
/// At most [`MAX_PAGES_PER_POLL`] request is made per cycle. With the default
/// three-minute interval that is five requests per quarter hour, below the
/// lowest documented 15-request quota. The opaque cursor is retained in
/// memory so a backlog drains one page per cycle. `429` responses and
/// rate-limit headers pause polling immediately.
async fn run_polling(task: PollingTask) {
    let PollingTask {
        transport,
        sender,
        connected,
        ambiguous,
        mut stop,
        interval,
        max_results,
        user_id,
    } = task;
    let query = EventQuery::AllConversations;
    let mut pagination_token: Option<String> = None;
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(interval) => {}
        }

        for _ in 0..MAX_PAGES_PER_POLL {
            let result = transport
                .fetch_events(&query, pagination_token.as_deref(), max_results)
                .await;
            match result {
                Ok((page, snapshot)) => {
                    connected.store(true, Ordering::SeqCst);
                    // Results are reverse chronological. Deliver them oldest first
                    // so the daemon sees a conversation in reading order.
                    for event in page.data.into_iter().rev() {
                        if let Some(entry) = ambiguous
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .reconcile_event(&event)
                        {
                            tracing::info!(
                                event_id = %event.id,
                                target = %entry.target.display(),
                                "ambiguous X send reconciled with an inbound event"
                            );
                        }
                        let Some(message) = into_inbound(event, user_id.as_deref()) else {
                            continue;
                        };
                        if sender.send(message).await.is_err() {
                            return;
                        }
                    }
                    pagination_token = page.meta.next_token;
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
                        break;
                    }
                    if pagination_token.is_none() {
                        break;
                    }
                }
                Err(XApiError::RateLimited {
                    retry_after_seconds,
                    ..
                }) => {
                    tracing::info!(retry_after_seconds, "X read was rate limited; backing off");
                    tokio::select! {
                        changed = stop.changed() => {
                            if changed.is_ok() && *stop.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(retry_after_seconds)) => {}
                    }
                    break;
                }
                Err(error) => {
                    connected.store(false, Ordering::SeqCst);
                    // An expired or otherwise invalid opaque cursor must not
                    // trap the poller. Resume from the latest page next cycle;
                    // bounded dedupe suppresses any overlap.
                    pagination_token = None;
                    tracing::warn!(error = %error, "X read failed");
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
        if self.readiness() == ChannelReadiness::MissingCredentials {
            return Err(EmoError::Channel("X access token is not configured".into()));
        }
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
        let approval_id = random_hex(16);
        let confirmation_code = Zeroizing::new(random_hex(4));
        let expires_at_ms = now_unix_ms() + i64::try_from(APPROVAL_TTL.as_millis()).unwrap_or(0);
        self.approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                approval_id.clone(),
                PendingApproval {
                    conversation_id: conversation_id.to_owned(),
                    body_hash: body_hash.clone(),
                    confirmation_code: Zeroizing::new(confirmation_code.to_string()),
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
            confirmation_code: confirmation_code.to_string(),
            expires_unix_ms: expires_at_ms,
        })
    }

    /// Send a prepared message. The confirmation is consumed before any
    /// network call, so a code can never be replayed.
    async fn send_text_confirmed(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<SentRef> {
        let target = parse_target(conversation_id)?;
        let body = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("X DM text must be UTF-8".into()))?;
        if body.is_empty() {
            return Err(EmoError::InvalidInput("X DM text is empty".into()));
        }
        let body_hash = text.hash();
        let approval = {
            let mut approvals = self
                .approvals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            approvals
                .take(approval_id)
                .ok_or(EmoError::InvalidSendConfirmation)?
        };
        if Instant::now() > approval.expires_at
            || !approval.matches(conversation_id, &body_hash, confirmation_code)
        {
            return Err(EmoError::InvalidSendConfirmation);
        }

        match self.transport.send_text(&target, body).await {
            Ok(sent) => Ok(SentRef {
                channel: self.id().to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: sent.dm_event_id,
                timestamp: now_unix_ms(),
                size: body.len(),
            }),
            Err(XApiError::Ambiguous { detail }) => {
                // The message may or may not exist on X. Record metadata only
                // and refuse to retry: the caller must reconcile first.
                self.ambiguous
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(AmbiguousSend {
                        target,
                        body_hash,
                        body_size: body.len(),
                        attempted_at_unix_ms: now_unix_ms(),
                        reconciled_event_id: None,
                    });
                Err(EmoError::Channel(format!(
                    "X send outcome is ambiguous and was not retried: {detail}"
                )))
            }
            Err(error) => Err(EmoError::Channel(error.to_string())),
        }
    }
}

#[async_trait]
impl Channel for XChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "X".into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: Some(self.readiness()),
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_polling().await
    }

    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

/// Random lowercase hex of `bytes` bytes.
fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    hex::encode(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EVENT_TYPE_MESSAGE_CREATE;
    use crate::transport::RateLimitSnapshot;

    struct MockTransport {
        pages: std::sync::Mutex<Vec<crate::model::DmEventPage>>,
        sends: std::sync::Mutex<Vec<(SendTarget, String)>>,
        send_result: std::sync::Mutex<Option<Result<String, XApiError>>>,
    }

    impl MockTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pages: std::sync::Mutex::new(Vec::new()),
                sends: std::sync::Mutex::new(Vec::new()),
                send_result: std::sync::Mutex::new(None),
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
                    dm_event_id: "event-1".into(),
                }),
            }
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
            text: Some(text.into()),
            attachments: vec![],
        }
    }

    fn channel(transport: Arc<dyn XTransport>) -> Arc<XChannel> {
        let config = XConfig::new("token");
        XChannel::new(config, transport).unwrap()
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
        assert_eq!(sent.message_id, "event-1");
        assert_eq!(sent.channel, "x");
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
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
    async fn a_wrong_code_is_rejected() {
        let channel = channel(MockTransport::new());
        let text = SecretBytes::from_text("hello");
        let preview = channel.prepare_send("user:42", &text).await.unwrap();
        let error = channel
            .send_text_confirmed("user:42", &text, &preview.approval_id, "00000000")
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::InvalidSendConfirmation));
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
    async fn an_ambiguous_send_is_reconciled_by_the_matching_inbound_event() {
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
        let reconciled = ambiguous.reconcile_event(&event("event-9", "hello"));
        assert_eq!(
            reconciled.and_then(|entry| entry.reconciled_event_id),
            Some("event-9".to_owned())
        );
        // A second event with the same body does not reconcile twice.
        assert!(
            ambiguous
                .reconcile_event(&event("event-10", "hello"))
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
                .reconcile_event(&event("event-9", "different"))
                .is_none()
        );
    }

    #[tokio::test]
    async fn duplicate_events_are_dropped_without_closing_the_event_source() {
        let channel = channel(MockTransport::new());
        assert!(channel.enqueue_event(event("evt-1", "hello")));
        let first = channel.next_event().await.unwrap();
        assert_eq!(first.envelope.message_id, "evt-1");
        assert!(channel.enqueue_event(event("evt-1", "hello")));
        assert!(channel.enqueue_event(event("evt-2", "another")));
        let next = channel.next_event().await.unwrap();
        assert_eq!(next.envelope.message_id, "evt-2");
    }

    #[tokio::test]
    async fn readiness_reflects_missing_credentials_and_polling_fails_closed() {
        let config = XConfig::new("");
        let channel = XChannel::new(config, MockTransport::new()).unwrap();
        assert_eq!(channel.readiness(), ChannelReadiness::MissingCredentials);
        assert_eq!(
            channel.info().readiness,
            Some(ChannelReadiness::MissingCredentials)
        );
        assert!(channel.start_polling().await.is_err());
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
