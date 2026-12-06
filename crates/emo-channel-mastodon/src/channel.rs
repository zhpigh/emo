use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, Envelope, EventSource,
    InboundMessage, MessageKind, SecretBytes, SentRef,
};
use tokio::sync::{mpsc, watch};

use crate::config::{MastodonConfig, valid_account_id};
use crate::normalize::{MAX_TEXT_BYTES, MastodonNotification};
use crate::transport::{MastodonTransport, TransportError};

pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
pub const SEEN_CAPACITY: usize = 2_048;
const MAX_BACKFILL_PAGES: usize = 8;
const MAX_BACKFILL_ITEMS: usize = 640;
const REPLY_TARGET_CAPACITY: usize = 4_096;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Default)]
struct SeenIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl SeenIds {
    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Returns `true` when the id was already present.
    fn insert(&mut self, id: String) -> bool {
        if !self.ids.insert(id.clone()) {
            return true;
        }
        self.order.push_back(id);
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        false
    }

    #[cfg(test)]
    fn remove(&mut self, id: &str) {
        if self.ids.remove(id)
            && let Some(index) = self.order.iter().position(|candidate| candidate == id)
        {
            self.order.remove(index);
        }
    }
}

#[derive(Default)]
struct ReplyTargets {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl ReplyTargets {
    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Returns `true` when this call inserted a new target.
    fn insert(&mut self, id: String) -> bool {
        if !self.ids.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > REPLY_TARGET_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        true
    }

