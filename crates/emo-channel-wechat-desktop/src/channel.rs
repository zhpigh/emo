use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DesktopConnector, DesktopConnectorState,
    DesktopConversation, DesktopConversationView, DesktopFailure, DesktopReasonCode, Envelope,
    EventSource, InboundMessage, MessageKind, MessageView, SecretBytes, SentRef, now_unix_ms,
};
use tokio::sync::watch;

use crate::config::WeChatDesktopConfig;
use crate::model::{DesktopUi, UiObservation, VisibleConversation, status_from};

pub const CONNECTOR_ID: &str = "wechat";
const SEEN_CAPACITY: usize = 512;
const DRAFT_SETTLE_ATTEMPTS: usize = 8;
const SEND_SETTLE_ATTEMPTS: usize = 25;
fn process_nonce() -> u64 {
    // ids never commit to a message body: even a hash of a short body plus
    // nearby metadata would let a later reader confirm guessed content.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos() as u64);
    let address = &SEND_COUNTER as *const _ as usize as u64;
    nanos ^ address.rotate_left(17) ^ (std::process::id() as u64).rotate_left(31)
}

static SEND_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct VisibleUid {
    uid: String,
    body_hash: String,
}

struct VisibleUids {
    by_key: HashMap<(String, usize), VisibleUid>,
    order: VecDeque<(String, usize)>,
}

impl VisibleUids {
    fn new() -> Self {
        Self {
            by_key: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn uid_for(&mut self, key: (String, usize), body_hash: String) -> String {
        if let Some(entry) = self.by_key.get(&key)
            && entry.body_hash == body_hash
        {
            return entry.uid.clone();
        }
        if !self.by_key.contains_key(&key) {
            self.order.push_back(key.clone());
        }
        let uid = format!(
            "{}-{}",
            process_nonce(),
            SEND_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        self.by_key.insert(
            key,
            VisibleUid {
                uid: uid.clone(),
                body_hash,
            },
        );
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.by_key.remove(&old);
            }
        }
        uid
    }
}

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

    fn insert(&mut self, id: String) -> bool {
        if !self.ids.insert(id.clone()) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        true
    }
}

pub struct WeChatDesktopChannel {
    config: WeChatDesktopConfig,
    ui: Arc<dyn DesktopUi>,
    connected: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    seen: Mutex<SeenIds>,
    /// In-memory generation ids for visible messages. Keys are target + slot,
    /// values are opaque process-local UIDs and in-memory text-change tokens.
    /// No body-derived value is persisted or logged.
    uids: Mutex<VisibleUids>,
    last_state: Arc<Mutex<Option<(DesktopConnectorState, DesktopReasonCode)>>>,
}

impl WeChatDesktopChannel {
    pub fn new(config: WeChatDesktopConfig, ui: Arc<dyn DesktopUi>) -> Arc<Self> {
        Arc::new(Self {
            config,
            ui,
            connected: Arc::new(AtomicBool::new(false)),
            stop: watch::channel(false).0,
            seen: Mutex::new(SeenIds::new()),
            uids: Mutex::new(VisibleUids::new()),
            last_state: Arc::new(Mutex::new(None)),
        })
    }

    /// Test seam: construct with an explicit UI implementation.
    #[doc(hidden)]
    pub fn with_ui(config: WeChatDesktopConfig, ui: Arc<dyn DesktopUi>) -> Arc<Self> {
        Self::new(config, ui)
    }

    pub fn config(&self) -> &WeChatDesktopConfig {
        &self.config
    }

    fn observe(&self) -> UiObservation {
        Self::observe_with(
            self.ui.as_ref(),
            self.connected.as_ref(),
            self.last_state.as_ref(),
        )
    }

    fn observe_with(
        ui: &dyn DesktopUi,
        connected: &AtomicBool,
        last_state: &Mutex<Option<(DesktopConnectorState, DesktopReasonCode)>>,
    ) -> UiObservation {
        let observation = ui.observe();
        if matches!(observation.state, DesktopConnectorState::Ready) {
            connected.store(true, Ordering::SeqCst);
        } else {
            connected.store(false, Ordering::SeqCst);
        }
        let mut last = last_state.lock().unwrap();
        let current = (observation.state, observation.reason);
        if last.as_ref() != Some(&current) {
            *last = Some(current);
            tracing::info!(
                connector = CONNECTOR_ID,
                state = ?observation.state,
                reason = ?observation.reason,
                "desktop connector state changed"
            );
        }
        observation
    }

    fn require_ready(observation: &UiObservation) -> Result<(), DesktopFailure> {
        if observation.state == DesktopConnectorState::Ready {
            Ok(())
        } else {
            Err(observation.failure())
        }
    }

