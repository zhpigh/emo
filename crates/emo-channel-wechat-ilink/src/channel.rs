use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender,
    DEFAULT_MAX_MESSAGE_BYTES, EmoError, EmoResult, Envelope, EventSource, InboundMessage,
    MessageKind, SecretBytes, SecretString, SendApprovalChannel, SendPreview, SentRef, hash_bytes,
    now_unix_ms,
};
use rand::Rng;
use tokio::sync::{mpsc, watch};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{MAX_ID_BYTES, WeChatIlinkConfig};
use crate::transport::{
    BaseInfo, GetUpdatesRequest, ITEM_TYPE_TEXT, IlinkTransport, MESSAGE_STATE_FINISH,
    MESSAGE_TYPE_BOT, MESSAGE_TYPE_USER, OutboundItem, OutboundMessage, OutboundText,
    SendMessageRequest, TransportError, WeixinMessage,
};

pub const CONNECTOR_ID: &str = "wechat";
pub const EVENT_QUEUE_CAPACITY: usize = 256;
pub const SEEN_CAPACITY: usize = 4_096;
pub const CONTEXT_CAPACITY: usize = 1_024;
pub const APPROVAL_CAPACITY: usize = 128;
pub const APPROVAL_TTL: Duration = Duration::from_secs(5 * 60);
pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

struct QueuedEvent {
    message: InboundMessage,
    context_token: Option<Zeroizing<String>>,
}

struct SeenIds {
    ids: HashSet<String>,
    inflight: HashSet<String>,
    order: VecDeque<String>,
}
impl SeenIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            inflight: HashSet::new(),
            order: VecDeque::new(),
        }
    }
    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id) || self.inflight.contains(id)
    }
    fn reserve(&mut self, id: &str) {
        self.inflight.insert(id.to_owned());
    }
    fn acknowledge(&mut self, id: &str) {
        self.inflight.remove(id);
        if self.ids.insert(id.to_owned()) {
            self.order.push_back(id.to_owned());
        }
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
    }
    fn reject(&mut self, id: &str) {
        self.inflight.remove(id);
    }
}

struct ContextEntry {
    token: Zeroizing<String>,
    seen_at: Instant,
}

struct PendingApproval {
    id: String,
    code: SecretString,
    conversation_id: String,
    body_hash: String,
    expires_at: Instant,
}

pub struct WeChatIlinkChannel {
    config: WeChatIlinkConfig,
    transport: Arc<dyn IlinkTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<QueuedEvent>>,
    sender: mpsc::Sender<QueuedEvent>,
    stop: watch::Sender<bool>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    connected: Arc<AtomicBool>,
    revoked: Arc<AtomicBool>,
    session_deadline: Instant,
    session_token: Arc<Mutex<Zeroizing<String>>>,
    seen: Arc<Mutex<SeenIds>>,
    contexts: Arc<Mutex<HashMap<String, ContextEntry>>>,
    approvals: Mutex<Vec<PendingApproval>>,
}

impl WeChatIlinkChannel {
    pub fn new(config: WeChatIlinkConfig) -> EmoResult<Arc<Self>> {
        let transport = Arc::new(crate::transport::HttpTransport::new(config.clone())?);
        Self::with_transport(config, transport)
    }

