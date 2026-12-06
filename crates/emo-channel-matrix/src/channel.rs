use std::{
    collections::{BTreeSet, VecDeque},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
    now_unix_ms,
};
use rand::RngCore;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::{
    config::{MatrixConfig, SYNC_TIMEOUT, valid_event_id, valid_room_id, valid_user_id_for_sync},
    transport::{
        MAX_EVENTS_PER_SYNC, MAX_RATE_LIMIT_DELAY, MIN_RATE_LIMIT_DELAY, MatrixTransport,
        SyncEvent, TransportError, validate_send_text,
    },
};

pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
pub const SEEN_CAPACITY: usize = 2_048;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_SEND_ATTEMPTS: u32 = 4;

struct SeenIds {
    ids: BTreeSet<String>,
    order: VecDeque<String>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            ids: BTreeSet::new(),
            order: VecDeque::new(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    fn insert(&mut self, id: &str) {
        if self.ids.insert(id.to_owned()) {
            self.order.push_back(id.to_owned());
            while self.order.len() > SEEN_CAPACITY {
                if let Some(expired) = self.order.pop_front() {
                    self.ids.remove(&expired);
                }
            }
        }
    }
}

pub struct MatrixChannel {
    config: MatrixConfig,
    transport: Arc<dyn MatrixTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<InboundMessage>>,
    sender: mpsc::Sender<InboundMessage>,
    connected: Arc<AtomicBool>,
    stopped: AtomicBool,
    seen: Arc<Mutex<SeenIds>>,
    stop: watch::Sender<bool>,
    sync_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MatrixChannel {
    pub fn new(config: MatrixConfig) -> Result<Arc<Self>, EmoError> {
        config.validate()?;
        let transport = Arc::new(crate::transport::HttpTransport::new(
            config.homeserver().clone(),
            config.access_token(),
        )?);
        Self::with_transport(config, transport)
    }

    /// Hermetic test seam. Construction validates locally and performs no I/O.
    pub fn with_transport(
        config: MatrixConfig,
        transport: Arc<dyn MatrixTransport>,
    ) -> Result<Arc<Self>, EmoError> {
        Self::with_transport_and_capacity(config, transport, EVENT_QUEUE_CAPACITY)
    }

    fn with_transport_and_capacity(
        config: MatrixConfig,
        transport: Arc<dyn MatrixTransport>,
        capacity: usize,
    ) -> Result<Arc<Self>, EmoError> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(capacity);
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            stopped: AtomicBool::new(false),
            seen: Arc::new(Mutex::new(SeenIds::new())),
            stop: watch::channel(false).0,
            sync_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &MatrixConfig {
        &self.config
    }

    /// Starts the authenticated outbound sync loop only after the daemon lock is held.
    pub async fn connect(&self) -> EmoResult<()> {
        let mut task = self.sync_task.lock().await;
        if task.is_some() {
            return Ok(());
        }
        let mut startup_stop = self.stop.subscribe();
        if self.stopped.load(Ordering::SeqCst) || *startup_stop.borrow() {
            return Err(EmoError::Unavailable);
        }
        let mut failures = 0_u32;
        let own_user_id = loop {
            let lookup = self.transport.whoami();
            tokio::pin!(lookup);
            let result = tokio::select! {
                biased;
                _ = startup_stop.changed() => return Err(EmoError::Unavailable),
                result = &mut lookup => result,
            };
            match result {
                Ok(user_id) if valid_user_id_for_sync(&user_id) => break user_id,
                Ok(_) => {
                    return Err(EmoError::Channel(
                        "Matrix returned an invalid own-user reference".into(),
                    ));
                }
                Err(error) if is_retryable(&error) && failures < MAX_SEND_ATTEMPTS => {
                    let delay = retry_delay(&error, failures);
                    failures = failures.saturating_add(1);
                    tracing::warn!(error = %error, retry_after_ms = delay.as_millis(), "Matrix identity lookup failed; retrying");
                    tokio::select! {
                        biased;
                        _ = startup_stop.changed() => return Err(EmoError::Unavailable),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                Err(error) => return Err(error.into()),
            }
        };
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let seen = Arc::clone(&self.seen);
        let rooms = self.config.rooms().to_vec();
        let stop = self.stop.subscribe();
        *task = Some(tokio::spawn(async move {
            run_sync_loop(transport, sender, connected, seen, rooms, own_user_id, stop).await;
        }));
        Ok(())
    }
}

#[async_trait]
impl EventSource for MatrixChannel {
    fn id(&self) -> &str {
        "matrix"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        self.receiver.lock().await.recv().await
    }

    async fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let _ = self.stop.send(true);
        if let Some(mut task) = self.sync_task.lock().await.take()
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
impl ChannelSender for MatrixChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if !self.config.can_send(conversation_id) {
            return Err(EmoError::NotPermitted);
        }
        if !valid_room_id(conversation_id) {
            return Err(EmoError::InvalidInput("invalid Matrix room ID".into()));
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Matrix text must be UTF-8".into()))?;
        validate_send_text(text).map_err(|_| {
            EmoError::InvalidInput(
                "Matrix text must be non-empty and within the complete-event size limit".into(),
            )
        })?;
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "Matrix replies are not implemented in this slice".into(),
            ));
        }

        if self.stopped.load(Ordering::SeqCst) || *self.stop.borrow() {
            return Err(EmoError::Unavailable);
        }

        // Matrix transaction IDs make retransmission idempotent. Every retry
        // below deliberately reuses this one ID.
        let transaction_id = transaction_id()?;
        let mut stop = self.stop.subscribe();
        let mut last_error = None;
        for attempt in 0..MAX_SEND_ATTEMPTS {
            let sending = self
                .transport
                .send_text(conversation_id, &transaction_id, text);
            tokio::pin!(sending);
            let result = tokio::select! {
                biased;
                _ = stop.changed() => return Err(EmoError::Unavailable),
                result = &mut sending => result,
            };
            match result {
                Ok(event_id) => {
                    return Ok(SentRef {
                        channel: self.id().into(),
                        conversation_id: conversation_id.into(),
                        message_id: event_id,
                        timestamp: now_unix_ms(),
                        size: text.len(),
                    });
                }
                Err(error) => {
                    let retryable = is_retryable(&error);
                    last_error = Some(error);
                    if !retryable || attempt + 1 == MAX_SEND_ATTEMPTS {
                        break;
                    }
                    let delay = retry_delay(last_error.as_ref().expect("error set"), attempt);
                    tokio::select! {
                        biased;
                        _ = stop.changed() => return Err(EmoError::Unavailable),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
        Err(EmoError::Channel(
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "Matrix send failed".into()),
        ))
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel(
            "Matrix file sends are not implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Matrix attachment downloads are not implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for MatrixChannel {
    async fn connect(&self) -> EmoResult<()> {
        MatrixChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Matrix".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: self.config.send_enabled(),
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

async fn run_sync_loop(
    transport: Arc<dyn MatrixTransport>,
    sender: mpsc::Sender<InboundMessage>,
    connected: Arc<AtomicBool>,
    seen: Arc<Mutex<SeenIds>>,
    rooms: Vec<String>,
    own_user_id: String,
    mut stop: watch::Receiver<bool>,
) {
    // The cursor and dedupe set are intentionally memory-only. After a process
    // restart the first sync has no `since`, so delivery is at-least-once and
    // may replay events; IDs are suppressed only for this process lifetime.
    let mut since: Option<Zeroizing<String>> = None;
    let mut failures = 0_u32;
    let mut stalled_polls = 0_u32;
    loop {
        if *stop.borrow() {
            break;
        }
        let result = {
            let polling = transport.sync(
                since.as_deref().map(String::as_str),
                SYNC_TIMEOUT,
                rooms.as_slice(),
            );
            tokio::pin!(polling);
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                result = &mut polling => result,
            }
        };
        match result {
            Ok(batch) => {
                if batch.limited {
                    connected.store(false, Ordering::SeqCst);
                    tracing::error!(
                        "Matrix returned a limited timeline; stopping because backfill is not implemented"
                    );
                    break;
                }
                if since.as_deref().map(String::as_str) == Some(batch.next_batch.as_str()) {
                    // A conforming long poll can repeat the cursor when no events
                    // changed. Back off if a server returns that response early.
                    let delay = retry_delay(&TransportError::Network, stalled_polls);
                    stalled_polls = stalled_polls.saturating_add(1);
                    tracing::warn!(
                        retry_after_ms = delay.as_millis(),
                        "Matrix sync cursor did not advance; backing off"
                    );
                    tokio::select! {
                        biased;
                        _ = stop.changed() => break,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
                stalled_polls = 0;
                if batch.events.len() > MAX_EVENTS_PER_SYNC {
                    connected.store(false, Ordering::SeqCst);
                    tracing::error!("Matrix sync event budget exceeded; stopping the sync loop");
                    break;
                }

                let mut queued_all = true;
                for event in batch.events {
                    if !rooms.iter().any(|room| room == &event.room_id)
                        || event.sender == own_user_id
                    {
                        continue;
                    }
                    let event_id = event.event_id.clone();
                    if seen.lock().is_ok_and(|seen| seen.contains(&event_id)) {
                        continue;
                    }
                    let Some(inbound) = event_to_inbound(event) else {
                        if !mark_seen(&seen, &event_id) {
                            queued_all = false;
                            connected.store(false, Ordering::SeqCst);
                            break;
                        }
                        continue;
                    };
                    // Wait for bounded queue capacity instead of dropping an
                    // event or advancing past it. Shutdown leaves the cursor
                    // unchanged so a restart can replay from the last batch.
                    let permit = tokio::select! {
                        biased;
                        _ = stop.changed() => {
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        permit = sender.reserve() => permit,
                    };
                    let Ok(permit) = permit else {
                        queued_all = false;
                        connected.store(false, Ordering::SeqCst);
                        break;
                    };
                    permit.send(inbound);
                    if !mark_seen(&seen, &event_id) {
                        queued_all = false;
                        connected.store(false, Ordering::SeqCst);
                        break;
                    }
                }
                if !queued_all {
                    break;
                }

                // Advance only after every accepted event was queued.
                since = Some(batch.next_batch);
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                // A homeserver may return an empty page immediately. Yield
                // between successful polls so such responses cannot starve
                // shutdown, timers, or event consumers.
                tokio::task::yield_now().await;
            }
            Err(error) => {
                connected.store(false, Ordering::SeqCst);
                if !is_retryable(&error) {
                    tracing::error!(error = %error, "Matrix sync stopped after a non-retryable error");
                    break;
                }
                let delay = retry_delay(&error, failures);
                failures = failures.saturating_add(1);
                tracing::warn!(error = %error, retry_after_ms = delay.as_millis(), "Matrix sync failed; retrying");
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
    connected.store(false, Ordering::SeqCst);
}

fn mark_seen(seen: &Arc<Mutex<SeenIds>>, event_id: &str) -> bool {
    match seen.lock() {
        Ok(mut seen) => {
            seen.insert(event_id);
            true
        }
        Err(_) => false,
    }
}

fn event_to_inbound(event: SyncEvent) -> Option<InboundMessage> {
    if event
        .unsigned
        .as_ref()
        .and_then(|value| value.get("redacted_because"))
        .is_some()
    {
        return None;
    }
    let text = event.text()?;
    if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let body = SecretBytes::from_text(text);
    let reply_to = event
        .content
        .get("m.relates_to")
        .and_then(|value| value.get("m.in_reply_to"))
        .and_then(|value| value.get("event_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| valid_event_id(id))
        .map(str::to_owned);
    let mentions = event
        .content
        .get("m.mentions")
        .and_then(|value| value.get("user_ids"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .filter(|id| valid_user_id_for_sync(id))
        .take(128)
        .map(str::to_owned)
        .collect();
    let mut envelope = Envelope::new(
        "matrix",
        &event.room_id,
        &event.event_id,
        &event.sender,
        MessageKind::Text,
        body.len(),
        reply_to,
        mentions,
    );
    envelope.timestamp = event.origin_server_ts.min(i64::MAX as u64) as i64;
    let inbound = InboundMessage {
        envelope,
        body,
        attachments: Vec::new(),
    };
    inbound.validate().ok()?;
    Some(inbound)
}

fn is_retryable(error: &TransportError) -> bool {
    matches!(
        error,
        TransportError::Network
            | TransportError::RateLimited { .. }
            | TransportError::Http { status: 500..=599 }
    )
}

fn retry_delay(error: &TransportError, failures: u32) -> Duration {
    match error {
        TransportError::RateLimited { retry_after } => (*retry_after)
            .max(MIN_RATE_LIMIT_DELAY)
            .min(MAX_RATE_LIMIT_DELAY),
        _ => {
            let multiplier = 1_u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX);
            INITIAL_BACKOFF
                .saturating_mul(multiplier)
                .min(MAX_BACKOFF)
                .max(Duration::from_millis(1))
        }
    }
}

fn transaction_id() -> EmoResult<String> {
    let mut bytes = [0_u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{
        MAX_SEND_CONTENT_BYTES, SyncBatch, parse_json_response, retry_after_from_header,
    };
    use serde_json::json;
    use tokio::time::Instant;
    use zeroize::Zeroizing;

    struct FakeTransport {
        whoami: String,
        batches: Mutex<VecDeque<SyncBatch>>,
        sync_failures: Mutex<VecDeque<TransportError>>,
        sync_requests: Mutex<Vec<Option<String>>>,
        sync_request_times: Mutex<Vec<Instant>>,
        sends: Mutex<Vec<(String, String, String)>>,
        send_attempts: Mutex<Vec<(String, String)>>,
        send_failures: Mutex<VecDeque<TransportError>>,
        whoami_failures: Mutex<VecDeque<TransportError>>,
    }

    impl FakeTransport {
        fn new(whoami: &str, batches: Vec<SyncBatch>) -> Self {
            Self {
                whoami: whoami.into(),
                batches: Mutex::new(batches.into()),
                sync_failures: Mutex::new(VecDeque::new()),
                sync_requests: Mutex::new(Vec::new()),
                sync_request_times: Mutex::new(Vec::new()),
                sends: Mutex::new(Vec::new()),
                send_attempts: Mutex::new(Vec::new()),
                send_failures: Mutex::new(VecDeque::new()),
                whoami_failures: Mutex::new(VecDeque::new()),
            }
        }
    }

    #[async_trait]
    impl MatrixTransport for FakeTransport {
        async fn whoami(&self) -> Result<String, TransportError> {
            if let Some(error) = self.whoami_failures.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(self.whoami.clone())
        }

        async fn sync(
            &self,
            since: Option<&str>,
            timeout: Duration,
            rooms: &[String],
        ) -> Result<SyncBatch, TransportError> {
            assert_eq!(timeout, SYNC_TIMEOUT);
            assert_eq!(rooms, ["!room:example.org"]);
            self.sync_requests
                .lock()
                .unwrap()
                .push(since.map(str::to_owned));
            self.sync_request_times.lock().unwrap().push(Instant::now());
            if let Some(error) = self.sync_failures.lock().unwrap().pop_front() {
                return Err(error);
            }
            let call = self.sync_requests.lock().unwrap().len();
            Ok(self
                .batches
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(SyncBatch {
                    next_batch: Zeroizing::new(format!("cursor-{call}")),
                    events: Vec::new(),
                    limited: false,
                }))
        }

        async fn send_text(
            &self,
            room_id: &str,
            transaction_id: &str,
            text: &str,
        ) -> Result<String, TransportError> {
            self.send_attempts
                .lock()
                .unwrap()
                .push((room_id.into(), transaction_id.into()));
            if let Some(error) = self.send_failures.lock().unwrap().pop_front() {
                return Err(error);
            }
            self.sends
                .lock()
                .unwrap()
                .push((room_id.into(), transaction_id.into(), text.into()));
            Ok("$sent:example.org".into())
        }
    }

    fn config(send: bool) -> MatrixConfig {
        MatrixConfig::new(
            "token",
            "https://matrix.example.org",
            vec!["!room:example.org".into()],
            send,
            if send {
                vec!["!room:example.org".into()]
            } else {
                vec![]
            },
        )
        .unwrap()
    }

    fn event(id: &str, room: &str, sender: &str, body: &str) -> SyncEvent {
        SyncEvent {
            event_id: id.into(),
            room_id: room.into(),
            sender: sender.into(),
            origin_server_ts: 1_700_000_000_000,
            content: json!({"msgtype":"m.text","body":body}),
            unsigned: None,
        }
    }

    fn batch(cursor: &str, events: Vec<SyncEvent>) -> SyncBatch {
        SyncBatch {
            next_batch: Zeroizing::new(cursor.into()),
            events,
            limited: false,
        }
    }

    fn canary(label: &str) -> String {
        format!("synthetic-{label}-{}-{}", std::process::id(), 0x5EED)
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition was not reached");
    }

    async fn yield_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..100 {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("condition was not reached without advancing the clock");
    }

    #[test]
    fn rate_limit_retry_delay_is_clamped_to_positive_bounds() {
        assert_eq!(
            retry_delay(
                &TransportError::RateLimited {
                    retry_after: Duration::ZERO
                },
                0
            ),
            MIN_RATE_LIMIT_DELAY
        );
        assert_eq!(
            retry_delay(
                &TransportError::RateLimited {
                    retry_after: MAX_RATE_LIMIT_DELAY + Duration::from_secs(1)
                },
                0
            ),
            MAX_RATE_LIMIT_DELAY
        );
    }

    #[tokio::test]
    async fn connect_excludes_own_events_duplicates_and_redactions() {
        let own = canary("own");
        let incoming = canary("incoming");
        let redacted = canary("redacted");
        let mut redacted_event = event(
            "$redacted:example.org",
            "!room:example.org",
            "@user:example.org",
            &redacted,
        );
        redacted_event.unsigned = Some(json!({"redacted_because":{"type":"m.room.redaction"}}));
        let transport = Arc::new(FakeTransport::new(
            "@bot:example.org",
            vec![batch(
                "cursor-1",
                vec![
                    event(
                        "$own:example.org",
                        "!room:example.org",
                        "@bot:example.org",
                        &own,
                    ),
                    event(
                        "$one:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &incoming,
                    ),
                    event(
                        "$one:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &incoming,
                    ),
                    redacted_event,
                ],
            )],
        ));
        let channel = MatrixChannel::with_transport(config(false), transport).unwrap();
        channel.connect().await.unwrap();
        let inbound = channel.next_event().await.unwrap();
        assert_eq!(inbound.body.as_bytes(), incoming.as_bytes());
        assert!(!format!("{:?}", inbound.envelope).contains(&incoming));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), channel.next_event())
                .await
                .is_err()
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn room_allowlist_and_cursor_advance_are_enforced() {
        let accepted = canary("accepted");
        let ignored = canary("ignored");
        let transport = Arc::new(FakeTransport::new(
            "@bot:example.org",
            vec![
                batch(
                    "cursor-1",
                    vec![
                        event(
                            "$accepted:example.org",
                            "!room:example.org",
                            "@user:example.org",
                            &accepted,
                        ),
                        event(
                            "$ignored:example.org",
                            "!other:example.org",
                            "@user:example.org",
                            &ignored,
                        ),
                    ],
                ),
                batch("cursor-2", Vec::new()),
            ],
        ));
        let channel = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        let inbound = channel.next_event().await.unwrap();
        assert_eq!(inbound.envelope.conversation_id, "!room:example.org");
        wait_for(|| transport.sync_requests.lock().unwrap().len() >= 3).await;
        {
            let requests = transport.sync_requests.lock().unwrap();
            assert_eq!(requests[0], None);
            assert_eq!(requests[1].as_deref(), Some("cursor-1"));
            assert_eq!(requests[2].as_deref(), Some("cursor-2"));
        }
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn cursor_does_not_advance_while_the_event_queue_is_full() {
        let first = canary("first");
        let second = canary("second");
        let transport = Arc::new(FakeTransport::new(
            "@bot:example.org",
            vec![batch(
                "cursor-1",
                vec![
                    event(
                        "$first:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &first,
                    ),
                    event(
                        "$second:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &second,
                    ),
                ],
            )],
        ));
        let channel =
            MatrixChannel::with_transport_and_capacity(config(false), transport.clone(), 1)
                .unwrap();
        channel.connect().await.unwrap();
        wait_for(|| channel.sender.capacity() == 0).await;
        assert_eq!(transport.sync_requests.lock().unwrap().len(), 1);
        assert_eq!(
            channel.next_event().await.unwrap().body.as_bytes(),
            first.as_bytes()
        );
        assert_eq!(
            channel.next_event().await.unwrap().body.as_bytes(),
            second.as_bytes()
        );
        wait_for(|| transport.sync_requests.lock().unwrap().len() >= 2).await;
        assert_eq!(
            transport.sync_requests.lock().unwrap()[1].as_deref(),
            Some("cursor-1")
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn repeated_sync_cursor_backs_off_instead_of_stopping() {
        let transport = Arc::new(FakeTransport::new(
            "@bot:example.org",
            vec![
                batch("cursor-1", Vec::new()),
                batch("cursor-1", Vec::new()),
                batch("cursor-2", Vec::new()),
            ],
        ));
        let channel = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        wait_for(|| transport.sync_requests.lock().unwrap().len() >= 3).await;
        {
            let requests = transport.sync_requests.lock().unwrap();
            assert_eq!(requests[1].as_deref(), Some("cursor-1"));
            assert_eq!(requests[2].as_deref(), Some("cursor-1"));
        }
        assert!(channel.info().connected);
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn zero_rate_limit_delay_does_not_cause_sync_request_storm() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        for error in [
            TransportError::RateLimited {
                retry_after: Duration::ZERO,
            },
            TransportError::RateLimited {
                retry_after: Duration::ZERO,
            },
            TransportError::Malformed,
        ] {
            transport.sync_failures.lock().unwrap().push_back(error);
        }
        let channel = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        wait_for(|| transport.sync_request_times.lock().unwrap().len() == 3).await;
        {
            let task = channel.sync_task.lock().await;
            wait_for(|| task.as_ref().is_some_and(|task| task.is_finished())).await;
        }
        {
            let request_times = transport.sync_request_times.lock().unwrap();
            assert_eq!(request_times.len(), 3);
            assert!(
                request_times[1].duration_since(request_times[0]) >= MIN_RATE_LIMIT_DELAY,
                "first zero-delay rate-limit retry formed a request storm"
            );
            assert!(
                request_times[2].duration_since(request_times[1]) >= MIN_RATE_LIMIT_DELAY,
                "second zero-delay rate-limit retry formed a request storm"
            );
        }
        channel.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn parsed_malformed_or_absent_rate_limit_metadata_cannot_cause_a_request_storm() {
        for (header, body) in [
            (Some("not-a-number"), br#"{}"# as &[u8]),
            (None, br#"{"retry_after_ms":"not-a-number"}"# as &[u8]),
            (None, br#"{}"# as &[u8]),
        ] {
            let error =
                parse_json_response(429, retry_after_from_header(header), body).unwrap_err();
            let TransportError::RateLimited {
                retry_after: expected_delay,
            } = error
            else {
                panic!("429 response did not produce a rate-limit error");
            };
            assert!(expected_delay >= MIN_RATE_LIMIT_DELAY);

            let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
            transport
                .sync_failures
                .lock()
                .unwrap()
                .push_back(error.clone());
            transport.sync_failures.lock().unwrap().push_back(error);
            transport
                .sync_failures
                .lock()
                .unwrap()
                .push_back(TransportError::Malformed);
            let channel = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
            channel.connect().await.unwrap();

            yield_until(|| transport.sync_request_times.lock().unwrap().len() == 1).await;
            tokio::task::yield_now().await;
            tokio::time::advance(expected_delay - Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            assert_eq!(transport.sync_request_times.lock().unwrap().len(), 1);

            tokio::time::advance(Duration::from_millis(1)).await;
            yield_until(|| transport.sync_request_times.lock().unwrap().len() == 2).await;
            tokio::task::yield_now().await;
            tokio::time::advance(expected_delay - Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
            assert_eq!(transport.sync_request_times.lock().unwrap().len(), 2);

            tokio::time::advance(Duration::from_millis(1)).await;
            yield_until(|| transport.sync_request_times.lock().unwrap().len() == 3).await;
            {
                let request_times = transport.sync_request_times.lock().unwrap();
                assert_eq!(request_times.len(), 3);
                assert_eq!(
                    request_times[1].duration_since(request_times[0]),
                    expected_delay
                );
                assert_eq!(
                    request_times[2].duration_since(request_times[1]),
                    expected_delay
                );
            }
            channel.shutdown().await;
        }
    }

    #[tokio::test]
    async fn limited_timeline_stops_without_advancing_or_delivering_events() {
        let incoming = canary("limited");
        let mut limited = batch(
            "cursor-1",
            vec![event(
                "$limited:example.org",
                "!room:example.org",
                "@user:example.org",
                &incoming,
            )],
        );
        limited.limited = true;
        let transport = Arc::new(FakeTransport::new("@bot:example.org", vec![limited]));
        let channel = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        wait_for(|| transport.sync_requests.lock().unwrap().len() == 1).await;
        {
            let task = channel.sync_task.lock().await;
            wait_for(|| task.as_ref().is_some_and(|task| task.is_finished())).await;
        }
        assert!(!channel.info().connected);
        assert_eq!(transport.sync_requests.lock().unwrap().len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), channel.next_event())
                .await
                .is_err()
        );
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn transient_whoami_failure_is_retried() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        transport
            .whoami_failures
            .lock()
            .unwrap()
            .push_back(TransportError::Network);
        let channel = MatrixChannel::with_transport(config(false), transport).unwrap();
        tokio::time::timeout(Duration::from_secs(2), channel.connect())
            .await
            .unwrap()
            .unwrap();
        channel.shutdown().await;
    }

    #[tokio::test]
    async fn connect_after_shutdown_fails_before_identity_lookup() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        let channel = MatrixChannel::with_transport(config(false), transport).unwrap();
        channel.shutdown().await;
        assert!(matches!(
            channel.connect().await,
            Err(EmoError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn send_requires_explicit_authorization_and_reuses_transaction_ids() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        transport
            .send_failures
            .lock()
            .unwrap()
            .push_back(TransportError::RateLimited {
                retry_after: Duration::from_millis(1),
            });
        let denied = MatrixChannel::with_transport(config(false), transport.clone()).unwrap();
        let text = SecretBytes::from_text(canary("denied"));
        assert!(
            denied
                .send_text("!room:example.org", &text, None)
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
        assert!(transport.send_attempts.lock().unwrap().is_empty());

        let allowed = MatrixChannel::with_transport(config(true), transport.clone()).unwrap();
        let text = SecretBytes::from_text(canary("allowed"));
        allowed
            .send_text("!room:example.org", &text, None)
            .await
            .unwrap();
        let sends = transport.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].0, "!room:example.org");
        assert!(!sends[0].1.is_empty());
        assert_eq!(sends[0].2.as_bytes(), text.as_bytes());
        assert!(allowed.info().can_send_text);
        let attempts = transport.send_attempts.lock().unwrap();
        assert_eq!(attempts.len(), 2, "rate-limited retry was not exercised");
        assert_eq!(
            attempts[0].1, attempts[1].1,
            "transaction ID changed on retry"
        );
    }

    #[tokio::test]
    async fn send_size_limit_is_enforced_before_transport() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        let channel = MatrixChannel::with_transport(config(true), transport.clone()).unwrap();
        let empty_content = json!({"msgtype":"m.text","body":""});
        let content_overhead = serde_json::to_vec(&empty_content).unwrap().len();
        let exact_text_len = MAX_SEND_CONTENT_BYTES - content_overhead;
        let exact = SecretBytes::from_text("x".repeat(exact_text_len));
        channel
            .send_text("!room:example.org", &exact, None)
            .await
            .unwrap();
        assert_eq!(transport.send_attempts.lock().unwrap().len(), 1);

        let too_large = SecretBytes::from_text("x".repeat(exact_text_len + 1));
        assert!(matches!(
            channel
                .send_text("!room:example.org", &too_large, None)
                .await,
            Err(EmoError::InvalidInput(_))
        ));
        assert_eq!(
            transport.send_attempts.lock().unwrap().len(),
            1,
            "oversized send reached the transport"
        );
    }

    #[tokio::test]
    async fn send_after_shutdown_fails_before_transport() {
        let transport = Arc::new(FakeTransport::new("@bot:example.org", Vec::new()));
        let channel = MatrixChannel::with_transport(config(true), transport.clone()).unwrap();
        channel.shutdown().await;
        let result = channel
            .send_text(
                "!room:example.org",
                &SecretBytes::from_text(canary("after-shutdown")),
                None,
            )
            .await;
        assert!(matches!(result, Err(EmoError::Unavailable)));
        assert!(transport.send_attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn empty_and_oversized_inbound_text_is_dropped() {
        let incoming = canary("accepted");
        let transport = Arc::new(FakeTransport::new(
            "@bot:example.org",
            vec![batch(
                "cursor-1",
                vec![
                    event(
                        "$empty:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        "",
                    ),
                    event(
                        "$large:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &"x".repeat(DEFAULT_MAX_MESSAGE_BYTES + 1),
                    ),
                    event(
                        "$accepted:example.org",
                        "!room:example.org",
                        "@user:example.org",
                        &incoming,
                    ),
                ],
            )],
        ));
        let channel = MatrixChannel::with_transport(config(false), transport).unwrap();
        channel.connect().await.unwrap();
        let inbound = channel.next_event().await.unwrap();
        assert_eq!(inbound.envelope.message_id, "$accepted:example.org");
        assert_eq!(inbound.body.as_bytes(), incoming.as_bytes());
        channel.shutdown().await;
    }

    #[test]
    fn seen_ids_are_bounded() {
        let mut seen = SeenIds::new();
        for index in 0..=SEEN_CAPACITY {
            seen.insert(&format!("$event:{index}"));
        }
        assert_eq!(seen.ids.len(), SEEN_CAPACITY);
        assert!(!seen.contains("$event:0"));
    }
}
