use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
    now_unix_ms,
};
use tokio::sync::{mpsc, watch};

use crate::auth::ServiceAccountTokens;
use crate::config::{GoogleChatConfig, normalize_space};
use crate::time::{format_rfc3339_nanos, parse_rfc3339_millis, parse_rfc3339_nanos};
use crate::transport::{
    ChatMessage, GoogleChatTransport, HttpTransport, MAX_TEXT_BYTES, TransportError,
};

pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
pub const SEEN_CAPACITY: usize = 2_048;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_PAGES_PER_POLL: usize = 2;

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

    fn insert(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.to_owned()) {
            return true;
        }
        self.order.push_back(id.to_owned());
        while self.order.len() > SEEN_CAPACITY {
            if let Some(expired) = self.order.pop_front() {
                self.ids.remove(&expired);
            }
        }
        false
    }
}

pub struct GoogleChatChannel {
    config: GoogleChatConfig,
    transport: Arc<dyn GoogleChatTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<ChatMessage>>,
    sender: mpsc::Sender<ChatMessage>,
    connected: Arc<AtomicBool>,
    seen: Arc<Mutex<SeenIds>>,
    stop: watch::Sender<bool>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl GoogleChatChannel {
    pub fn new(config: GoogleChatConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let tokens = Arc::new(ServiceAccountTokens::from_file(config.key_file())?);
        let transport = Arc::new(HttpTransport::new(tokens)?);
        Self::with_transport(config, transport)
    }

    /// Test seam: construction does not contact Google or require credentials.
    pub fn with_transport(
        config: GoogleChatConfig,
        transport: Arc<dyn GoogleChatTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            seen: Arc::new(Mutex::new(SeenIds::new())),
            stop: watch::channel(false).0,
            poll_task: tokio::sync::Mutex::new(None),
        }))
    }

    /// Starts bounded outbound polling after the daemon holds its home lock.
    pub async fn connect(&self) -> EmoResult<()> {
        let mut task = self.poll_task.lock().await;
        if task.is_some() || self.config.spaces().is_empty() {
            return Ok(());
        }
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let spaces = self.config.spaces().to_vec();
        let interval = self.config.poll_interval();
        let stop = self.stop.subscribe();
        *task = Some(tokio::spawn(async move {
            run_poll_loop(transport, sender, connected, spaces, interval, stop).await;
        }));
        Ok(())
    }

    #[doc(hidden)]
    pub fn enqueue_message(&self, message: ChatMessage) -> bool {
        self.sender.try_send(message).is_ok()
    }
}

#[async_trait]
impl EventSource for GoogleChatChannel {
    fn id(&self) -> &str {
        "googlechat"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let message = receiver.recv().await?;
            if message.sender_is_bot {
                continue;
            }
            let Some(text) = message.text.as_deref() else {
                continue;
            };
            if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
                continue;
            }
            if !valid_message_reference(&message.name, &message.space) {
                continue;
            }
            if self.seen.lock().unwrap().insert(&message.name) {
                continue;
            }
            let body = SecretBytes::from_text(text);
            let reply_to = message
                .thread_name
                .as_deref()
                .filter(|thread| valid_thread_reference(thread, &message.space))
                .map(str::to_owned);
            let timestamp = message
                .create_time
                .as_deref()
                .and_then(parse_rfc3339_millis)
                .unwrap_or_else(now_unix_ms);
            let mut envelope = Envelope::new(
                self.id(),
                &message.space,
                &message.name,
                &message.sender_id,
                MessageKind::Text,
                body.len(),
                reply_to,
                message.mentions,
            );
            envelope.timestamp = timestamp;
            let inbound = InboundMessage {
                envelope,
                body,
                attachments: Vec::new(),
            };
            if inbound.validate().is_ok() {
                return Some(inbound);
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        if let Some(mut task) = self.poll_task.lock().await.take()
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
impl ChannelSender for GoogleChatChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let space = normalize_space(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Google Chat text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(EmoError::InvalidInput(format!(
                "Google Chat text must contain 1..={MAX_TEXT_BYTES} UTF-8 bytes"
            )));
        }
        let thread = reply_to
            .map(|reference| {
                if valid_thread_reference(reference, &space) {
                    Ok(reference)
                } else {
                    Err(EmoError::InvalidInput(
                        "Google Chat reply reference must be a thread in the destination space"
                            .into(),
                    ))
                }
            })
            .transpose()?;
        let message_id = self.transport.create_message(&space, text, thread).await?;
        if !valid_message_reference(&message_id, &space) {
            return Err(EmoError::Channel(
                "Google Chat returned an invalid message reference".into(),
            ));
        }
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: space,
            message_id,
            timestamp: now_unix_ms(),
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
            "Google Chat file sends are not implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Google Chat attachment downloads are not implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for GoogleChatChannel {
    async fn connect(&self) -> EmoResult<()> {
        GoogleChatChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Google Chat".into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: true,
            can_send_file: false,
            can_download: false,
        }
    }
}