    pub fn with_transport(
        config: WeChatIlinkConfig,
        transport: Arc<dyn IlinkTransport>,
    ) -> EmoResult<Arc<Self>> {
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let session_deadline = Instant::now() + config.session_ttl();
        let session_token = config.token_handle();
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            stop: watch::channel(false).0,
            poll_task: tokio::sync::Mutex::new(None),
            connected: Arc::new(AtomicBool::new(false)),
            revoked: Arc::new(AtomicBool::new(false)),
            session_deadline,
            session_token,
            seen: Arc::new(Mutex::new(SeenIds::new())),
            contexts: Arc::new(Mutex::new(HashMap::new())),
            approvals: Mutex::new(Vec::new()),
        }))
    }

    pub fn config(&self) -> &WeChatIlinkConfig {
        &self.config
    }

    pub async fn connect(&self) -> EmoResult<()> {
        let mut task = self.poll_task.lock().await;
        if task.is_some() {
            return Ok(());
        }
        self.revoked.store(false, Ordering::SeqCst);
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let revoked = Arc::clone(&self.revoked);
        let seen = Arc::clone(&self.seen);
        let stop = self.stop.subscribe();
        let config = self.config.clone();
        let session_deadline = self.session_deadline;
        let session_token = Arc::clone(&self.session_token);
        *task = Some(tokio::spawn(async move {
            run_poll_loop(
                transport,
                sender,
                connected,
                revoked,
                session_token,
                seen,
                config,
                session_deadline,
                stop,
            )
            .await;
        }));
        Ok(())
    }

    fn revoke(&self) {
        self.session_token.lock().unwrap().zeroize();
        self.revoked.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
    }

    fn session_valid(&self) -> bool {
        if self.revoked.load(Ordering::SeqCst) {
            return false;
        }
        if Instant::now() >= self.session_deadline {
            self.revoke();
            return false;
        }
        true
    }

    fn context_for(&self, conversation_id: &str) -> Option<String> {
        self.contexts
            .lock()
            .unwrap()
            .get(conversation_id)
            .map(|entry| entry.token.to_string())
    }

    fn remember_context(&self, conversation_id: String, token: String) {
        if token.is_empty() || token.len() > MAX_ID_BYTES * 4 {
            return;
        }
        let mut contexts = self.contexts.lock().unwrap();
        contexts.insert(
            conversation_id,
            ContextEntry {
                token: Zeroizing::new(token),
                seen_at: Instant::now(),
            },
        );
        if contexts.len() > CONTEXT_CAPACITY
            && let Some(oldest) = contexts
                .iter()
                .min_by_key(|(_, entry)| entry.seen_at)
                .map(|(id, _)| id.clone())
        {
            contexts.remove(&oldest);
        }
    }

    fn validate_destination(&self, conversation_id: &str) -> EmoResult<()> {
        if conversation_id.is_empty()
            || conversation_id.len() > MAX_ID_BYTES
            || !self.config.allows_target(conversation_id)
        {
            return Err(EmoError::NotPermitted);
        }
        if self.context_for(conversation_id).is_none() {
            return Err(EmoError::NotFound);
        }
        if !self.session_valid() {
            return Err(EmoError::ChannelAuthorizationRevoked);
        }
        Ok(())
    }

    async fn send_confirmed_internal(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SentRef> {
        self.validate_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WeChat iLink text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
            return Err(EmoError::MessageTooLarge {
                size: text.len(),
                limit: DEFAULT_MAX_MESSAGE_BYTES,
            });
        }
        let context_token = self
            .context_for(conversation_id)
            .ok_or(EmoError::NotFound)?;
        let client_id = opaque_id("client");
        let request = SendMessageRequest {
            msg: OutboundMessage {
                // iLink's bot sender identity is server-bound to the token; the
                // official client sends an empty from_user_id, not ilink_user_id.
                from_user_id: String::new(),
                to_user_id: conversation_id.to_owned(),
                client_id: client_id.clone(),
                message_type: MESSAGE_TYPE_BOT,
                message_state: MESSAGE_STATE_FINISH,
                context_token,
                item_list: vec![OutboundItem {
                    kind: ITEM_TYPE_TEXT,
                    text_item: OutboundText {
                        text: text.to_owned(),
                    },
                }],
            },
            base_info: base_info(),
        };
        let response = match self.transport.send_message(request).await {
            Ok(response) => response,
            Err(error @ (TransportError::Unauthorized | TransportError::Revoked)) => {
                self.revoke();
                return Err(EmoError::from(error));
            }
            Err(error) => return Err(EmoError::from(error)),
        };
        let message_id = response.message_id.unwrap_or(client_id);
        Ok(SentRef {
            channel: CONNECTOR_ID.into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: now_unix_ms(),
            size: text.len(),
        })
    }
}

#[async_trait]
impl EventSource for WeChatIlinkChannel {
    fn id(&self) -> &str {
        CONNECTOR_ID
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        let event = receiver.recv().await?;
        if let Some(token) = event.context_token {
            self.remember_context(
                event.message.envelope.conversation_id.clone(),
                token.to_string(),
            );
        }
        Some(event.message)
    }

