use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender,
    DEFAULT_MAX_MESSAGE_BYTES, EmoError, EmoResult, Envelope, EventSource, InboundMessage,
    LoginChannel, LoginStart, LoginState, LoginStatusView, MessageKind, SecretBytes, SecretString,
    SendApprovalChannel, SendPreview, SentRef, hash_bytes, now_unix_ms,
};
use rand::Rng;
use tokio::sync::{mpsc, watch};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{DEFAULT_BASE_URL, MAX_ID_BYTES, WeChatIlinkConfig};
use crate::login::{
    DEFAULT_BOT_TYPE, HttpLoginTransport, LoginTransport, MAX_QR_FIELD_BYTES,
    MAX_VERIFY_CODE_BYTES, QrStatus, QrStatusResponse,
};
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

/// Upper bound for one owner QR login, matching the official wait window.
pub const LOGIN_WINDOW: Duration = Duration::from_secs(8 * 60);

/// The single in-flight owner QR login. The official `qrcode` handle and any
/// phone PIN stay in zeroizing daemon memory; IPC callers only see `id`.
struct PendingLogin {
    id: String,
    qrcode: Zeroizing<String>,
    started_at: Instant,
    verify_code: Option<Zeroizing<String>>,
}

pub struct WeChatIlinkChannel {
    config: WeChatIlinkConfig,
    transport: Arc<dyn IlinkTransport>,
    login_transport: Arc<dyn LoginTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<QueuedEvent>>,
    sender: mpsc::Sender<QueuedEvent>,
    stop: watch::Sender<bool>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    connected: Arc<AtomicBool>,
    revoked: Arc<AtomicBool>,
    /// Monotonic session generation. Every revoke and every install bumps it,
    /// so a long poll that started under an older generation can tell that its
    /// result no longer describes the current session.
    session_generation: Arc<AtomicU64>,
    /// Serializes session teardown and installation, so a logout and an
    /// install that overlap cannot interleave and leave a revoked token live.
    session_lock: tokio::sync::Mutex<()>,
    session_deadline: Mutex<Instant>,
    session_token: Arc<Mutex<Zeroizing<String>>>,
    seen: Arc<Mutex<SeenIds>>,
    contexts: Arc<Mutex<HashMap<String, ContextEntry>>>,
    approvals: Mutex<Vec<PendingApproval>>,
    login: Mutex<Option<PendingLogin>>,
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
        let login_transport = Arc::new(HttpLoginTransport::new(
            config.route_tag().map(str::to_owned),
        )?);
        Self::with_transports(config, transport, login_transport)
    }

    /// Build with explicit message and login transports. Tests inject fakes
    /// here; production always uses the fixed official host.
    pub fn with_transports(
        config: WeChatIlinkConfig,
        transport: Arc<dyn IlinkTransport>,
        login_transport: Arc<dyn LoginTransport>,
    ) -> EmoResult<Arc<Self>> {
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        let session_deadline = Instant::now() + config.session_ttl();
        let session_token = config.token_handle();
        Ok(Arc::new(Self {
            config,
            transport,
            login_transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            stop: watch::channel(false).0,
            poll_task: tokio::sync::Mutex::new(None),
            connected: Arc::new(AtomicBool::new(false)),
            revoked: Arc::new(AtomicBool::new(false)),
            session_generation: Arc::new(AtomicU64::new(0)),
            session_lock: tokio::sync::Mutex::new(()),
            session_deadline: Mutex::new(session_deadline),
            session_token,
            seen: Arc::new(Mutex::new(SeenIds::new())),
            contexts: Arc::new(Mutex::new(HashMap::new())),
            approvals: Mutex::new(Vec::new()),
            login: Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &WeChatIlinkConfig {
        &self.config
    }

    pub async fn connect(&self) -> EmoResult<()> {
        // Without credentials the channel stays loaded but idle: the owner
        // completes the official QR login over local IPC, which then calls
        // back into this method. No network request is made here.
        if !self.config.has_session() {
            return Ok(());
        }
        let mut task = self.poll_task.lock().await;
        if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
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
        let session_deadline = *self.session_deadline.lock().unwrap();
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
        // Bump the generation so a poll that is already in flight cannot
        // re-install a session that was just revoked.
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        self.revoked.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
    }

    fn session_valid(&self) -> bool {
        if self.revoked.load(Ordering::SeqCst) || !self.config.has_session() {
            return false;
        }
        if Instant::now() >= *self.session_deadline.lock().unwrap() {
            self.revoke();
            return false;
        }
        true
    }

    /// Stop polling and forget every session secret: the shared token buffer
    /// and identity are zeroized, an implicitly added owner target is removed,
    /// and context tokens, pending approvals and any in-flight login drop
    /// (each zeroizes on drop). Nothing is written anywhere.
    async fn end_session(&self) {
        // Serialize with `install_confirmed`: a logout that starts first must
        // finish before any install can run, so a revoke always wins.
        let _guard = self.session_lock.lock().await;
        if let Some(task) = self.poll_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
        self.config.clear_session();
        // Bump the generation before clearing state so a poll that is already
        // in flight can tell that its result is stale.
        self.session_generation.fetch_add(1, Ordering::SeqCst);
        self.revoked.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        self.contexts.lock().unwrap().clear();
        self.approvals.lock().unwrap().clear();
        self.login.lock().unwrap().take();
    }

    /// Install credentials confirmed by the official QR flow into the live
    /// in-memory session and start polling. Any previous session is ended
    /// first, so a re-login never leaves a stale token reachable.
    ///
    /// The caller must have captured `expected_generation` before the poll that
    /// produced the credentials. If a logout or another install happened in
    /// the meantime, the generation moved and this install is refused: a
    /// revoke must never be undone by a poll that was already in flight.
    async fn install_confirmed(
        &self,
        token: Zeroizing<String>,
        user_id: &str,
        bot_id: Option<&str>,
        expected_generation: u64,
    ) -> EmoResult<()> {
        // Serialize with `end_session` so the two cannot interleave.
        let _guard = self.session_lock.lock().await;
        // Claim this install by moving the generation forward exactly once.
        // The compare-exchange is the atomic point of decision: a revoke, a
        // logout or another install that moves the generation first makes the
        // claim fail, and a failed claim refuses the credentials instead of
        // overwriting a session the owner already revoked.
        let Some(claimed_generation) = expected_generation.checked_add(1) else {
            return Err(EmoError::ChannelAuthorizationRevoked);
        };
        if self
            .session_generation
            .compare_exchange(
                expected_generation,
                claimed_generation,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            return Err(EmoError::ChannelAuthorizationRevoked);
        }
        if let Some(task) = self.poll_task.lock().await.take() {
            task.abort();
            let _ = task.await;
        }
        self.contexts.lock().unwrap().clear();
        self.approvals.lock().unwrap().clear();
        self.config.install_session(token, user_id, bot_id)?;
        // A revoke that landed after the claim must win over the install:
        // drop the credentials instead of keeping them.
        if self.session_generation.load(Ordering::SeqCst) != claimed_generation {
            self.config.clear_session();
            self.revoked.store(true, Ordering::SeqCst);
            self.connected.store(false, Ordering::SeqCst);
            return Err(EmoError::ChannelAuthorizationRevoked);
        }
        *self.session_deadline.lock().unwrap() = Instant::now() + self.config.session_ttl();
        self.revoked.store(false, Ordering::SeqCst);
        self.connect().await?;
        // Final fail-closed check. A revoke can land after the check above,
        // while the session is being brought up, and `connect` clears the
        // revoked flag. If the generation moved, the revoke wins: the
        // credentials are dropped and the poll task is stopped.
        if self.session_generation.load(Ordering::SeqCst) != claimed_generation {
            if let Some(task) = self.poll_task.lock().await.take() {
                task.abort();
                let _ = task.await;
            }
            self.config.clear_session();
            self.revoked.store(true, Ordering::SeqCst);
            self.connected.store(false, Ordering::SeqCst);
            return Err(EmoError::ChannelAuthorizationRevoked);
        }
        Ok(())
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
            readiness: Some(if !self.config.has_session() {
                ChannelReadiness::MissingCredentials
            } else if self.connected.load(Ordering::SeqCst) {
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
    fn login(&self) -> Option<&dyn LoginChannel> {
        Some(self)
    }
}

#[async_trait]
impl LoginChannel for WeChatIlinkChannel {
    async fn login_start(&self) -> EmoResult<LoginStart> {
        let response = self
            .login_transport
            .get_bot_qrcode(DEFAULT_BOT_TYPE)
            .await
            .map_err(login_error)?;
        let qrcode = response
            .qrcode
            .filter(|value| valid_qr_field(value))
            .ok_or_else(|| EmoError::Channel("WeChat iLink returned no usable QR code".into()))?;
        let qr_url = response
            .qrcode_img_content
            .filter(|value| valid_qr_field(value))
            .ok_or_else(|| {
                EmoError::Channel("WeChat iLink returned no usable QR content".into())
            })?;
        let id = opaque_id("login");
        // A new start discards any previous in-flight login (official behaviour).
        *self.login.lock().unwrap() = Some(PendingLogin {
            id: id.clone(),
            qrcode: Zeroizing::new(qrcode),
            started_at: Instant::now(),
            verify_code: None,
        });
        Ok(LoginStart {
            channel: CONNECTOR_ID.into(),
            login_id: id,
            qr_url,
            expires_in_ms: Some(LOGIN_WINDOW.as_millis() as i64),
        })
    }

    async fn login_status(
        &self,
        login_id: &str,
        verify_code: Option<&str>,
    ) -> EmoResult<LoginStatusView> {
        let verify_code = verify_code.map(validate_verify_code).transpose()?;
        // Capture the session generation before the poll. A logout that lands
        // while this poll is in flight bumps the generation, so a confirmed
        // result that arrives afterwards is refused instead of re-installing a
        // session the owner already revoked.
        let expected_generation = self.session_generation.load(Ordering::SeqCst);
        let (qrcode, pending_code) = {
            let mut login = self.login.lock().unwrap();
            if login.as_ref().is_none_or(|active| active.id != login_id) {
                return Err(EmoError::NotFound);
            }
            let active = login.as_mut().expect("login presence was checked");
            if active.started_at.elapsed() >= LOGIN_WINDOW {
                *login = None;
                return Ok(login_view(
                    login_id,
                    LoginState::Expired,
                    "login window elapsed; start a new login",
                ));
            }
            if let Some(code) = verify_code {
                active.verify_code = Some(code);
            }
            (active.qrcode.clone(), active.verify_code.clone())
        };
        let response = match self
            .login_transport
            .get_qrcode_status(&qrcode, pending_code.as_deref().map(String::as_str))
            .await
        {
            Ok(response) => response,
            // Official behaviour: a client timeout or network/gateway error
            // is reported as `wait` and the owner keeps polling.
            Err(TransportError::Timeout | TransportError::Network | TransportError::Http(_)) => {
                QrStatusResponse::default()
            }
            Err(error) => {
                self.clear_login(login_id);
                return Err(login_error(error));
            }
        };
        drop(qrcode);
        // A concurrent start or logout replaced this login while we polled.
        if !self.login_matches(login_id) {
            return Err(EmoError::NotFound);
        }
        match QrStatus::parse(response.status.as_deref().unwrap_or("wait")) {
            QrStatus::Wait => Ok(login_view(
                login_id,
                LoginState::Waiting,
                "waiting for the owner to scan",
            )),
            QrStatus::Scanned => {
                self.clear_pending_code(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::Scanned,
                    "scanned; confirm on the phone",
                ))
            }
            // emo never follows a redirect off the fixed official host.
            QrStatus::ScannedButRedirect => Ok(login_view(
                login_id,
                LoginState::Scanned,
                "scanned; continuing on the fixed official host",
            )),
            QrStatus::NeedVerifyCode => {
                let retry = pending_code.is_some();
                self.clear_pending_code(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::NeedsVerifyCode,
                    if retry {
                        "the number did not match; enter the number shown on the phone again"
                    } else {
                        "enter the number shown in WeChat on the phone"
                    },
                ))
            }
            QrStatus::VerifyCodeBlocked => {
                self.clear_login(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::VerifyCodeBlocked,
                    "too many wrong numbers; try again later",
                ))
            }
            QrStatus::Expired => {
                self.clear_login(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::Expired,
                    "QR code expired; start a new login",
                ))
            }
            QrStatus::BindedRedirect => {
                self.clear_login(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::AlreadyConnected,
                    "this bot is already bound elsewhere; no new credential was issued to emo",
                ))
            }
            QrStatus::Unknown => {
                self.clear_login(login_id);
                Ok(login_view(
                    login_id,
                    LoginState::Failed,
                    "unrecognized login status; nothing was installed",
                ))
            }
            QrStatus::Confirmed => {
                self.finish_confirmed(login_id, response, expected_generation)
                    .await
            }
        }
    }

    async fn logout(&self) -> EmoResult<()> {
        self.end_session().await;
        Ok(())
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

impl WeChatIlinkChannel {
    fn login_matches(&self, login_id: &str) -> bool {
        self.login
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| active.id == login_id)
    }

    fn clear_login(&self, login_id: &str) {
        let mut login = self.login.lock().unwrap();
        if login.as_ref().is_some_and(|active| active.id == login_id) {
            *login = None;
        }
    }

    fn clear_pending_code(&self, login_id: &str) {
        if let Some(active) = self
            .login
            .lock()
            .unwrap()
            .as_mut()
            .filter(|active| active.id == login_id)
        {
            active.verify_code = None;
        }
    }

    async fn finish_confirmed(
        &self,
        login_id: &str,
        response: QrStatusResponse,
        expected_generation: u64,
    ) -> EmoResult<LoginStatusView> {
        self.clear_login(login_id);
        let QrStatusResponse {
            bot_token,
            ilink_bot_id,
            baseurl,
            ilink_user_id,
            ..
        } = response;
        let (Some(token), Some(user_id), Some(bot_id)) = (bot_token, ilink_user_id, ilink_bot_id)
        else {
            return Ok(login_view(
                login_id,
                LoginState::Failed,
                "login confirmed without complete credentials; nothing was installed",
            ));
        };
        if baseurl
            .as_deref()
            .is_some_and(|value| !value.is_empty() && !is_official_base(value))
        {
            return Ok(login_view(
                login_id,
                LoginState::Failed,
                "login confirmed for a non-official host; nothing was installed",
            ));
        }
        match self
            .install_confirmed(token, &user_id, Some(&bot_id), expected_generation)
            .await
        {
            Ok(()) => {}
            Err(EmoError::ChannelAuthorizationRevoked) => {
                return Ok(login_view(
                    login_id,
                    LoginState::Failed,
                    "the session was revoked while the login was in flight; nothing was installed",
                ));
            }
            Err(_) => {
                return Ok(login_view(
                    login_id,
                    LoginState::Failed,
                    "confirmed credentials failed local validation; nothing was installed",
                ));
            }
        }
        Ok(login_view(
            login_id,
            LoginState::Connected,
            "connected; the session is held in daemon memory only",
        ))
    }
}

fn login_view(login_id: &str, state: LoginState, message: &str) -> LoginStatusView {
    LoginStatusView {
        channel: CONNECTOR_ID.into(),
        login_id: login_id.into(),
        state,
        needs_verify_code: state == LoginState::NeedsVerifyCode,
        message: message.into(),
    }
}

fn login_error(error: TransportError) -> EmoError {
    match error {
        TransportError::Unauthorized | TransportError::Revoked => {
            EmoError::Channel("WeChat iLink login was rejected".into())
        }
        other => EmoError::Channel(format!("WeChat iLink login failed: {other}")),
    }
}

fn valid_qr_field(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_QR_FIELD_BYTES
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

fn validate_verify_code(code: &str) -> EmoResult<Zeroizing<String>> {
    let code = code.trim();
    if code.is_empty()
        || code.len() > MAX_VERIFY_CODE_BYTES
        || !code.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(EmoError::InvalidInput(
            "verify code must be the digits shown on the phone".into(),
        ));
    }
    Ok(Zeroizing::new(code.to_owned()))
}

fn is_official_base(value: &str) -> bool {
    let (Ok(candidate), Ok(official)) = (
        url::Url::parse(value.trim()),
        url::Url::parse(DEFAULT_BASE_URL),
    ) else {
        return false;
    };
    candidate.scheme() == "https"
        && candidate.host_str() == official.host_str()
        && candidate.port_or_known_default() == Some(443)
        && matches!(candidate.path(), "" | "/")
        && candidate.query().is_none()
        && candidate.fragment().is_none()
        && candidate.username().is_empty()
        && candidate.password().is_none()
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

    // ---- official QR login (mock server, no network) ----

    use crate::login::QrCodeResponse;

    const FAKE_TOKEN: &str = "fake-bot-token-0123456789";

    /// Message transport that never answers, so a poll loop started by a
    /// confirmed login parks instead of spinning on a current-thread runtime.
    struct IdleTransport;
    #[async_trait]
    impl IlinkTransport for IdleTransport {
        async fn get_updates(
            &self,
            _request: GetUpdatesRequest,
            _timeout: Duration,
        ) -> Result<GetUpdatesResponse, TransportError> {
            std::future::pending().await
        }
        async fn send_message(
            &self,
            _request: SendMessageRequest,
        ) -> Result<SendMessageResponse, TransportError> {
            Err(TransportError::SendOutcomeUnknown)
        }
    }

    #[derive(Default)]
    struct FakeLogin {
        statuses: StdMutex<VecDeque<Result<QrStatusResponse, TransportError>>>,
        codes: StdMutex<Vec<Option<String>>>,
        qrcodes: StdMutex<Vec<String>>,
        /// When set, the next status poll waits on this gate before returning.
        poll_gate: StdMutex<Option<Arc<tokio::sync::Notify>>>,
        /// When set, the next status poll waits on this gate before returning.
        poll_started: StdMutex<Option<Arc<tokio::sync::Notify>>>,
    }
    #[async_trait]
    impl LoginTransport for FakeLogin {
        async fn get_bot_qrcode(&self, bot_type: &str) -> Result<QrCodeResponse, TransportError> {
            assert_eq!(bot_type, DEFAULT_BOT_TYPE);
            Ok(QrCodeResponse {
                qrcode: Some("qr-handle".into()),
                qrcode_img_content: Some("https://liteapp.weixin.qq.com/q/fake".into()),
            })
        }
        async fn get_qrcode_status(
            &self,
            qrcode: &str,
            verify_code: Option<&str>,
        ) -> Result<QrStatusResponse, TransportError> {
            self.qrcodes.lock().unwrap().push(qrcode.to_owned());
            self.codes
                .lock()
                .unwrap()
                .push(verify_code.map(str::to_owned));
            let started = self.poll_started.lock().unwrap().take();
            let gate = self.poll_gate.lock().unwrap().take();
            if let Some(started) = started {
                started.notify_waiters();
            }
            if let Some(gate) = gate {
                // Hold the poll open so a concurrent logout can land while a
                // confirmed result is in flight.
                gate.notified().await;
            }
            self.statuses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(QrStatusResponse::default()))
        }
    }

    fn status(value: &str) -> Result<QrStatusResponse, TransportError> {
        Ok(QrStatusResponse {
            status: Some(value.into()),
            ..Default::default()
        })
    }

    fn confirmed(
        bot_id: Option<&str>,
        baseurl: Option<&str>,
    ) -> Result<QrStatusResponse, TransportError> {
        Ok(QrStatusResponse {
            status: Some("confirmed".into()),
            bot_token: Some(Zeroizing::new(FAKE_TOKEN.into())),
            ilink_bot_id: bot_id.map(str::to_owned),
            baseurl: baseurl.map(str::to_owned),
            ilink_user_id: Some("owner@im.wechat".into()),
            redirect_host: None,
        })
    }

    fn login_channel(
        targets: &[&str],
        statuses: Vec<Result<QrStatusResponse, TransportError>>,
    ) -> (Arc<WeChatIlinkChannel>, Arc<FakeLogin>) {
        let config = WeChatIlinkConfig::awaiting_login(
            DEFAULT_BASE_URL,
            targets.iter().map(|target| (*target).to_owned()),
            Duration::from_secs(35),
            Duration::from_secs(45),
            Duration::from_secs(3600),
            None,
        )
        .unwrap();
        let login = Arc::new(FakeLogin::default());
        login.statuses.lock().unwrap().extend(statuses);
        let channel =
            WeChatIlinkChannel::with_transports(config, Arc::new(IdleTransport), login.clone())
                .unwrap();
        (channel, login)
    }

    #[tokio::test]
    async fn awaiting_login_channel_is_idle_without_credentials() {
        let (channel, login) = login_channel(&[], vec![]);
        channel.connect().await.unwrap();
        assert!(channel.poll_task.lock().await.is_none());
        assert!(!channel.session_valid());
        assert_eq!(
            channel.info().readiness,
            Some(ChannelReadiness::MissingCredentials)
        );
        assert!(login.codes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scan_pin_retry_and_confirm_installs_owner_only_session() {
        let (channel, login) = login_channel(
            &[],
            vec![
                status("wait"),
                status("scaned"),
                status("need_verifycode"),
                status("need_verifycode"),
                confirmed(Some("bot@im.bot"), Some(DEFAULT_BASE_URL)),
            ],
        );
        let start = channel.login_start().await.unwrap();
        assert_eq!(start.channel, CONNECTOR_ID);
        assert!(start.qr_url.starts_with("https://"));
        let id = start.login_id.clone();
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Waiting);
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Scanned);
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::NeedsVerifyCode);
        assert!(step.needs_verify_code);
        let step = channel.login_status(&id, Some("111111")).await.unwrap();
        assert_eq!(step.state, LoginState::NeedsVerifyCode);
        assert!(step.message.contains("did not match"));
        let step = channel.login_status(&id, Some(" 222222 ")).await.unwrap();
        assert_eq!(step.state, LoginState::Connected);
        assert_eq!(
            *login.codes.lock().unwrap(),
            vec![
                None,
                None,
                None,
                Some("111111".into()),
                Some("222222".into())
            ]
        );
        assert!(
            login
                .qrcodes
                .lock()
                .unwrap()
                .iter()
                .all(|qr| qr == "qr-handle")
        );
        assert!(channel.session_valid());
        assert_eq!(channel.config().token().as_str(), FAKE_TOKEN);
        assert_eq!(channel.config().user_id(), "owner@im.wechat");
        assert_eq!(
            channel
                .config()
                .allowed_targets()
                .into_iter()
                .collect::<Vec<_>>(),
            vec!["owner@im.wechat".to_owned()]
        );
        assert!(channel.poll_task.lock().await.is_some());
        // The finished login is single use.
        assert!(matches!(
            channel.login_status(&id, None).await,
            Err(EmoError::NotFound)
        ));

        channel.logout().await.unwrap();
        assert!(!channel.config().has_session());
        assert!(channel.config().token().is_empty());
        assert!(channel.config().user_id().is_empty());
        assert!(channel.config().allowed_targets().is_empty());
        assert!(channel.session_token.lock().unwrap().is_empty());
        assert!(channel.poll_task.lock().await.is_none());
        assert!(!channel.session_valid());
    }

    #[tokio::test]
    async fn terminal_statuses_end_the_login_without_installing() {
        for (raw, expected) in [
            ("expired", LoginState::Expired),
            ("verify_code_blocked", LoginState::VerifyCodeBlocked),
            ("binded_redirect", LoginState::AlreadyConnected),
            ("brand_new_status", LoginState::Failed),
        ] {
            let (channel, _login) = login_channel(&[], vec![status(raw)]);
            let id = channel.login_start().await.unwrap().login_id;
            let step = channel.login_status(&id, None).await.unwrap();
            assert_eq!(step.state, expected, "{raw}");
            assert!(step.state.is_terminal(), "{raw}");
            assert!(!channel.config().has_session(), "{raw}");
            assert!(channel.poll_task.lock().await.is_none(), "{raw}");
            assert!(
                matches!(
                    channel.login_status(&id, None).await,
                    Err(EmoError::NotFound)
                ),
                "{raw}"
            );
        }
    }

    #[tokio::test]
    async fn redirect_is_never_followed_off_the_fixed_host() {
        let mut redirect = status("scaned_but_redirect").unwrap();
        redirect.redirect_host = Some("attacker.example".into());
        let (channel, login) = login_channel(&[], vec![Ok(redirect), status("wait")]);
        let id = channel.login_start().await.unwrap().login_id;
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Scanned);
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Waiting);
        assert_eq!(login.qrcodes.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn incomplete_or_foreign_confirmation_installs_nothing() {
        for response in [
            confirmed(None, Some(DEFAULT_BASE_URL)),
            confirmed(Some("bot@im.bot"), Some("https://attacker.example")),
            confirmed(Some("bot@im.bot"), Some("http://ilinkai.weixin.qq.com")),
            confirmed(
                Some("bot@im.bot"),
                Some("https://ilinkai.weixin.qq.com:8443"),
            ),
            Ok(QrStatusResponse {
                status: Some("confirmed".into()),
                ilink_bot_id: Some("bot@im.bot".into()),
                ilink_user_id: Some("owner@im.wechat".into()),
                ..Default::default()
            }),
        ] {
            let (channel, _login) = login_channel(&[], vec![response]);
            let id = channel.login_start().await.unwrap().login_id;
            let step = channel.login_status(&id, None).await.unwrap();
            assert_eq!(step.state, LoginState::Failed);
            assert!(!channel.config().has_session());
            assert!(channel.config().allowed_targets().is_empty());
            assert!(channel.poll_task.lock().await.is_none());
        }
    }

    #[tokio::test]
    async fn explicit_allowlist_is_never_widened_by_login() {
        let (channel, _login) =
            login_channel(&["friend"], vec![confirmed(Some("bot@im.bot"), None)]);
        let id = channel.login_start().await.unwrap().login_id;
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Connected);
        let only_friend = vec!["friend".to_owned()];
        assert_eq!(
            channel
                .config()
                .allowed_targets()
                .into_iter()
                .collect::<Vec<_>>(),
            only_friend
        );
        channel.logout().await.unwrap();
        assert_eq!(
            channel
                .config()
                .allowed_targets()
                .into_iter()
                .collect::<Vec<_>>(),
            only_friend
        );
    }

    #[tokio::test]
    async fn transient_errors_read_as_wait_and_auth_errors_end_login() {
        let (channel, _login) = login_channel(
            &[],
            vec![
                Err(TransportError::Timeout),
                Err(TransportError::Network),
                Err(TransportError::Http(502)),
                Err(TransportError::Unauthorized),
            ],
        );
        let id = channel.login_start().await.unwrap().login_id;
        for _ in 0..3 {
            let step = channel.login_status(&id, None).await.unwrap();
            assert_eq!(step.state, LoginState::Waiting);
        }
        assert!(matches!(
            channel.login_status(&id, None).await,
            Err(EmoError::Channel(_))
        ));
        assert!(matches!(
            channel.login_status(&id, None).await,
            Err(EmoError::NotFound)
        ));
        assert!(!channel.config().has_session());
    }

    #[tokio::test]
    async fn elapsed_login_window_expires_without_a_network_call() {
        let (channel, login) = login_channel(&[], vec![]);
        let id = channel.login_start().await.unwrap().login_id;
        channel.login.lock().unwrap().as_mut().unwrap().started_at =
            Instant::now().checked_sub(LOGIN_WINDOW).unwrap();
        let step = channel.login_status(&id, None).await.unwrap();
        assert_eq!(step.state, LoginState::Expired);
        assert!(login.codes.lock().unwrap().is_empty());
        assert!(matches!(
            channel.login_status(&id, None).await,
            Err(EmoError::NotFound)
        ));
    }

    #[tokio::test]
    async fn malformed_verify_code_is_rejected_before_any_request() {
        let (channel, login) = login_channel(&[], vec![]);
        let id = channel.login_start().await.unwrap().login_id;
        for code in ["", "12ab", "1 2", "12345678901234567"] {
            assert!(matches!(
                channel.login_status(&id, Some(code)).await,
                Err(EmoError::InvalidInput(_))
            ));
        }
        assert!(login.codes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_new_start_replaces_the_previous_login() {
        let (channel, _login) = login_channel(&[], vec![]);
        let first = channel.login_start().await.unwrap().login_id;
        let second = channel.login_start().await.unwrap().login_id;
        assert_ne!(first, second);
        assert!(matches!(
            channel.login_status(&first, None).await,
            Err(EmoError::NotFound)
        ));
        assert_eq!(
            channel.login_status(&second, None).await.unwrap().state,
            LoginState::Waiting
        );
    }

    #[tokio::test]
    async fn token_never_appears_in_views_or_debug_output() {
        let (channel, _login) = login_channel(
            &[],
            vec![status("scaned"), confirmed(Some("bot@im.bot"), None)],
        );
        let start = channel.login_start().await.unwrap();
        let id = start.login_id.clone();
        let mut rendered = vec![serde_json::to_string(&start).unwrap()];
        for _ in 0..2 {
            let view = channel.login_status(&id, None).await.unwrap();
            rendered.push(serde_json::to_string(&view).unwrap());
            rendered.push(format!("{view:?}"));
        }
        assert!(channel.config().has_session());
        rendered.push(format!("{:?}", channel.config()));
        rendered.push(format!(
            "{:?}",
            confirmed(Some("bot@im.bot"), None).unwrap()
        ));
        for text in &rendered {
            assert!(!text.contains(FAKE_TOKEN), "token leaked into {text}");
            assert!(!text.contains("qr-handle"), "QR handle leaked into {text}");
        }
    }

    /// A logout that races an in-flight confirmed poll must win. The stale
    /// poll must not re-install the session, must not reset `revoked`, and
    /// must leave no token in the shared buffer.
    #[tokio::test]
    async fn a_logout_racing_a_confirmed_poll_is_never_undone() {
        let (channel, login) = login_channel(&[], vec![confirmed(Some("bot@im.bot"), None)]);
        let gate = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(tokio::sync::Notify::new());
        *login.poll_gate.lock().unwrap() = Some(gate.clone());
        *login.poll_started.lock().unwrap() = Some(started.clone());

        let id = channel.login_start().await.unwrap().login_id;
        let poll = {
            let channel = channel.clone();
            tokio::spawn(async move { channel.login_status(&id, None).await })
        };

        // Wait until the status poll is actually in flight.
        started.notified().await;
        // The owner revokes while the confirmed result is on the wire.
        channel.logout().await.unwrap();
        assert!(!channel.config().has_session());
        assert!(channel.config().token().is_empty());
        assert!(!channel.session_valid());

        // Now let the confirmed result arrive.
        gate.notify_waiters();
        let outcome = poll.await.unwrap();
        // The revoke wins: the stale poll must not report a connection. It may
        // be rejected outright (the login was revoked) or report a failure,
        // but never a live session.
        match &outcome {
            Ok(view) => assert_ne!(
                view.state,
                LoginState::Connected,
                "a revoked session must not report a connection"
            ),
            Err(EmoError::NotFound) | Err(EmoError::ChannelAuthorizationRevoked) => {}
            Err(other) => panic!("unexpected poll outcome: {other:?}"),
        }
        // The revoke survives the race: no session, no token, still revoked.
        assert!(!channel.config().has_session());
        assert!(channel.config().token().is_empty());
        assert!(channel.config().user_id().is_empty());
        assert!(channel.config().allowed_targets().is_empty());
        assert!(!channel.session_valid());
        assert!(channel.poll_task.lock().await.is_none());
        assert!(channel.session_token.lock().unwrap().is_empty());
    }

    /// The generation guard is the second line of defence: if a revoke lands
    /// after the poll already passed the login lookup, the install itself
    /// must refuse the credentials.
    #[tokio::test]
    async fn a_stale_install_generation_is_refused() {
        let (channel, _login) = login_channel(&[], vec![]);
        // Capture the generation the way `login_status` does, then let a
        // revoke move it before the install runs.
        let generation = channel.session_generation.load(Ordering::SeqCst);
        channel.logout().await.unwrap();
        let outcome = channel
            .install_confirmed(
                Zeroizing::new(FAKE_TOKEN.into()),
                "owner@im.wechat",
                Some("bot@im.bot"),
                generation,
            )
            .await;
        assert!(outcome.is_err());
        assert!(!channel.config().has_session());
        assert!(channel.config().token().is_empty());
        assert!(!channel.session_valid());
    }

    /// Two confirmed polls in flight must not install twice: the second one
    /// is stale once the first install moved the session generation.
    #[tokio::test]
    async fn a_second_stale_confirmed_poll_cannot_overwrite_the_session() {
        let (channel, _login) = login_channel(
            &[],
            vec![
                confirmed(Some("bot@im.bot"), None),
                confirmed(Some("bot@im.bot"), None),
            ],
        );
        let id = channel.login_start().await.unwrap().login_id;
        let first = channel.login_status(&id, None).await.unwrap();
        assert_eq!(first.state, LoginState::Connected);
        assert!(channel.session_valid());
        // The login was consumed by the first confirmation, so a second status
        // call finds no login and cannot install anything.
        assert!(matches!(
            channel.login_status(&id, None).await,
            Err(EmoError::NotFound)
        ));
        assert!(channel.config().has_session());
    }

    /// The install claim is a single atomic compare-exchange. Two installs
    /// that captured the same generation must not both succeed: the second
    /// one has to lose the claim and refuse its credentials.
    #[tokio::test]
    async fn only_one_of_two_concurrent_installs_can_claim_the_generation() {
        let (channel, _login) = login_channel(&[], vec![]);
        let generation = channel.session_generation.load(Ordering::SeqCst);

        let first = {
            let channel = channel.clone();
            tokio::spawn(async move {
                channel
                    .install_confirmed(
                        Zeroizing::new(FAKE_TOKEN.into()),
                        "owner@im.wechat",
                        Some("bot@im.bot"),
                        generation,
                    )
                    .await
            })
        };
        let second = {
            let channel = channel.clone();
            tokio::spawn(async move {
                channel
                    .install_confirmed(
                        Zeroizing::new(FAKE_TOKEN.into()),
                        "owner@im.wechat",
                        Some("bot@im.bot"),
                        generation,
                    )
                    .await
            })
        };

        let first = first.await.unwrap();
        let second = second.await.unwrap();
        // Exactly one install may claim the generation. The loser must fail
        // closed rather than overwrite the winner's session.
        assert!(
            first.is_ok() ^ second.is_ok(),
            "exactly one install must claim the generation, got {first:?} and {second:?}"
        );
        if let Err(error) = second {
            assert!(matches!(error, EmoError::ChannelAuthorizationRevoked));
        }
        // The surviving session is intact and usable.
        assert!(channel.config().has_session());
        assert!(channel.session_valid());
    }
}