    fn active_conversation(
        observation: &UiObservation,
    ) -> Result<&VisibleConversation, DesktopFailure> {
        observation.active.as_ref().ok_or(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::NoActiveConversation,
        ))
    }

    fn verify_active_target(
        observation: &UiObservation,
        target_id: &str,
    ) -> Result<(), DesktopFailure> {
        let active = Self::active_conversation(observation)?;
        if active.target_id != target_id {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        Ok(())
    }

    fn clear_draft_best_effort(ui: &dyn DesktopUi, target_id: &str) {
        // The implementation re-checks the active target before writing, so a
        // user who switched conversations keeps their own draft.
        let _ = ui.clear_draft(target_id);
    }

    /// Stable across observations without committing to message content: the
    /// target hash and the message position among visible AX texts identify a
    /// visible message while it remains on screen. A UID is kept in memory per
    /// target/position and replaced only when the observed text changes.
    fn message_envelope(target_id: &str, body: &SecretBytes, uid: &str) -> Envelope {
        Envelope::new(
            CONNECTOR_ID,
            target_id,
            format!("visible-{uid}"),
            "visible-conversation",
            MessageKind::Text,
            body.len(),
            None,
            Vec::new(),
        )
    }

    fn message_view(body: &SecretBytes, uid: &str) -> MessageView {
        MessageView {
            envelope: Envelope::new(
                CONNECTOR_ID,
                "visible-conversation",
                format!("visible-{uid}"),
                "visible-conversation",
                MessageKind::Text,
                body.len(),
                None,
                Vec::new(),
            ),
            text: Some(String::from_utf8_lossy(body.as_bytes()).into_owned()),
        }
    }

    fn visible_targets(observation: &UiObservation) -> Vec<DesktopConversation> {
        let mut targets: Vec<_> = observation
            .conversations
            .iter()
            .map(|target| DesktopConversation {
                target_id: target.target_id.clone(),
                label: Some(target.label.clone()),
            })
            .collect();
        targets.sort_by(|left, right| left.target_id.cmp(&right.target_id));
        targets.dedup_by(|left, right| left.target_id == right.target_id);
        targets
    }
}

#[async_trait]
impl EventSource for WeChatDesktopChannel {
    fn id(&self) -> &str {
        CONNECTOR_ID
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut stop = self.stop.subscribe();
        loop {
            if *stop.borrow() {
                return None;
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return None;
                    }
                }
                _ = tokio::time::sleep(self.config.poll_interval()) => {}
            }
            // AX observation walks the whole tree and blocks until WeChat
            // answers; keep it off the runtime worker driving the pump.
            let ui = Arc::clone(&self.ui);
            let connected = Arc::clone(&self.connected);
            let last_state = Arc::clone(&self.last_state);
            let observation = match tokio::task::spawn_blocking(move || {
                Self::observe_with(ui.as_ref(), &connected, &last_state)
            })
            .await
            {
                Ok(observation) => observation,
                Err(_) => return None,
            };
            if observation.state != DesktopConnectorState::Ready {
                continue;
            }
            let Some(active) = observation.active.as_ref() else {
                continue;
            };
            for (index, body) in active.messages.iter().enumerate() {
                // The id is stable while the same text remains in the same
                // visible slot, so polling does not redeliver it. It is an
                // opaque in-memory UUID, not a hash of the body.
                let uid = {
                    let mut uids = self.uids.lock().unwrap();
                    uids.uid_for(
                        (active.target_id.clone(), index),
                        emo_core::hash_bytes(body.as_bytes()),
                    )
                };
                let envelope = Self::message_envelope(&active.target_id, body, &uid);
                let is_new = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.insert(envelope.message_id.clone())
                };
                if is_new {
                    return Some(InboundMessage::new(envelope, body.clone()));
                }
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for WeChatDesktopChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        // AX calls block until WeChat responds and the verification loop
        // intentionally sleeps while waiting for the composer to settle.
        // Keep the whole sequence on the blocking pool so a send cannot pin a
        // runtime worker and stall the daemon's accept loop.
        let ui = Arc::clone(&self.ui);
        let connected = Arc::clone(&self.connected);
        let last_state = Arc::clone(&self.last_state);
        let allowed = self.config.allows_target(conversation_id);
        let target_id = conversation_id.to_owned();
        let body = text.clone();
        let result = tokio::task::spawn_blocking(move || {
            Self::send_verified(
                ui.as_ref(),
                &connected,
                &last_state,
                allowed,
                &target_id,
                &body,
            )
        })
        .await;
        match result {
            Ok(Ok(sent)) => Ok(sent),
            Ok(Err(failure)) => Err(emo_core::EmoError::Desktop {
                state: failure.state,
                reason: failure.reason,
            }),
            Err(_) => Err(emo_core::EmoError::Desktop {
                state: DesktopConnectorState::Error,
                reason: DesktopReasonCode::InternalError,
            }),
        }
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        Err(emo_core::EmoError::DesktopUnsupported)
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> emo_core::EmoResult<u64> {
        Err(emo_core::EmoError::DesktopUnsupported)
    }
}

impl DesktopConnector for WeChatDesktopChannel {
    fn id(&self) -> &str {
        CONNECTOR_ID
    }

    fn status(&self) -> emo_core::DesktopStatus {
        let observation = self.observe();
        let stable_identity = observation
            .conversations
            .iter()
            .any(|target| target.identity.is_some());
        status_from(
            CONNECTOR_ID,
            &observation,
            self.config.send_allowlist_configured() && stable_identity,
        )
    }