    fn remove(&mut self, id: &str) {
        if self.ids.remove(id)
            && let Some(index) = self.order.iter().position(|candidate| candidate == id)
        {
            self.order.remove(index);
        }
    }
}

struct ReplyTargetPolicy {
    allowed_accounts: BTreeSet<String>,
    targets: Arc<Mutex<ReplyTargets>>,
}

impl ReplyTargetPolicy {
    fn new(allowed_accounts: BTreeSet<String>, targets: Arc<Mutex<ReplyTargets>>) -> Self {
        Self {
            allowed_accounts,
            targets,
        }
    }
}

pub struct MastodonChannel {
    config: MastodonConfig,
    transport: Arc<dyn MastodonTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<MastodonNotification>>,
    sender: mpsc::Sender<MastodonNotification>,
    connected: Arc<AtomicBool>,
    seen: Arc<Mutex<SeenIds>>,
    reply_targets: Arc<Mutex<ReplyTargets>>,
    stop: watch::Sender<bool>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MastodonChannel {
    pub fn new(config: MastodonConfig) -> Result<Arc<Self>, EmoError> {
        let transport = Arc::new(crate::transport::HttpTransport::new(&config)?);
        Self::with_transport(config, transport)
    }

    /// Test/recording seam. Construction performs no network I/O.
    pub fn with_transport(
        config: MastodonConfig,
        transport: Arc<dyn MastodonTransport>,
    ) -> Result<Arc<Self>, EmoError> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            seen: Arc::new(Mutex::new(SeenIds::default())),
            reply_targets: Arc::new(Mutex::new(ReplyTargets::default())),
            stop: watch::channel(false).0,
            poll_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &MastodonConfig {
        &self.config
    }

    /// Start one polling task. The daemon calls this only after acquiring its
    /// exclusive per-home lock.
    pub async fn connect(&self) -> EmoResult<()> {
        let mut task = self.poll_task.lock().await;
        if task.is_some() {
            return Ok(());
        }
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let seen = Arc::clone(&self.seen);
        let reply_target_policy = ReplyTargetPolicy::new(
            self.config.allowed_accounts().clone(),
            Arc::clone(&self.reply_targets),
        );
        let interval = self.config.poll_interval();
        let stop = self.stop.subscribe();
        *task = Some(tokio::spawn(async move {
            run_poll_loop(
                transport,
                sender,
                connected,
                seen,
                reply_target_policy,
                interval,
                stop,
            )
            .await;
        }));
        Ok(())
    }

    /// Test/recording seam: enqueue an already normalized notification.
    #[cfg(test)]
    pub fn enqueue_notification(&self, notification: MastodonNotification) -> bool {
        let id = notification.id.clone();
        let target = self
            .config
            .account_allowed(&notification.account_id)
            .then(|| {
                format!(
                    "mention:{}:{}",
                    notification.account_id, notification.status_id
                )
            });
        if self.seen.lock().unwrap().contains(&id) {
            return false;
        }
        let Ok(permit) = self.sender.try_reserve() else {
            return false;
        };
        let target_inserted = target
            .as_ref()
            .is_some_and(|target| self.reply_targets.lock().unwrap().insert(target.clone()));
        let already_seen = self.seen.lock().unwrap().insert(id.clone());
        if already_seen {
            if target_inserted {
                self.reply_targets
                    .lock()
                    .unwrap()
                    .remove(target.as_deref().unwrap());
            }
            return false;
        }
        permit.send(notification);
        true
    }
}

#[async_trait]
impl EventSource for MastodonChannel {
    fn id(&self) -> &str {
        "mastodon"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let notification = receiver.recv().await?;
            let Some(message) = normalize_inbound(notification) else {
                continue;
            };
            return Some(message);
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.poll_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for MastodonChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if !self.config.allow_send() {
            return Err(EmoError::NotPermitted);
        }
        let account_id = parse_conversation(conversation_id)?;
        if !self.config.account_allowed(account_id) {
            return Err(EmoError::NotPermitted);
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Mastodon text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(EmoError::InvalidInput(
                "Mastodon text must contain 1..=65536 UTF-8 bytes".into(),
            ));
        }
        let reply_id = reply_to
            .ok_or_else(|| {
                EmoError::InvalidInput(
                    "Mastodon sends must reply to a status reference from the same mention conversation"
                        .into(),
                )
            })
            .and_then(|reference| parse_message_reference(reference, account_id))?;
        let canonical_reference = format!("mention:{account_id}:{reply_id}");
        if !self
            .reply_targets
            .lock()
            .unwrap()
            .contains(&canonical_reference)
        {
            return Err(EmoError::NotPermitted);
        }
        let message_id = self
            .transport
            .create_status(text, &reply_id, self.config.visibility().as_str())
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: emo_core::now_unix_ms(),
            size: text.len(),
        })
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel(
            "Mastodon file sends are not implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Mastodon media downloads are not implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for MastodonChannel {
    async fn connect(&self) -> EmoResult<()> {
        MastodonChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Mastodon".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: self.config.allow_send() && !self.config.allowed_accounts().is_empty(),
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

fn normalize_inbound(notification: MastodonNotification) -> Option<InboundMessage> {
    let body = SecretBytes::from_text(notification.body.as_str());
    let mut envelope = Envelope::new(
        "mastodon",
        format!("mention:{}", notification.account_id),
        format!(
            "mention:{}:{}",
            notification.account_id, notification.status_id
        ),
        &notification.account_id,
        MessageKind::Text,
        body.len(),
        notification.reply_to,
        notification.mentions,
    );
    envelope.timestamp = notification.created_at_ms;
    let inbound = InboundMessage {
        envelope,
        body,
        attachments: Vec::new(),
    };
    inbound.validate().ok()?;
    Some(inbound)
}

pub fn parse_conversation(conversation_id: &str) -> EmoResult<&str> {
    let invalid = || EmoError::InvalidInput("invalid Mastodon mention conversation".into());
    let account_id = conversation_id
        .strip_prefix("mention:")
        .ok_or_else(invalid)?;
    if !valid_account_id(account_id) {
        return Err(invalid());
    }
    Ok(account_id)
}

pub fn parse_message_reference(reference: &str, account_id: &str) -> EmoResult<String> {
    let invalid = || EmoError::InvalidInput("invalid Mastodon reply reference".into());
    let prefix = format!("mention:{account_id}:");
    let status_id = reference.strip_prefix(&prefix).ok_or_else(invalid)?;
    if !valid_account_id(status_id) {
        return Err(invalid());
    }
    Ok(status_id.to_owned())
}

/// Poll the latest mention page and use only server-provided `Link` cursors to
/// walk backward through a burst. Notification ids are opaque dedupe keys; emo
/// never parses them as numbers or assumes response ordering.
///
/// The first page after process start is a bounded snapshot of the instance's
/// latest retained mentions. Later polling cycles drain backward for at most a
/// fixed number of pages and items, then restart at the latest page. Cursors,
/// dedupe ids, and observed reply targets are memory-only: delivery is at-least-once
/// while the process remains alive and notifications stay within the instance's
/// retained window, duplicates are possible after dedupe eviction, and a restart
/// can miss notifications that are no longer in the latest page.
async fn run_poll_loop(
    transport: Arc<dyn MastodonTransport>,
    sender: mpsc::Sender<MastodonNotification>,
    connected: Arc<AtomicBool>,
    seen: Arc<Mutex<SeenIds>>,
    reply_target_policy: ReplyTargetPolicy,
    interval: Duration,
    mut stop: watch::Receiver<bool>,
) {
    let ReplyTargetPolicy {
        allowed_accounts,
        targets: reply_targets,
    } = reply_target_policy;
    let mut started = false;
    let mut backfill_cursor: Option<String> = None;
    let mut pages_this_cycle = 0_usize;
    let mut cycle_items = 0_usize;
    let mut failures = 0_u32;
    loop {
        if *stop.borrow() {
            break;
        }
        let request_cursor = backfill_cursor.clone();
        let request = transport.mention_notifications(request_cursor.as_deref());
        tokio::pin!(request);
        let result = tokio::select! {
            _ = stop.changed() => {
                connected.store(false, Ordering::SeqCst);
                return;
            }
            result = &mut request => result,
        };
        match result {
            Ok(page) => {
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                pages_this_cycle += 1;
                let page_items = page.notifications.len();
                let process_count = page_items.min(MAX_BACKFILL_ITEMS.saturating_sub(cycle_items));
                let item_cap_reached = process_count < page_items;
                let mut unseen = 0_usize;
                for notification in page.notifications.into_iter().take(process_count) {
                    cycle_items += 1;
                    if seen.lock().unwrap().contains(&notification.id) {
                        continue;
                    }
                    let id = notification.id.clone();
                    let reply_target =
                        allowed_accounts
                            .contains(&notification.account_id)
                            .then(|| {
                                format!(
                                    "mention:{}:{}",
                                    notification.account_id, notification.status_id
                                )
                            });
                    // Reserve queue capacity first, then register send authority
                    // before `Permit::send` can wake the receiver. A caller that
                    // replies immediately after delivery must not race this write.
                    let permit = tokio::select! {
                        _ = stop.changed() => {
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        result = sender.reserve() => result,
                    };
                    let Ok(permit) = permit else {
                        connected.store(false, Ordering::SeqCst);
                        return;
                    };
                    let target_inserted = reply_target
                        .as_ref()
                        .is_some_and(|target| reply_targets.lock().unwrap().insert(target.clone()));
                    let already_seen = seen.lock().unwrap().insert(id.clone());
                    if already_seen {
                        if target_inserted {
                            reply_targets
                                .lock()
                                .unwrap()
                                .remove(reply_target.as_deref().unwrap());
                        }
                        continue;
                    }
                    permit.send(notification);
                    unseen += 1;
                }
                if !started {
                    // Do not walk the complete retained history on first start.
                    started = true;
                    backfill_cursor = None;
                    pages_this_cycle = 0;
                    cycle_items = 0;
                } else if unseen > 0
                    && !item_cap_reached
                    && cycle_items < MAX_BACKFILL_ITEMS
                    && page.next_max_id.is_some()
                    && pages_this_cycle < MAX_BACKFILL_PAGES
                {
                    backfill_cursor = page.next_max_id;
                } else {
                    // Hitting either deterministic work cap discards the
                    // remainder of this burst; the next tick starts at latest.
                    backfill_cursor = None;
                    pages_this_cycle = 0;
                    cycle_items = 0;
                }
            }
            Err(error) => {
                connected.store(false, Ordering::SeqCst);
                if is_permanent_error(&error) {
                    tracing::warn!(error = %error, "Mastodon polling paused");
                    return;
                }
                let delay = retry_delay(&error, failures);
                failures = failures.saturating_add(1);
                tracing::warn!(
                    error = %error,
                    retry_after_ms = delay.as_millis(),
                    "Mastodon polling failed; retrying"
                );
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        }
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
    connected.store(false, Ordering::SeqCst);
}

fn is_permanent_error(error: &TransportError) -> bool {
    matches!(
        error,
        TransportError::ResponseTooLarge
            | TransportError::Unauthorized
            | TransportError::Forbidden
            | TransportError::NotFound
            | TransportError::Malformed
    ) || matches!(
        error,
        TransportError::Http { status } if (300..500).contains(status) && !matches!(status, 408 | 425 | 429)
    )
}

fn retry_delay(error: &TransportError, failures: u32) -> Duration {
    match error {
        TransportError::RateLimited {
            retry_after: Some(retry_after),
        } => (*retry_after).clamp(Duration::from_millis(1), MAX_BACKOFF),
        _ => {
            let multiplier = 1_u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX);
            INITIAL_BACKOFF
                .saturating_mul(multiplier)
                .min(MAX_BACKOFF)
                .max(Duration::from_millis(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::{NotificationPage, StatusVisibility};
    use std::sync::Mutex as StdMutex;

    struct FakeTransport {
        requests: StdMutex<Vec<Option<String>>>,
        response: Result<NotificationPage, TransportError>,
    }

    #[async_trait]
    impl MastodonTransport for FakeTransport {
        async fn mention_notifications(
            &self,
            max_id: Option<&str>,
        ) -> Result<NotificationPage, TransportError> {
            self.requests
                .lock()
                .unwrap()
                .push(max_id.map(str::to_owned));
            self.response.clone()
        }

        async fn create_status(
            &self,
            _text: &str,
            _reply_to: &str,
            _visibility: &str,
        ) -> Result<String, TransportError> {
            Ok("100".into())
        }
    }

    struct SequenceTransport {
        requests: StdMutex<Vec<Option<String>>>,
        pages: StdMutex<VecDeque<NotificationPage>>,
    }

    #[async_trait]
    impl MastodonTransport for SequenceTransport {
        async fn mention_notifications(
            &self,
            max_id: Option<&str>,
        ) -> Result<NotificationPage, TransportError> {
            self.requests
                .lock()
                .unwrap()
                .push(max_id.map(str::to_owned));
            Ok(self
                .pages
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(NotificationPage {
                    notifications: Vec::new(),
                    next_max_id: None,
                }))
        }

        async fn create_status(
            &self,
            _text: &str,
            _reply_to: &str,
            _visibility: &str,
        ) -> Result<String, TransportError> {
            Ok("100".into())
        }
    }

    struct TimeoutThenEmptyTransport {
        requests: StdMutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl MastodonTransport for TimeoutThenEmptyTransport {
        async fn mention_notifications(
            &self,
            max_id: Option<&str>,
        ) -> Result<NotificationPage, TransportError> {
            let mut requests = self.requests.lock().unwrap();
            requests.push(max_id.map(str::to_owned));
            if requests.len() == 1 {
                Err(TransportError::Http { status: 408 })
            } else {
                Ok(NotificationPage {
                    notifications: Vec::new(),
                    next_max_id: None,
                })
            }
        }

        async fn create_status(
            &self,
            _text: &str,
            _reply_to: &str,
            _visibility: &str,
        ) -> Result<String, TransportError> {
            Ok("100".into())
        }
    }

    fn notification(id: &str) -> MastodonNotification {
        MastodonNotification {
            id: id.into(),
            status_id: id.into(),
            account_id: "7".into(),
            body: zeroize::Zeroizing::new("synthetic".to_owned()),
            reply_to: None,
            mentions: Vec::new(),
            created_at_ms: 1_796_560_496_000,
        }
    }

    fn page(ids: &[&str], next_max_id: Option<&str>) -> NotificationPage {
        NotificationPage {
            notifications: ids.iter().map(|id| notification(id)).collect(),
            next_max_id: next_max_id.map(str::to_owned),
        }
    }

    fn generated_page(prefix: &str, count: usize, next_max_id: Option<&str>) -> NotificationPage {
        NotificationPage {
            notifications: (0..count)
                .map(|index| notification(&format!("{prefix}-{index}")))
                .collect(),
            next_max_id: next_max_id.map(str::to_owned),
        }
    }

    fn config(allow_send: bool, accounts: &[&str]) -> MastodonConfig {
        MastodonConfig::new(
            "https://mastodon.example",
            "synthetic-token",
            allow_send,
            StatusVisibility::Unlisted,
            accounts.iter().map(|id| (*id).to_owned()),
            Duration::from_millis(1_000),
        )
    }

    #[tokio::test]
    async fn send_requires_explicit_adapter_authorization_account_and_reply() {
        let transport = Arc::new(FakeTransport {
            requests: StdMutex::new(Vec::new()),
            response: Ok(page(&[], None)),
        });
        let disabled =
            MastodonChannel::with_transport(config(false, &["7"]), transport.clone()).unwrap();
        assert!(matches!(
            disabled
                .send_text(
                    "mention:7",
                    &SecretBytes::from_text("synthetic"),
                    Some("mention:7:99")
                )
                .await,
            Err(EmoError::NotPermitted)
        ));
        let no_accounts =
            MastodonChannel::with_transport(config(true, &[]), transport.clone()).unwrap();
        assert!(!no_accounts.info().can_send_text);
        let enabled = MastodonChannel::with_transport(config(true, &["7"]), transport).unwrap();
        assert!(matches!(
            enabled
                .send_text(
                    "mention:8",
                    &SecretBytes::from_text("synthetic"),
                    Some("mention:8:99")
                )
                .await,
            Err(EmoError::NotPermitted)
        ));
        assert!(matches!(
            enabled
                .send_text("mention:7", &SecretBytes::from_text("synthetic"), None)
                .await,
            Err(EmoError::InvalidInput(_))
        ));
        assert!(matches!(
            enabled
                .send_text(
                    "mention:7",
                    &SecretBytes::from_text("synthetic"),
                    Some("mention:7:fabricated")
                )
                .await,
            Err(EmoError::NotPermitted)
        ));
        assert!(enabled.enqueue_notification(notification("99")));
        let sent = enabled
            .send_text(
                "mention:7",
                &SecretBytes::from_text("synthetic"),
                Some("mention:7:99"),
            )
            .await
            .unwrap();
        assert_eq!(sent.message_id, "100");
        assert!(matches!(
            enabled
                .send_text(
                    "mention:7",
                    &SecretBytes::from_text("synthetic"),
                    Some("mention:8:99")
                )
                .await,
            Err(EmoError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn observed_reply_is_authorized_before_delivery_wakes_receiver() {
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new([page(&["99"], None)].into()),
        });
        let channel = MastodonChannel::with_transport(config(true, &["7"]), transport).unwrap();
        channel.connect().await.unwrap();
        let inbound = tokio::time::timeout(Duration::from_secs(1), channel.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inbound.envelope.message_id, "mention:7:99");
        let sent = channel
            .send_text(
                "mention:7",
                &SecretBytes::from_text("synthetic"),
                Some(inbound.envelope.message_id.as_str()),
            )
            .await
            .unwrap();
        assert_eq!(sent.message_id, "100");
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn duplicate_notifications_are_suppressed_in_memory() {
        let transport = Arc::new(FakeTransport {
            requests: StdMutex::new(Vec::new()),
            response: Ok(page(&[], None)),
        });
        let channel = MastodonChannel::with_transport(config(false, &[]), transport).unwrap();
        assert!(channel.enqueue_notification(notification("1")));
        assert!(!channel.enqueue_notification(notification("1")));
        let first = channel.next_event().await.unwrap();
        assert_eq!(first.envelope.message_id, "mention:7:1");
        assert_eq!(first.envelope.conversation_id, "mention:7");
        assert!(channel.enqueue_notification(notification("2")));
        let second = channel.next_event().await.unwrap();
        assert_eq!(second.envelope.message_id, "mention:7:2");
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn first_poll_is_a_bounded_snapshot_without_numeric_cursor_assumptions() {
        let transport = Arc::new(FakeTransport {
            requests: StdMutex::new(Vec::new()),
            response: Ok(page(&["opaque-id"], None)),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport.clone(),
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_secs(60),
            stop_receiver,
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(true);
        task.await.unwrap();
        assert_eq!(transport.requests.lock().unwrap().as_slice(), &[None]);
    }

    #[tokio::test]
    async fn later_polls_backfill_with_the_server_link_cursor() {
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new(
                [
                    page(&["opaque-a"], Some("opaque-cursor")),
                    page(&["opaque-b"], Some("opaque-cursor")),
                    page(&["opaque-c"], None),
                ]
                .into(),
            ),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport.clone(),
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_millis(5),
            stop_receiver,
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while transport.requests.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(true);
        task.await.unwrap();
        assert_eq!(
            transport.requests.lock().unwrap().as_slice(),
            &[None, None, Some("opaque-cursor".to_owned())]
        );
    }

    #[tokio::test]
    async fn receive_only_mode_delivers_mentions_outside_the_send_allowlist() {
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new([page(&["receive-only"], None)].into()),
        });
        let (sender, mut receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport,
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_secs(60),
            stop_receiver,
        ));
        let received = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.status_id, "receive-only");
        let _ = stop_sender.send(true);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn non_allowlisted_mentions_do_not_evict_authorized_reply_targets() {
        let mut targets = ReplyTargets::default();
        targets.insert("mention:7:authorized".into());
        for index in 0..REPLY_TARGET_CAPACITY - 1 {
            targets.insert(format!("mention:7:filler-{index}"));
        }
        let reply_targets = Arc::new(Mutex::new(targets));

        let mut notification = notification("receive-only");
        notification.account_id = "8".into();
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new(
                [NotificationPage {
                    notifications: vec![notification],
                    next_max_id: None,
                }]
                .into(),
            ),
        });
        let (sender, mut receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport,
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(BTreeSet::from(["7".to_owned()]), Arc::clone(&reply_targets)),
            Duration::from_secs(60),
            stop_receiver,
        ));

        let received = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.account_id, "8");
        let _ = stop_sender.send(true);
        task.await.unwrap();

        let targets = reply_targets.lock().unwrap();
        assert_eq!(targets.ids.len(), REPLY_TARGET_CAPACITY);
        assert!(targets.contains("mention:7:authorized"));
        assert!(!targets.contains("mention:8:receive-only"));
    }

    #[tokio::test]
    async fn backfill_page_cap_resets_to_the_latest_page() {
        let mut pages = VecDeque::from([page(&[], None)]);
        pages.push_back(generated_page("latest", 40, Some("cursor-0")));
        for index in 0..MAX_BACKFILL_PAGES - 1 {
            pages.push_back(generated_page(
                &format!("page-{index}"),
                40,
                Some(&format!("cursor-{}", index + 1)),
            ));
        }
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new(pages),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport.clone(),
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_millis(1),
            stop_receiver,
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.requests.lock().unwrap().len() < MAX_BACKFILL_PAGES + 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(true);
        task.await.unwrap();
        let requests = transport.requests.lock().unwrap();
        assert!(requests.len() >= MAX_BACKFILL_PAGES + 2);
        assert_eq!(requests[0], None);
        assert_eq!(requests[1], None);
        for index in 0..MAX_BACKFILL_PAGES - 1 {
            assert_eq!(
                requests[index + 2].as_deref(),
                Some(format!("cursor-{index}").as_str())
            );
        }
        assert_eq!(requests[MAX_BACKFILL_PAGES + 1], None);
        assert!(
            requests
                .iter()
                .skip(MAX_BACKFILL_PAGES + 2)
                .all(Option::is_none)
        );
    }

    #[tokio::test]
    async fn backfill_item_cap_resets_even_if_the_page_has_more_items() {
        let transport = Arc::new(SequenceTransport {
            requests: StdMutex::new(Vec::new()),
            pages: StdMutex::new(
                [
                    page(&[], None),
                    generated_page("large", MAX_BACKFILL_ITEMS + 1, Some("old-cursor")),
                    page(&[], None),
                ]
                .into(),
            ),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport.clone(),
            sender,
            connected,
            seen.clone(),
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_millis(1),
            stop_receiver,
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while transport.requests.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let _ = stop_sender.send(true);
        task.await.unwrap();
        let requests = transport.requests.lock().unwrap();
        assert!(requests.len() >= 3);
        assert_eq!(&requests[..3], &[None, None, None]);
        assert!(requests.iter().all(Option::is_none));
        assert_eq!(seen.lock().unwrap().ids.len(), MAX_BACKFILL_ITEMS);
    }

    #[test]
    fn dedupe_and_reply_target_sets_are_bounded() {
        let mut seen = SeenIds::default();
        for index in 0..=SEEN_CAPACITY {
            seen.insert(format!("notification-{index}"));
        }
        assert_eq!(seen.ids.len(), SEEN_CAPACITY);
        assert!(!seen.contains("notification-0"));
        assert!(seen.contains(&format!("notification-{SEEN_CAPACITY}")));
        seen.remove(&format!("notification-{SEEN_CAPACITY}"));
        assert!(!seen.contains(&format!("notification-{SEEN_CAPACITY}")));
        assert_eq!(seen.ids.len(), SEEN_CAPACITY - 1);
        assert_eq!(seen.order.len(), SEEN_CAPACITY - 1);

        let mut targets = ReplyTargets::default();
        for index in 0..=REPLY_TARGET_CAPACITY {
            targets.insert(format!("mention:7:{index}"));
        }
        assert_eq!(targets.ids.len(), REPLY_TARGET_CAPACITY);
        assert!(!targets.contains("mention:7:0"));
        assert!(targets.contains(&format!("mention:7:{REPLY_TARGET_CAPACITY}")));
        targets.remove(&format!("mention:7:{REPLY_TARGET_CAPACITY}"));
        assert!(!targets.contains(&format!("mention:7:{REPLY_TARGET_CAPACITY}")));
        assert_eq!(targets.ids.len(), REPLY_TARGET_CAPACITY - 1);
        assert_eq!(targets.order.len(), REPLY_TARGET_CAPACITY - 1);
    }

    #[test]
    fn request_timeout_too_early_and_rate_limit_statuses_are_retryable() {
        assert!(!is_permanent_error(&TransportError::Http { status: 408 }));
        assert!(!is_permanent_error(&TransportError::Http { status: 425 }));
        assert!(!is_permanent_error(&TransportError::Http { status: 429 }));
        assert!(!is_permanent_error(&TransportError::Http { status: 500 }));
        assert!(!is_permanent_error(&TransportError::Network));
        for status in [300, 400, 401, 403, 404, 422] {
            assert!(is_permanent_error(&TransportError::Http { status }));
        }
    }

    #[tokio::test]
    async fn request_timeout_is_retried_instead_of_pausing() {
        let transport = Arc::new(TimeoutThenEmptyTransport {
            requests: StdMutex::new(Vec::new()),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (stop_sender, stop_receiver) = watch::channel(false);
        let task = tokio::spawn(run_poll_loop(
            transport.clone(),
            sender,
            connected,
            seen,
            ReplyTargetPolicy::new(
                BTreeSet::new(),
                Arc::new(Mutex::new(ReplyTargets::default())),
            ),
            Duration::from_millis(1),
            stop_receiver,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            while transport.requests.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("HTTP 408 must be retried");
        let _ = stop_sender.send(true);
        task.await.unwrap();
        assert!(transport.requests.lock().unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn oversized_responses_pause_instead_of_retrying_forever() {
        let transport = Arc::new(FakeTransport {
            requests: StdMutex::new(Vec::new()),
            response: Err(TransportError::ResponseTooLarge),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (_stop, stop) = watch::channel(false);
        tokio::time::timeout(
            Duration::from_secs(1),
            run_poll_loop(
                transport,
                sender,
                connected.clone(),
                seen,
                ReplyTargetPolicy::new(
                    BTreeSet::new(),
                    Arc::new(Mutex::new(ReplyTargets::default())),
                ),
                Duration::from_millis(1),
                stop,
            ),
        )
        .await
        .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn redirect_responses_pause_instead_of_retrying_forever() {
        let transport = Arc::new(FakeTransport {
            requests: StdMutex::new(Vec::new()),
            response: Err(TransportError::Http { status: 302 }),
        });
        let (sender, _receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let connected = Arc::new(AtomicBool::new(true));
        let seen = Arc::new(Mutex::new(SeenIds::default()));
        let (_stop, stop) = watch::channel(false);
        tokio::time::timeout(
            Duration::from_secs(1),
            run_poll_loop(
                transport,
                sender,
                connected.clone(),
                seen,
                ReplyTargetPolicy::new(
                    BTreeSet::new(),
                    Arc::new(Mutex::new(ReplyTargets::default())),
                ),
                Duration::from_millis(1),
                stop,
            ),
        )
        .await
        .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[test]
    fn retry_delay_is_bounded_and_honores_numeric_retry_after() {
        assert_eq!(
            retry_delay(&TransportError::RateLimited { retry_after: None }, 8),
            MAX_BACKOFF
        );
        assert_eq!(
            retry_delay(
                &TransportError::RateLimited {
                    retry_after: Some(Duration::from_secs(7)),
                },
                0
            ),
            Duration::from_secs(7)
        );
        assert_eq!(
            retry_delay(
                &TransportError::RateLimited {
                    retry_after: Some(Duration::ZERO),
                },
                0
            ),
            Duration::from_millis(1)
        );
        assert_eq!(
            retry_delay(
                &TransportError::RateLimited {
                    retry_after: Some(Duration::from_secs(3_600)),
                },
                0
            ),
            MAX_BACKOFF
        );
        assert_eq!(retry_delay(&TransportError::Network, 0), INITIAL_BACKOFF);
        assert_eq!(retry_delay(&TransportError::Network, 8), MAX_BACKOFF);
    }

    #[test]
    fn strict_reply_and_conversation_references_reject_cross_account_ids() {
        assert_eq!(parse_conversation("mention:7").unwrap(), "7");
        assert_eq!(parse_message_reference("mention:7:99", "7").unwrap(), "99");
        assert!(parse_conversation("7").is_err());
        assert!(parse_message_reference("mention:8:99", "7").is_err());
        assert!(parse_message_reference("mention:7:../99", "7").is_err());
    }
}