async fn run_poll_loop(
    transport: Arc<dyn GoogleChatTransport>,
    sender: mpsc::Sender<ChatMessage>,
    connected: Arc<AtomicBool>,
    spaces: Vec<String>,
    interval: Duration,
    mut stop: watch::Receiver<bool>,
) {
    let initial_cursor = now_unix_ms().saturating_mul(1_000_000);
    let mut cursors: Vec<_> = spaces
        .into_iter()
        .map(|space| (space, PollCursor::new(initial_cursor)))
        .collect();
    loop {
        let mut delay = interval;
        let mut healthy = true;
        for (space, cursor) in &mut cursors {
            if cursor.retry_at > tokio::time::Instant::now() {
                healthy = false;
                continue;
            }
            let result = tokio::select! {
                biased;
                _ = stop.changed() => {
                    connected.store(false, Ordering::SeqCst);
                    return;
                }
                result = poll_space(transport.as_ref(), &sender, space, cursor) => result,
            };
            match result {
                Ok(()) => cursor.failures = 0,
                Err(error) => {
                    healthy = false;
                    let retry = retry_delay(&error, cursor.failures);
                    cursor.failures = cursor.failures.saturating_add(1);
                    cursor.retry_at = tokio::time::Instant::now() + retry;
                    delay = delay.min(retry);
                    tracing::warn!(error = %error, retry_after_ms = retry.as_millis(), "Google Chat polling failed; retrying");
                    if matches!(error, TransportError::RateLimited { .. }) {
                        delay = retry;
                        break;
                    }
                }
            }
        }
        connected.store(healthy, Ordering::SeqCst);
        tokio::select! { _ = stop.changed() => break, _ = tokio::time::sleep(delay) => {} }
    }
    connected.store(false, Ordering::SeqCst);
}

struct PollCursor {
    after: i64,
    newest: i64,
    page_token: Option<String>,
    failures: u32,
    retry_at: tokio::time::Instant,
}

impl PollCursor {
    fn new(now: i64) -> Self {
        Self {
            after: now,
            newest: now,
            page_token: None,
            failures: 0,
            retry_at: tokio::time::Instant::now(),
        }
    }
}

async fn poll_space(
    transport: &dyn GoogleChatTransport,
    sender: &mpsc::Sender<ChatMessage>,
    space: &str,
    cursor: &mut PollCursor,
) -> Result<(), TransportError> {
    // Keep the filter unchanged while a Google page token is in use. Resume
    // at that token on the next poll if the per-space page budget runs out.
    let after = format_rfc3339_nanos(cursor.after);
    for _ in 0..MAX_PAGES_PER_POLL {
        let page = transport
            .list_messages(space, &after, cursor.page_token.as_deref())
            .await?;
        if page.next_page_token.is_some() && page.next_page_token == cursor.page_token {
            return Err(TransportError::Malformed);
        }
        for message in page.messages {
            let Some(timestamp) = message.create_time.as_deref().and_then(parse_rfc3339_nanos)
            else {
                continue;
            };
            cursor.newest = cursor.newest.max(timestamp);
            if !message.sender_is_bot && timestamp >= cursor.after && message.text.is_some() {
                sender
                    .send(message)
                    .await
                    .map_err(|_| TransportError::Network)?;
            }
        }
        cursor.page_token = page.next_page_token;
        if cursor.page_token.is_none() {
            cursor.after = cursor.newest;
            break;
        }
    }
    Ok(())
}

fn retry_delay(error: &TransportError, failures: u32) -> Duration {
    match error {
        TransportError::RateLimited { retry_after } => (*retry_after).min(MAX_BACKOFF),
        _ => INITIAL_BACKOFF
            .saturating_mul(1_u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX))
            .min(MAX_BACKOFF),
    }
}

fn valid_message_reference(name: &str, space: &str) -> bool {
    name.strip_prefix(&format!("{space}/messages/"))
        .is_some_and(valid_resource_id)
}

fn valid_thread_reference(name: &str, space: &str) -> bool {
    name.strip_prefix(&format!("{space}/threads/"))
        .is_some_and(valid_resource_id)
}