    fn acknowledge(&self, message_id: &str) {
        self.seen.lock().unwrap().acknowledge(message_id);
    }

    fn reject(&self, message_id: &str) {
        self.seen.lock().unwrap().reject(message_id);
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
impl ChannelSender for WeChatIlinkChannel {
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
            "WeChat iLink first slice supports direct text only".into(),
        ))
    }
    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "WeChat iLink first slice does not download files".into(),
        ))
    }
}

#[async_trait]
impl SendApprovalChannel for WeChatIlinkChannel {
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview> {
        self.validate_destination(conversation_id)?;
        let value = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WeChat iLink text must be UTF-8".into()))?;
        if value.is_empty() || value.len() > DEFAULT_MAX_MESSAGE_BYTES {
            return Err(EmoError::MessageTooLarge {
                size: value.len(),
                limit: DEFAULT_MAX_MESSAGE_BYTES,
            });
        }
        let id = opaque_id("approval");
        let code = opaque_id("confirm");
        let expires_at = Instant::now() + APPROVAL_TTL;
        let mut approvals = self.approvals.lock().unwrap();
        approvals.retain(|approval| approval.expires_at > Instant::now());
        if approvals.len() >= APPROVAL_CAPACITY {
            return Err(EmoError::Unavailable);
        }
        approvals.push(PendingApproval {
            id: id.clone(),
            code: SecretString::from(code.clone()),
            conversation_id: conversation_id.to_owned(),
            body_hash: hash_bytes(text.as_bytes()),
            expires_at,
        });
        Ok(SendPreview {
            channel: CONNECTOR_ID.into(),
            conversation_id: conversation_id.into(),
            target_display: conversation_id.into(),
            body_size: text.len(),
            body_hash: hash_bytes(text.as_bytes()),
            approval_id: id,
            confirmation_code: SecretString::from(code),
            expires_unix_ms: now_unix_ms() + APPROVAL_TTL.as_millis() as i64,
        })
    }

