use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelReadiness, ChannelSender, DesktopConnector,
    DesktopConnectorState, DesktopConversation, DesktopConversationView, DesktopFailure,
    DesktopReasonCode, Envelope, EventSource, InboundMessage, MessageKind, MessageView,
    SecretBytes, SentRef, now_unix_ms,
};
use tokio::sync::watch;

use crate::config::WeChatDesktopConfig;
use crate::model::{DesktopUi, UiObservation, VisibleConversation, status_from};

pub const CONNECTOR_ID: &str = "wechat";
// AX can detect the official client, but this project has no authorized-host
// evidence that visible AX text is a reliable inbound stream. Production
// connectors therefore remain detection-only.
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

const VISIBLE_MESSAGE_CAPACITY: usize = 512;

/// One opaque, process-local id for a visible message. Bodies stay in memory
/// only; no body-derived value is logged or persisted.
struct VisibleMessage {
    message_id: String,
    is_new: bool,
    emitted: bool,
}

struct VisibleId {
    message_id: String,
    is_new: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfirmationState {
    Pending,
    Confirmed,
    Diverged,
}

/// Bounded, reorder-aware dedupe over the visible AX text window. AX exposes
/// no stable message ids, so when the cap is reached this process stops
/// emitting new inbound events instead of guessing whether a reappearing body
/// is new. Read views continue to receive stable opaque ids for visible text.
struct VisibleMessages {
    entries: VecDeque<VisibleMessage>,
    previous: Vec<(String, (usize, SecretBytes))>,
    delivered_ids: HashSet<String>,
    closed: bool,
}

impl VisibleMessages {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            previous: Vec::new(),
            delivered_ids: std::collections::HashSet::new(),
            closed: false,
        }
    }

    fn ids_for(&mut self, bodies: &[SecretBytes]) -> Vec<VisibleId> {
        let mut ids = Vec::with_capacity(bodies.len());
        let previous = self.previous.clone();
        let mut current = Vec::with_capacity(bodies.len());
        for (index, body) in bodies.iter().enumerate() {
            let occurrence = bodies[..index]
                .iter()
                .filter(|prior| prior.as_bytes() == body.as_bytes())
                .count();
            let key = (occurrence, body.clone());
            let existing = previous
                .iter()
                .rev()
                .find(|(_, old_key)| old_key.0 == key.0 && old_key.1.as_bytes() == key.1.as_bytes())
                .map(|(id, _)| id.clone());
            let (message_id, is_new) = match existing {
                Some(id) => {
                    let is_new = !self.delivered_ids.contains(&id);
                    (id, is_new)
                }
                None => {
                    let id = format!(
                        "visible-{}-{}",
                        process_nonce(),
                        SEND_COUNTER.fetch_add(1, Ordering::Relaxed)
                    );
                    self.entries.push_back(VisibleMessage {
                        message_id: id.clone(),
                        is_new: true,
                        emitted: false,
                    });
                    while self.entries.len() > VISIBLE_MESSAGE_CAPACITY {
                        self.entries.pop_front();
                        self.closed = true;
                    }
                    (id, !self.closed)
                }
            };
            if !is_new {
                self.delivered_ids.insert(message_id.clone());
            }
            current.push((message_id.clone(), key));
            ids.push(VisibleId { message_id, is_new });
        }
        self.previous = current;
        ids
    }

    fn next_pending(&mut self, current: &[VisibleId]) -> Option<String> {
        let id = current.iter().find(|id| id.is_new)?.message_id.clone();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| entry.message_id == id)
        {
            entry.emitted = true;
            entry.is_new = false;
        }
        self.delivered_ids.insert(id.clone());
        Some(id)
    }
}

pub struct WeChatDesktopChannel {
    config: WeChatDesktopConfig,
    ui: Arc<dyn DesktopUi>,
    connected: Arc<AtomicBool>,
    stop: watch::Sender<bool>,
    operations_enabled: bool,
    /// Bounded in-memory ids for visible messages. No body-derived value is
    /// logged or persisted, and there is no second eviction window.
    messages: Mutex<VisibleMessages>,
    last_state: Arc<Mutex<Option<(DesktopConnectorState, DesktopReasonCode)>>>,
}

impl WeChatDesktopChannel {
    pub fn new(config: WeChatDesktopConfig, ui: Arc<dyn DesktopUi>) -> Arc<Self> {
        Self::new_with_operations(config, ui, false)
    }