    fn list_visible_conversations(&self) -> Result<Vec<DesktopConversation>, DesktopFailure> {
        let observation = self.observe();
        Self::require_ready(&observation)?;
        Ok(Self::visible_targets(&observation))
    }

    fn read_visible_conversation(&self) -> Result<DesktopConversationView, DesktopFailure> {
        let observation = self.observe();
        Self::require_ready(&observation)?;
        let active = Self::active_conversation(&observation)?;
        let messages = active
            .messages
            .iter()
            .map(|body| Self::message_view(body, "read"))
            .collect();
        Ok(DesktopConversationView {
            target_id: active.target_id.clone(),
            label: Some(active.label.clone()),
            messages,
        })
    }

    fn send_text_verified(
        &self,
        target_id: &str,
        text: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        WeChatDesktopChannel::send_text_verified(self, target_id, text)
    }
}

/// Synchronous verified-send implementation.
impl WeChatDesktopChannel {
    fn send_text_verified(
        &self,
        target_id: &str,
        body: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        Self::send_verified(
            self.ui.as_ref(),
            self.connected.as_ref(),
            self.last_state.as_ref(),
            self.config.allows_target(target_id),
            target_id,
            body,
        )
    }

    /// Synchronous, fail-closed verified send. Every accessibility call here
    /// blocks until WeChat answers, so async callers must run it on the
    /// blocking pool instead of a runtime worker.
    fn send_verified(
        ui: &dyn DesktopUi,
        connected: &AtomicBool,
        last_state: &Mutex<Option<(DesktopConnectorState, DesktopReasonCode)>>,
        allowed: bool,
        target_id: &str,
        body: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        if !allowed {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendTargetNotAllowed,
            ));
        }
        if body.is_empty() || body.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::InternalError,
            ));
        }
        std::str::from_utf8(body.as_bytes()).map_err(|_| {
            DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::InternalError,
            )
        })?;

        let observation = Self::observe_with(ui, connected, last_state);
        Self::require_ready(&observation)?;
        Self::verify_active_target(&observation, target_id)?;
        let active = Self::active_conversation(&observation)?;
        if active.identity.is_none() {
            // A display label can be spoofed. Without a client-supplied
            // identity that a lookalike cannot copy, sending is unsafe.
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::UnstableTargetIdentity,
            ));
        }
        if !active.send_control_available {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::SendControlUnavailable,
            ));
        }
        if !active.draft.is_empty() && active.draft.as_bytes() != body.as_bytes() {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DraftNotEmpty,
            ));
        }

        ui.set_draft(target_id, body)?;
        let mut observed_exact = false;
        for _ in 0..DRAFT_SETTLE_ATTEMPTS {
            let current = Self::observe_with(ui, connected, last_state);
            Self::require_ready(&current)?;
            if Self::verify_active_target(&current, target_id).is_err() {
                break;
            }
            let active = Self::active_conversation(&current)?;
            if active.draft.as_bytes() == body.as_bytes() {
                observed_exact = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if !observed_exact {
            Self::clear_draft_best_effort(ui, target_id);
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DraftMismatch,
            ));
        }

        ui.click_send(target_id, body)?;
        for _ in 0..SEND_SETTLE_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(100));
            let current = Self::observe_with(ui, connected, last_state);
            if current.state != DesktopConnectorState::Ready {
                return Err(DesktopFailure::new(
                    DesktopConnectorState::Error,
                    DesktopReasonCode::SendUnverified,
                ));
            }
            Self::verify_active_target(&current, target_id)?;
            let active = Self::active_conversation(&current)?;
            if active.draft.is_empty() {
                let timestamp = now_unix_ms();
                let serial = SEND_COUNTER.fetch_add(1, Ordering::Relaxed);
                return Ok(SentRef {
                    channel: CONNECTOR_ID.into(),
                    conversation_id: target_id.to_owned(),
                    message_id: format!("desktop-{}-{}", process_nonce(), serial),
                    timestamp,
                    size: body.len(),
                });
            }
        }
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendUnverified,
        ))
    }
}

#[async_trait]
impl Channel for WeChatDesktopChannel {
    fn info(&self) -> ChannelInfo {
        let status = self.status();
        ChannelInfo {
            id: CONNECTOR_ID.into(),
            display_name: "个人微信".into(),
            connected: status.state == DesktopConnectorState::Ready,
            can_send_text: status.capabilities.send_text,
            can_send_file: false,
            can_download: false,
        }
    }

    async fn connect(&self) -> emo_core::EmoResult<()> {
        // No network. Verify and report the current state without failing
        // daemon startup when macOS is locked or permission is missing.
        let status = self.status();
        tracing::info!(
            connector = CONNECTOR_ID,
            state = ?status.state,
            reason = ?status.reason,
            version = status.app_version.as_deref().unwrap_or("unknown"),
            "personal WeChat desktop connector initialized"
        );
        Ok(())
    }

    fn desktop_connector(&self) -> Option<&dyn DesktopConnector> {
        Some(self)
    }
}