    async fn validate_send_confirmation(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<()> {
        self.validate_destination(conversation_id)?;
        let approvals = self.approvals.lock().unwrap();
        let approval = approvals
            .iter()
            .find(|approval| approval.id == approval_id)
            .ok_or(EmoError::InvalidSendConfirmation)?;
        if approval.expires_at <= Instant::now()
            || approval.conversation_id != conversation_id
            || approval.body_hash != hash_bytes(text.as_bytes())
            || approval.code.as_str() != confirmation_code
        {
            return Err(EmoError::InvalidSendConfirmation);
        }
        Ok(())
    }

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
        {
            let mut approvals = self.approvals.lock().unwrap();
            let index = approvals
                .iter()
                .position(|approval| approval.id == approval_id)
                .ok_or(EmoError::InvalidSendConfirmation)?;
            let approval = &approvals[index];
            if approval.expires_at <= Instant::now()
                || approval.conversation_id != conversation_id
                || approval.body_hash != hash_bytes(text.as_bytes())
                || approval.code.as_str() != confirmation_code
            {
                return Err(EmoError::InvalidSendConfirmation);
            }
            approvals.remove(index);
        }
        admit()?;
        self.send_confirmed_internal(conversation_id, text).await
    }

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
impl Channel for WeChatIlinkChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: CONNECTOR_ID.into(),
            display_name: "微信".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: !self.session_valid(),
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: Some(if self.connected.load(Ordering::SeqCst) {
                ChannelReadiness::LiveVerified
            } else {
                ChannelReadiness::ImplementedButUnverified
            }),
        }
    }
    async fn connect(&self) -> EmoResult<()> {
        WeChatIlinkChannel::connect(self).await
    }
    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_poll_loop(
    transport: Arc<dyn IlinkTransport>,
    sender: mpsc::Sender<QueuedEvent>,
    connected: Arc<AtomicBool>,
    revoked: Arc<AtomicBool>,
    session_token: Arc<Mutex<Zeroizing<String>>>,
    seen: Arc<Mutex<SeenIds>>,
    config: WeChatIlinkConfig,
    session_deadline: Instant,
    mut stop: watch::Receiver<bool>,
) {
    let mut cursor = String::new();
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if *stop.borrow() {
            break;
        }
        if Instant::now() >= session_deadline {
            session_token.lock().unwrap().zeroize();
            revoked.store(true, Ordering::SeqCst);
            break;
        }
        let request = GetUpdatesRequest {
            get_updates_buf: cursor.clone(),
            base_info: base_info(),
        };
        match transport.get_updates(request, config.poll_timeout()).await {
            Ok(response) => {
                connected.store(true, Ordering::SeqCst);
                backoff = INITIAL_BACKOFF;
                let mut accepted_all = true;
                for message in response.msgs {
                    let Some(event) = parse_direct_message(message) else {
                        continue;
                    };
                    let id = event.message.envelope.message_id.clone();
                    if seen.lock().unwrap().contains(&id) {
                        continue;
                    }
                    if sender.try_send(event).is_err() {
                        accepted_all = false;
                        break;
                    }
                    seen.lock().unwrap().reserve(&id);
                }
                if accepted_all
                    && let Some(next) = response.get_updates_buf.filter(|value| !value.is_empty())
                {
                    cursor = next;
                }
            }
            Err(TransportError::Timeout) => {
                connected.store(true, Ordering::SeqCst);
            }
            Err(TransportError::Revoked | TransportError::Unauthorized) => {
                session_token.lock().unwrap().zeroize();
                connected.store(false, Ordering::SeqCst);
                revoked.store(true, Ordering::SeqCst);
                break;
            }
            Err(_) => {
                connected.store(false, Ordering::SeqCst);
                tokio::select! { _ = tokio::time::sleep(backoff) => {}, _ = stop.changed() => { if *stop.borrow() { break; } } }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
    connected.store(false, Ordering::SeqCst);
}

fn parse_direct_message(message: WeixinMessage) -> Option<QueuedEvent> {
    if message
        .group_id
        .as_deref()
        .is_some_and(|value| !value.is_empty())
    {
        return None;
    }
    if message.message_type != Some(MESSAGE_TYPE_USER) {
        return None;
    }
    if message
        .message_state
        .is_some_and(|state| state != 0 && state != 2)
    {
        return None;
    }
    let message_id = message.message_id.or(message.client_id)?;
    if message_id.is_empty() || message_id.len() > MAX_ID_BYTES {
        return None;
    }
    let sender = message
        .from_user_id
        .filter(|value| !value.is_empty() && value.len() <= MAX_ID_BYTES)?;
    let items = message.item_list?;
    if items.len() != 1 {
        return None;
    }
    let item = items.into_iter().next()?;
    if item.kind.or(item.item_type) != Some(ITEM_TYPE_TEXT) {
        return None;
    }
    let text = item.text_item?.text?;
    if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let body = SecretBytes::from_text(&text);
    let mut envelope = Envelope::new(
        CONNECTOR_ID,
        &sender,
        &message_id,
        &sender,
        MessageKind::Text,
        body.len(),
        None,
        Vec::new(),
    );
    if let Some(timestamp) = message.create_time_ms.filter(|value| *value > 0) {
        envelope.timestamp = timestamp;
    }
    let inbound = InboundMessage::new(envelope, body);
    inbound.validate().ok()?;
    Some(QueuedEvent {
        message: inbound,
        context_token: message
            .context_token
            .filter(|value| !value.is_empty())
            .map(Zeroizing::new),
    })
}

fn base_info() -> BaseInfo {
    BaseInfo {
        channel_version: env!("CARGO_PKG_VERSION").to_owned(),
        bot_agent: "emo".into(),
    }
}

fn opaque_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    format!("{prefix}-{}", hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_BASE_URL;
    use crate::transport::{GetUpdatesResponse, SendMessageResponse};
    use std::sync::Mutex as StdMutex;

    struct FakeTransport {
        updates: StdMutex<Vec<GetUpdatesResponse>>,
        sent: StdMutex<Vec<SendMessageRequest>>,
        send_error: StdMutex<Option<TransportError>>,
    }
    #[async_trait]
    impl IlinkTransport for FakeTransport {
        async fn get_updates(
            &self,
            _request: GetUpdatesRequest,
            _timeout: Duration,
        ) -> Result<GetUpdatesResponse, TransportError> {
            Ok(self
                .updates
                .lock()
                .unwrap()
                .pop()
                .unwrap_or(GetUpdatesResponse {
                    ret: Some(0),
                    errcode: None,
                    errmsg: None,
                    msgs: vec![],
                    get_updates_buf: None,
                    longpolling_timeout_ms: None,
                }))
        }
        async fn send_message(
            &self,
            request: SendMessageRequest,
        ) -> Result<SendMessageResponse, TransportError> {
            if let Some(error) = self.send_error.lock().unwrap().take() {
                return Err(error);
            }
            self.sent.lock().unwrap().push(request);
            Ok(SendMessageResponse {
                ret: Some(0),
                errmsg: None,
                message_id: Some("server-id".into()),
            })
        }
    }

    fn channel(fake: Arc<FakeTransport>) -> Arc<WeChatIlinkChannel> {
        let config = WeChatIlinkConfig::new(
            "token",
            "bot",
            None,
            DEFAULT_BASE_URL,
            ["user".into()],
            Duration::from_secs(35),
            Duration::from_secs(45),
            Duration::from_secs(3600),
            None,
        )
        .unwrap();
        WeChatIlinkChannel::with_transport(config, fake).unwrap()
    }

    #[tokio::test]
    async fn malformed_group_and_unknown_events_are_rejected() {
        assert!(
            parse_direct_message(WeixinMessage {
                message_id: Some("1".into()),
                client_id: None,
                from_user_id: Some("u".into()),
                to_user_id: None,
                create_time_ms: None,
                message_type: Some(MESSAGE_TYPE_USER),
                message_state: Some(0),
                group_id: Some("g".into()),
                item_list: None,
                context_token: None
            })
            .is_none()
        );
    }

    #[tokio::test]
    async fn approval_is_exact_and_single_use() {
        let fake = Arc::new(FakeTransport {
            updates: StdMutex::new(Vec::new()),
            sent: StdMutex::new(Vec::new()),
            send_error: StdMutex::new(None),
        });
        let channel = channel(fake.clone());
        channel.remember_context("user".into(), "ctx".into());
        let body = SecretBytes::from_text("opaque");
        let preview = channel.prepare_send("user", &body).await.unwrap();
        assert!(
            channel
                .validate_send_confirmation(
                    "user",
                    &SecretBytes::from_text("changed"),
                    &preview.approval_id,
                    &preview.confirmation_code
                )
                .await
                .is_err()
        );
        let sent = channel
            .send_text_confirmed(
                "user",
                &body,
                &preview.approval_id,
                &preview.confirmation_code,
            )
            .await
            .unwrap();
        assert_eq!(sent.message_id, "server-id");
        assert!(fake.sent.lock().unwrap()[0].msg.from_user_id.is_empty());
        assert!(
            channel
                .send_text_confirmed(
                    "user",
                    &body,
                    &preview.approval_id,
                    &preview.confirmation_code
                )
                .await
                .is_err()
        );
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn dedupe_commits_only_after_host_acknowledgement() {
        let mut seen = SeenIds::new();
        seen.reserve("message-1");
        assert!(seen.contains("message-1"));
        seen.reject("message-1");
        assert!(!seen.contains("message-1"));
        seen.reserve("message-1");
        seen.acknowledge("message-1");
        assert!(seen.contains("message-1"));
        seen.reject("message-1");
        assert!(seen.contains("message-1"));
    }

    #[tokio::test]
    async fn send_authorization_failure_revokes_live_session() {
        let fake = Arc::new(FakeTransport {
            updates: StdMutex::new(Vec::new()),
            sent: StdMutex::new(Vec::new()),
            send_error: StdMutex::new(Some(TransportError::Revoked)),
        });
        let channel = channel(fake);
        channel.remember_context("user".into(), "ctx".into());
        let body = SecretBytes::from_text("opaque");
        let preview = channel.prepare_send("user", &body).await.unwrap();
        assert!(
            channel
                .send_text_confirmed(
                    "user",
                    &body,
                    &preview.approval_id,
                    &preview.confirmation_code
                )
                .await
                .is_err()
        );
        assert!(!channel.session_valid());
    }
}