    fn new_with_operations(
        config: WeChatDesktopConfig,
        ui: Arc<dyn DesktopUi>,
        operations_enabled: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            ui,
            connected: Arc::new(AtomicBool::new(false)),
            stop: watch::channel(false).0,
            operations_enabled,
            messages: Mutex::new(VisibleMessages::new()),
            last_state: Arc::new(Mutex::new(None)),
        })
    }

    /// Test seam: construct with an explicit fake UI. Synthetic observations
    /// exercise the verification protocol only and are not production evidence.
    #[doc(hidden)]
    pub fn with_ui(config: WeChatDesktopConfig, ui: Arc<dyn DesktopUi>) -> Arc<Self> {
        Self::new_with_operations(config, ui, true)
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

    fn require_operations(
        observation: &UiObservation,
        operations_enabled: bool,
    ) -> Result<(), DesktopFailure> {
        Self::require_ready(observation)?;
        if operations_enabled {
            Ok(())
        } else {
            Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DesktopOperationsPaused,
            ))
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

    /// Trim a display label without changing any other character. Labels are
    /// untrusted accessibility text; comparison is exact after this single
    /// normalization and is never case-folded, prefix-matched, or ranked.
    fn normalized_label(value: &str) -> Option<&str> {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Verify that the active conversation is exactly the requested target and
    /// that its display label names exactly one visible conversation. A
    /// duplicate label is always ambiguous, even when one row carries the
    /// requested id. When no caller label is available, the active label is
    /// used so duplicates still fail closed.
    fn verify_explicit_target(
        observation: &UiObservation,
        target_id: &str,
        expected_label: Option<&str>,
    ) -> Result<(), DesktopFailure> {
        // Name resolution comes first so a caller label that does not exist in
        // the visible list is reported as not found even though the active
        // conversation is some other, valid row. Legacy callers without a
        // label fall back to the active row's label for the same resolution.
        let label = match expected_label {
            Some(label) => Self::normalized_label(label),
            None => Self::normalized_label(&Self::active_conversation(observation)?.label),
        };
        let Some(label) = label else {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ExplicitTargetLabelRequired,
            ));
        };

        let mut matches = observation
            .conversations
            .iter()
            .filter(|target| target.label.trim() == label);
        let Some(only_match) = matches.next() else {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DesktopTargetNotFound,
            ));
        };
        if matches.next().is_some() {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DesktopTargetAmbiguous,
            ));
        }

        let active = Self::active_conversation(observation)?;
        if active.target_id != target_id || active.label.trim() != label {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        if only_match.target_id != target_id {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        Ok(())
    }

    /// Classify the visible message window after pressing send. AX exposes no
    /// typed outgoing flag, so the only local proof is an append-only tail
    /// delta whose body is byte-for-byte what this send wrote. Any reorder,
    /// eviction, or additional new message is not proof and fails closed.
    fn confirmation_state(
        before: &[SecretBytes],
        after: &[SecretBytes],
        body: &SecretBytes,
    ) -> ConfirmationState {
        if after.len() < before.len() {
            return ConfirmationState::Diverged;
        }
        if after.len() == before.len() {
            return if after
                .iter()
                .zip(before)
                .all(|(current, previous)| current.as_bytes() == previous.as_bytes())
            {
                ConfirmationState::Pending
            } else {
                ConfirmationState::Diverged
            };
        }
        let unchanged_prefix = after[..before.len()]
            .iter()
            .zip(before)
            .all(|(current, previous)| current.as_bytes() == previous.as_bytes());
        if after.len() == before.len() + 1
            && unchanged_prefix
            && after
                .last()
                .is_some_and(|last| last.as_bytes() == body.as_bytes())
        {
            ConfirmationState::Confirmed
        } else {
            ConfirmationState::Diverged
        }
    }

    /// A failure after the press is not a pre-press rejection. The message may
    /// already have been sent, so it gets its own stable reason and callers
    /// must never auto-retry it.
    fn send_confirmation_missing(state: DesktopConnectorState) -> DesktopFailure {
        DesktopFailure::new(state, DesktopReasonCode::SendConfirmationMissing)
    }

    fn clear_draft_best_effort(ui: &dyn DesktopUi, target_id: &str) {
        // The implementation re-checks the active target before writing, so a
        // user who switched conversations keeps their own draft.
        let _ = ui.clear_draft(target_id);
    }

    fn message_envelope(target_id: &str, body: &SecretBytes, message_id: &str) -> Envelope {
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

    fn message_view(target_id: &str, body: &SecretBytes, message_id: &str) -> MessageView {
        MessageView {
            envelope: Self::message_envelope(target_id, body, message_id),
            text: Some(String::from_utf8_lossy(body.as_bytes()).into_owned()),
            email: None,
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
        if !self.operations_enabled || !self.ui.polls_for_messages() {
            return None;
        }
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
            if !self.operations_enabled {
                return None;
            }
            let Some(active) = observation.active.as_ref() else {
                continue;
            };
            let (message_ids, pending) = {
                let mut messages = self.messages.lock().unwrap();
                let ids = messages.ids_for(&active.messages);
                let pending = messages.next_pending(&ids);
                (
                    ids.into_iter()
                        .map(|entry| entry.message_id)
                        .collect::<Vec<_>>(),
                    pending,
                )
            };
            let Some(message_id) = pending else {
                continue;
            };
            let Some(index) = message_ids.iter().position(|id| id == &message_id) else {
                continue;
            };
            let body = active.messages[index].clone();
            let envelope = Self::message_envelope(&active.target_id, &body, &message_id);
            return Some(InboundMessage::new(envelope, body));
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
        if !self.operations_enabled {
            return Err(emo_core::EmoError::Desktop {
                state: DesktopConnectorState::Error,
                reason: DesktopReasonCode::DesktopOperationsPaused,
            });
        }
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
                None,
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
        // Advertising send from any visible row would mislead callers when a
        // different, unidentifiable conversation is currently active.
        let stable_identity = observation
            .active
            .as_ref()
            .and_then(|active| active.identity.as_deref())
            .is_some_and(|identity| !identity.trim().is_empty());
        status_from(
            CONNECTOR_ID,
            &observation,
            self.config.send_allowlist_configured() && stable_identity,
            self.config.supported_version_prefix(),
            self.operations_enabled,
        )
    }

    fn list_visible_conversations(&self) -> Result<Vec<DesktopConversation>, DesktopFailure> {
        let observation = self.observe();
        Self::require_operations(&observation, self.operations_enabled)?;
        Ok(Self::visible_targets(&observation))
    }

    fn read_visible_conversation(&self) -> Result<DesktopConversationView, DesktopFailure> {
        let observation = self.observe();
        Self::require_operations(&observation, self.operations_enabled)?;
        let active = Self::active_conversation(&observation)?;
        let message_ids = {
            let mut messages = self.messages.lock().unwrap();
            messages.ids_for(&active.messages)
        };
        let messages = active
            .messages
            .iter()
            .zip(message_ids)
            .map(|(body, id)| Self::message_view(&active.target_id, body, &id.message_id))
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
        target_label: &str,
        text: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        self.send_text_verified_explicit(target_id, target_label, text)
    }
}

/// Synchronous verified-send implementation.
impl WeChatDesktopChannel {
    /// Local explicit-target entry point. This is intentionally independent of
    /// the shared CLI/daemon/IPC contract: the caller provides both the opaque
    /// target id and the exact display label it chose, and success is reported
    /// only after a new matching message bubble is observed.
    pub fn send_text_verified_explicit(
        &self,
        target_id: &str,
        target_label: &str,
        body: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure> {
        if !self.operations_enabled {
            return Err(DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DesktopOperationsPaused,
            ));
        }
        Self::send_verified(
            self.ui.as_ref(),
            self.connected.as_ref(),
            self.last_state.as_ref(),
            self.config.allows_target(target_id),
            target_id,
            Some(target_label),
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
        expected_label: Option<&str>,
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
        Self::verify_explicit_target(&observation, target_id, expected_label)?;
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
            if Self::verify_explicit_target(&current, target_id, expected_label).is_err() {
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

        let before = {
            let current = Self::observe_with(ui, connected, last_state);
            Self::require_ready(&current)?;
            Self::verify_explicit_target(&current, target_id, expected_label)?;
            Self::active_conversation(&current)?.messages.clone()
        };

        ui.click_send(target_id, body)?;
        // Every failure below happens after the press. It means "unconfirmed",
        // not "not sent"; callers must not auto-retry from this point.
        for _ in 0..SEND_SETTLE_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(100));
            let current = Self::observe_with(ui, connected, last_state);
            if current.state != DesktopConnectorState::Ready {
                // Losing permission, focus, or the unlocked session after the
                // press means this send cannot be confirmed.
                return Err(Self::send_confirmation_missing(current.state));
            }
            if Self::verify_explicit_target(&current, target_id, expected_label).is_err() {
                return Err(Self::send_confirmation_missing(
                    DesktopConnectorState::Error,
                ));
            }
            let active = Self::active_conversation(&current)
                .map_err(|_| Self::send_confirmation_missing(DesktopConnectorState::Error))?;
            match Self::confirmation_state(&before, &active.messages, body) {
                ConfirmationState::Confirmed if active.draft.is_empty() => {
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
                ConfirmationState::Confirmed | ConfirmationState::Pending => {}
                ConfirmationState::Diverged => {
                    return Err(Self::send_confirmation_missing(
                        DesktopConnectorState::Error,
                    ));
                }
            }
        }
        Err(Self::send_confirmation_missing(
            DesktopConnectorState::Error,
        ))
    }
}

#[async_trait]
impl Channel for WeChatDesktopChannel {
    fn info(&self) -> ChannelInfo {
        let status = self.status();
        let operations_paused = status.reason == DesktopReasonCode::DesktopOperationsPaused;
        ChannelInfo {
            id: CONNECTOR_ID.into(),
            display_name: "微信".into(),
            connected: status.state == DesktopConnectorState::Ready && !operations_paused,
            degraded: operations_paused,
            can_send_text: status.capabilities.send_text,
            can_send_file: false,
            can_download: false,
            readiness: operations_paused.then_some(ChannelReadiness::ImplementedButUnverified),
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