fn valid_resource_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.len() <= 512
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_POLL_INTERVAL_MS;
    use crate::transport::MessagePage;

    type SentMessage = (String, String, Option<String>);

    struct FakeTransport {
        pages: Mutex<VecDeque<MessagePage>>,
        requests: Mutex<Vec<(String, Option<String>)>>,
        sent: Mutex<Vec<SentMessage>>,
    }
    #[async_trait]
    impl GoogleChatTransport for FakeTransport {
        async fn list_messages(
            &self,
            _space: &str,
            after: &str,
            page_token: Option<&str>,
        ) -> Result<MessagePage, TransportError> {
            self.requests
                .lock()
                .unwrap()
                .push((after.to_owned(), page_token.map(str::to_owned)));
            Ok(self
                .pages
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(MessagePage {
                    messages: Vec::new(),
                    next_page_token: None,
                }))
        }
        async fn create_message(
            &self,
            space: &str,
            text: &str,
            thread_name: Option<&str>,
        ) -> Result<String, TransportError> {
            self.sent.lock().unwrap().push((
                space.to_owned(),
                text.to_owned(),
                thread_name.map(str::to_owned),
            ));
            Ok(format!("{space}/messages/sent1"))
        }
    }
    fn config() -> GoogleChatConfig {
        GoogleChatConfig::new(
            "unused.json",
            vec!["spaces/AAA".into()],
            DEFAULT_POLL_INTERVAL_MS,
        )
    }
    fn fake(messages: Vec<ChatMessage>) -> Arc<FakeTransport> {
        Arc::new(FakeTransport {
            pages: Mutex::new(VecDeque::from([MessagePage {
                messages,
                next_page_token: None,
            }])),
            requests: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        })
    }
    fn message(name: &str, text: &str, is_bot: bool) -> ChatMessage {
        ChatMessage {
            name: name.into(),
            space: "spaces/AAA".into(),
            sender_id: "users/person".into(),
            sender_is_bot: is_bot,
            text: Some(text.into()),
            create_time: Some("2026-01-01T00:00:00Z".into()),
            thread_name: Some("spaces/AAA/threads/thread1".into()),
            mentions: vec![],
        }
    }

    #[tokio::test]
    async fn resumes_paginated_poll_before_advancing_timestamp_filter() {
        let transport = fake(vec![]);
        let mut bot = message("spaces/AAA/messages/bot", "synthetic bot output", true);
        bot.create_time = Some("2026-01-01T00:00:00.000000001Z".into());
        let timestamp = parse_rfc3339_nanos(bot.create_time.as_deref().unwrap()).unwrap();
        *transport.pages.lock().unwrap() = VecDeque::from([
            MessagePage {
                messages: vec![],
                next_page_token: Some("first".into()),
            },
            MessagePage {
                messages: vec![],
                next_page_token: Some("second".into()),
            },
            MessagePage {
                messages: vec![bot],
                next_page_token: None,
            },
        ]);
        let (sender, mut receiver) = mpsc::channel(1);
        let mut cursor = PollCursor::new(timestamp - 1_000);
        let original_filter = format_rfc3339_nanos(cursor.after);
        poll_space(transport.as_ref(), &sender, "spaces/AAA", &mut cursor)
            .await
            .unwrap();
        assert_eq!(cursor.page_token.as_deref(), Some("second"));
        poll_space(transport.as_ref(), &sender, "spaces/AAA", &mut cursor)
            .await
            .unwrap();
        assert_eq!(cursor.after, timestamp);
        assert_eq!(cursor.page_token, None);
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            *transport.requests.lock().unwrap(),
            [
                (original_filter.clone(), None),
                (original_filter.clone(), Some("first".into())),
                (original_filter, Some("second".into())),
            ]
        );
    }

    #[tokio::test]
    async fn receives_text_without_debug_or_envelope_body_leaks() {
        let transport = fake(vec![]);
        let channel = GoogleChatChannel::with_transport(config(), transport).unwrap();
        assert!(channel.enqueue_message(message(
            "spaces/AAA/messages/m1",
            "private content",
            false
        )));
        let inbound = channel.next_event().await.unwrap();
        assert_eq!(inbound.body.as_bytes(), b"private content");
        assert_eq!(
            inbound.envelope.reply_to.as_deref(),
            Some("spaces/AAA/threads/thread1")
        );
        assert!(!format!("{:?}", inbound.envelope).contains("private content"));
    }

    #[tokio::test]
    async fn sends_text_and_rejects_cross_space_thread_reference() {
        let transport = fake(vec![]);
        let channel = GoogleChatChannel::with_transport(config(), transport.clone()).unwrap();
        let sent = channel
            .send_text(
                "spaces/AAA",
                &SecretBytes::from_text("hello"),
                Some("spaces/AAA/threads/t1"),
            )
            .await
            .unwrap();
        assert_eq!(sent.message_id, "spaces/AAA/messages/sent1");
        assert!(
            channel
                .send_text(
                    "spaces/AAA",
                    &SecretBytes::from_text("hello"),
                    Some("spaces/BBB/threads/t1")
                )
                .await
                .is_err()
        );
        assert_eq!(
            transport.sent.lock().unwrap()[0],
            (
                "spaces/AAA".into(),
                "hello".into(),
                Some("spaces/AAA/threads/t1".into())
            )
        );
    }

    #[test]
    fn rejects_invalid_resource_references() {
        assert!(valid_message_reference(
            "spaces/AAA/messages/m_1",
            "spaces/AAA"
        ));
        assert!(!valid_message_reference(
            "spaces/AAA/messages/../x",
            "spaces/AAA"
        ));
        assert!(!valid_message_reference(
            "spaces/AAA/messages/..",
            "spaces/AAA"
        ));
        assert!(!valid_thread_reference(
            "spaces/AAA/threads/t1",
            "spaces/BBB"
        ));
    }
}
