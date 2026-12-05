use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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

pub const CONNECTOR_ID: &str = "wechat-desktop";
const SEEN_CAPACITY: usize = 512;
const DRAFT_SETTLE_ATTEMPTS: usize = 8;
const SEND_SETTLE_ATTEMPTS: usize = 25;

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
    connected: AtomicBool,
    stop: watch::Sender<bool>,
    seen: Mutex<SeenIds>,
    last_state: Mutex<Option<(DesktopConnectorState, DesktopReasonCode)>>,
}

impl WeChatDesktopChannel {
    pub fn new(config: WeChatDesktopConfig, ui: Arc<dyn DesktopUi>) -> Arc<Self> {
        Arc::new(Self {
            config,
            ui,
            connected: AtomicBool::new(false),
            stop: watch::channel(false).0,
            seen: Mutex::new(SeenIds::new()),
            last_state: Mutex::new(None),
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
        let observation = self.ui.observe();
        if matches!(observation.state, DesktopConnectorState::Ready) {
            self.connected.store(true, Ordering::SeqCst);
        } else {
            self.connected.store(false, Ordering::SeqCst);
        }
        let mut last = self.last_state.lock().unwrap();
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

    fn require_ready(&self, observation: &UiObservation) -> Result<(), DesktopFailure> {
        if observation.state == DesktopConnectorState::Ready {
            Ok(())
        } else {
            Err(observation.failure())
        }
    }

    fn active_conversation<'a>(
        &self,
        observation: &'a UiObservation,
    ) -> Result<&'a VisibleConversation, DesktopFailure> {
        observation.active.as_ref().ok_or(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::NoActiveConversation,
        ))
    }

    fn verify_active_target(
        &self,
        observation: &UiObservation,
        target_id: &str,
    ) -> Result<(), DesktopFailure> {
        let active = self.active_conversation(observation)?;
        if active.target_id != target_id {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        Ok(())
    }

    fn clear_draft_best_effort(&self, target_id: &str) {
        // The implementation re-checks the active target before writing, so a
        // user who switched conversations keeps their own draft.
        let _ = self.ui.clear_draft(target_id);
    }

    fn message_envelope(target_id: &str, index: usize, body: &SecretBytes) -> Envelope {
        let mut material = Vec::with_capacity(target_id.len() + body.len() + 8);
        material.extend_from_slice(target_id.as_bytes());
        material.extend_from_slice(body.as_bytes());
        material.extend_from_slice(&index.to_le_bytes());
        let hash = emo_core::hash_bytes(&material);
        let message_id = format!("visible-{}-{}", &hash[..24], index);
        Envelope::new(
            CONNECTOR_ID,
            target_id,
            message_id,
            "visible-conversation",
            MessageKind::Text,
            body.len(),
            None,
            Vec::new(),
        )
    }

    fn message_view(target_id: &str, index: usize, body: &SecretBytes) -> MessageView {
        MessageView {
            envelope: Self::message_envelope(target_id, index, body),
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
            let observation = self.observe();
            if observation.state != DesktopConnectorState::Ready {
                continue;
            }
            let Some(active) = observation.active.as_ref() else {
                continue;
            };
            for (index, body) in active.messages.iter().enumerate() {
                let envelope = Self::message_envelope(&active.target_id, index, body);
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
        self.send_text_verified(conversation_id, text)
            .map_err(|failure| emo_core::EmoError::Desktop {
                state: failure.state,
                reason: failure.reason,
            })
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
        self.require_ready(&observation)?;
        Ok(Self::visible_targets(&observation))
    }

    fn read_visible_conversation(&self) -> Result<DesktopConversationView, DesktopFailure> {
        let observation = self.observe();
        self.require_ready(&observation)?;
        let active = self.active_conversation(&observation)?;
        let messages = active
            .messages
            .iter()
            .enumerate()
            .map(|(index, body)| Self::message_view(&active.target_id, index, body))
            .collect();
        Ok(DesktopConversationView {
            target_id: active.target_id.clone(),
            label: Some(active.label.clone()),
            messages,
        })
    }

    /// The caller must already have the requested conversation active. This
    /// method writes the exact body into the composer, re-reads it, checks the
    /// active target again, and asks the UI layer to re-verify target and
    /// draft inside the same accessibility snapshot that supplies the send
    /// button. Any mismatch fails closed before send, and an unverified
    /// post-send state is reported as an error. Targets without a stable
    /// client identity are rejected even when their label is allowlisted.
    fn send_text_verified(
        &self,
        target_id: &str,
        body: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        if !self.config.allows_target(target_id) {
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

        let observation = self.observe();
        self.require_ready(&observation)?;
        self.verify_active_target(&observation, target_id)?;
        let active = self.active_conversation(&observation)?;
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

        self.ui.set_draft(target_id, body)?;
        let mut observed_exact = false;
        for _ in 0..DRAFT_SETTLE_ATTEMPTS {
            let current = self.observe();
            self.require_ready(&current)?;
            if self.verify_active_target(&current, target_id).is_err() {
                break;
            }
            let active = self.active_conversation(&current)?;
            if active.draft.as_bytes() == body.as_bytes() {
                observed_exact = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if !observed_exact {
            self.clear_draft_best_effort(target_id);
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DraftMismatch,
            ));
        }

        self.ui.click_send(target_id, body)?;
        for _ in 0..SEND_SETTLE_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(100));
            let current = self.observe();
            if current.state != DesktopConnectorState::Ready {
                return Err(DesktopFailure::new(
                    DesktopConnectorState::Error,
                    DesktopReasonCode::SendUnverified,
                ));
            }
            self.verify_active_target(&current, target_id)?;
            let active = self.active_conversation(&current)?;
            if active.draft.is_empty() {
                let timestamp = now_unix_ms();
                let mut material = Vec::with_capacity(body.len() + 16);
                material.extend_from_slice(body.as_bytes());
                material.extend_from_slice(&timestamp.to_le_bytes());
                let hash = emo_core::hash_bytes(&material);
                return Ok(SentRef {
                    channel: CONNECTOR_ID.into(),
                    conversation_id: target_id.to_owned(),
                    message_id: format!("desktop-{}", &hash[..24]),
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
            display_name: "Personal WeChat desktop (opt-in accessibility)".into(),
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
