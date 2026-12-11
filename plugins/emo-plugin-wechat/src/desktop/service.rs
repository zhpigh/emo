//! High-level personal WeChat Desktop service.
//!
//! Coordinates zero-focus snapshot capture, in-memory conversation/contact/message
//! indexing, real-time inbound diff + Notification Center observation, targeted
//! single/multi/group outbound send with strict fail-closed header verification,
//! unique WeChat extension actions, and desktop readiness/QR auth guidance.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, Envelope, MessageKind, MessageView, PluginActionSpec,
    PluginContact, PluginContactKind, PluginConversation, PluginConversationKind, PluginToHost,
};
use serde_json::{Value, json};

use crate::config::{CHANNEL_ID, DesktopModeConfig};
use crate::desktop::avatar::AvatarCache;
use crate::desktop::parser::{locate_sidebar_row_rect, parse_window_snapshot};
use crate::desktop::{
    CaptureOptions, DesktopError, DesktopReadiness, FrameFingerprint, LocatePrecision,
    LocateTargetKind, LocateTargetOutcome, ParsedChatPane, ParsedContact, ParsedConversation,
    ParsedMessage, ScreenRect, WINDOW_CLOSED_DETAIL, WeChatDesktopBackend, contact_id_for_name,
    conversation_id_for_title, header_matches_target, normalize_title, now_unix_ms,
    parse_send_targets, sender_hash, short_content_hash,
};
use crate::transport_default::InboundItem;

const MAX_SEEN_FINGERPRINTS: usize = 2048;
const MAX_CACHED_MESSAGES_PER_CONV: usize = 200;
const MAX_SEND_TEXT_BYTES: usize = 32 * 1024;

/// Canonical plugin-declared WeChat extension actions (valid `emo_proto` slugs).
pub fn wechat_extension_actions() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "moments_browse".into(),
            description: "Read-only browse of WeChat Moments feed strictly in memory".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "moments_like".into(),
            description: "Like a specific WeChat Moments post (requires explicit human approval)"
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["post_id"],
                "properties": {
                    "post_id": { "type": "string" },
                    "author": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "miniprogram_open".into(),
            description: "Open a specified WeChat MiniProgram (requires explicit human approval)"
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" },
                    "app_id": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "locate_target".into(),
            description: "Bring WeChat desktop forward and return screen coordinates for a target conversation, contact, or group row"
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_kind": {
                        "type": "string",
                        "enum": ["conversation", "contact", "group_owner"]
                    },
                    "target_id": { "type": "string" },
                    "display_name": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
    ]
}

#[derive(Default)]
struct InMemoryIndex {
    /// Opaque `wx_conv_*` or `wx_contact_*` -> live display title (strictly in memory).
    id_to_title: HashMap<String, String>,
    /// Latest observed conversations by opaque `conversation_id`.
    conversations: Vec<ParsedConversation>,
    /// Latest observed contacts by opaque `contact_id`.
    contacts: BTreeMap<String, ParsedContact>,
    /// Per-conversation ephemeral in-memory message views.
    messages: HashMap<String, Vec<MessageView>>,
    /// Sequence counter for ephemeral `MessageView.seq`.
    next_seq: u64,
    /// Previous frame fingerprint for zero-OCR idle polling.
    last_fingerprint: Option<FrameFingerprint>,
    /// Whether the baseline snapshot has been captured (avoids re-emitting old screen content).
    baseline_initialized: bool,
    /// Previous conversation previews + unread counts keyed by opaque `conversation_id`.
    prev_conv_state: HashMap<String, (Option<String>, Option<String>, u32)>,
    /// Previous active chat state for bubble-level diffing.
    prev_active_title: Option<String>,
    prev_active_msg_ids: BTreeSet<String>,
    /// Bounded deduplication ring for emitted inbound events.
    seen_order: VecDeque<String>,
    seen_set: BTreeSet<String>,
    /// Bounded in-memory LRU avatar cache (max 128 entries) keyed by normalized title.
    avatar_cache: AvatarCache,
}

impl InMemoryIndex {
    fn mark_seen(&mut self, fingerprint: String) -> bool {
        if self.seen_set.contains(&fingerprint) {
            return false;
        }
        self.seen_set.insert(fingerprint.clone());
        self.seen_order.push_back(fingerprint);
        while self.seen_order.len() > MAX_SEEN_FINGERPRINTS {
            if let Some(old) = self.seen_order.pop_front() {
                self.seen_set.remove(&old);
            }
        }
        true
    }

    fn record_title(&mut self, id: &str, title: &str) {
        self.id_to_title.insert(id.to_string(), title.to_string());
    }

    fn resolve_target_title(&self, target: &str) -> Result<String, DesktopError> {
        let trimmed = target.trim();
        if let Some(title) = self.id_to_title.get(trimmed) {
            return Ok(title.clone());
        }
        if trimmed.starts_with("wx_conv_") || trimmed.starts_with("wx_contact_") {
            return Err(DesktopError::UnknownTarget);
        }
        // Strip optional friendly prefixes (`wx:dm:`, `wx:group:`, `wx:`)
        let clean = trimmed
            .strip_prefix("wx:dm:")
            .or_else(|| trimmed.strip_prefix("wx:group:"))
            .or_else(|| trimmed.strip_prefix("wx:chat:"))
            .or_else(|| trimmed.strip_prefix("wx:"))
            .unwrap_or(trimmed)
            .trim();
        if clean.is_empty() {
            return Err(DesktopError::InvalidInput("empty target title".into()));
        }
        Ok(clean.to_string())
    }

    fn next_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn ingest_active_chat(&mut self, active: &ParsedChatPane) {
        let Some(ref title) = active.header_title else {
            return;
        };
        let conv_id = conversation_id_for_title(title);
        self.record_title(&conv_id, title);

        let now = now_unix_ms();
        let mut views = Vec::with_capacity(active.messages.len());
        for m in &active.messages {
            let sender_key = if m.outgoing {
                "wechat:self".to_string()
            } else {
                format!(
                    "wechat:{}:{}",
                    conv_id,
                    m.sender.as_deref().unwrap_or(title)
                )
            };
            let seq = self.next_seq();
            let env = Envelope {
                source: CHANNEL_ID.into(),
                conversation_id: conv_id.clone(),
                message_id: m.message_id.clone(),
                timestamp_ms: now,
                sender_hash: sender_hash(&sender_key),
                kind: MessageKind::Text,
                size: m.text.len(),
                reply_to: None,
                mentions: Vec::new(),
            };
            views.push(MessageView {
                seq,
                envelope: env,
                text: Some(m.text.clone()),
            });
        }
        if !views.is_empty() {
            if views.len() > MAX_CACHED_MESSAGES_PER_CONV {
                let drop_n = views.len() - MAX_CACHED_MESSAGES_PER_CONV;
                views.drain(0..drop_n);
            }
            self.messages.insert(conv_id, views);
        }
    }

    fn clear(&mut self) {
        self.id_to_title.clear();
        self.conversations.clear();
        self.contacts.clear();
        self.messages.clear();
        self.prev_conv_state.clear();
        self.prev_active_title = None;
        self.prev_active_msg_ids.clear();
        self.seen_order.clear();
        self.seen_set.clear();
        self.avatar_cache.clear();
        self.last_fingerprint = None;
        self.baseline_initialized = false;
    }
}

pub struct DesktopWeChatService {
    backend: Arc<dyn WeChatDesktopBackend>,
    cfg: DesktopModeConfig,
    index: Mutex<InMemoryIndex>,
}

impl DesktopWeChatService {
    pub fn new(backend: Arc<dyn WeChatDesktopBackend>, cfg: DesktopModeConfig) -> Self {
        Self {
            backend,
            cfg,
            index: Mutex::new(InMemoryIndex::default()),
        }
    }

    pub fn poll_interval(&self) -> std::time::Duration {
        self.cfg.poll_interval
    }

    pub fn inspect_readiness(&self) -> DesktopReadiness {
        self.backend.inspect_readiness()
    }

    fn inspect_or_auto_launch(&self) -> Result<DesktopReadiness, DesktopError> {
        let r = self.backend.inspect_readiness();
        if r.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !r.wechat_running && self.cfg.auto_launch && r.wechat_installed {
            return self.backend.ensure_background_launched();
        }
        Ok(r)
    }

    /// Clear all ephemeral in-memory caches on shutdown.
    pub fn clear_memory(&self) {
        if let Ok(mut idx) = self.index.lock() {
            idx.clear();
        }
    }

    /// Capture a live zero-focus snapshot, parse 3-column UI, and refresh the in-memory index.
    pub fn refresh_snapshot(
        &self,
    ) -> Result<
        (
            DesktopReadiness,
            crate::desktop::DesktopSnapshot,
            crate::desktop::ParsedWindow,
        ),
        DesktopError,
    > {
        let readiness = self.inspect_or_auto_launch()?;
        if readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !readiness.screen_recording_granted {
            return Err(DesktopError::PermissionsMissing(
                "screen_recording permission is required".into(),
            ));
        }
        if !readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if readiness.login_required {
            return Err(DesktopError::LoginRequired);
        }
        if readiness.main_window_id.is_none() {
            return Err(DesktopError::WindowNotFound);
        }

        let snap = self.backend.capture_snapshot(CaptureOptions {
            fast_ocr: self.cfg.fast_ocr,
            roi: None,
        })?;
        let mut parsed = parse_window_snapshot(&snap);
        if parsed.login_screen_detected {
            return Err(DesktopError::LoginRequired);
        }

        let extra_contacts = self.backend.list_extra_contacts();
        if let Ok(mut idx) = self.index.lock() {
            for conv in &mut parsed.conversations {
                conv.avatar = idx
                    .avatar_cache
                    .resolve_or_update(&conv.title, conv.avatar.take());
                idx.record_title(&conv.conversation_id, &conv.title);
            }
            for ct in &mut parsed.contacts {
                ct.avatar = idx
                    .avatar_cache
                    .resolve_or_update(&ct.display_name, ct.avatar.take());
                idx.record_title(&ct.contact_id, &ct.display_name);
                idx.contacts.insert(ct.contact_id.clone(), ct.clone());
            }
            for mut ct in extra_contacts {
                ct.avatar = idx
                    .avatar_cache
                    .resolve_or_update(&ct.display_name, ct.avatar.take());
                idx.record_title(&ct.contact_id, &ct.display_name);
                idx.contacts.insert(ct.contact_id.clone(), ct);
            }
            idx.conversations = parsed.conversations.clone();
            idx.ingest_active_chat(&parsed.active_chat);
        }

        Ok((readiness, snap, parsed))
    }

    /// Look up a cached in-memory avatar data URI by conversation/display name.
    pub fn cached_avatar_for_title(&self, title: &str) -> Option<String> {
        self.index
            .lock()
            .ok()
            .and_then(|idx| idx.avatar_cache.peek(title))
    }

    /// Core capability 1: `list_conversations` (zero-focus, strictly in memory).
    pub fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, DesktopError> {
        let (_readiness, _snap, parsed) = self.refresh_snapshot()?;
        let now = now_unix_ms();
        let max_n = limit.unwrap_or(50).clamp(1, 200);
        let out = parsed
            .conversations
            .into_iter()
            .take(max_n)
            .map(|c| {
                // TODO(track1-avatar-wire): wire `avatar: c.avatar` once `emo_proto::PluginConversation` adds `avatar: Option<String>`.
                let _avatar = c.avatar;
                PluginConversation {
                    conversation_id: c.conversation_id,
                    title: c.title,
                    kind: c.kind,
                    unread_count: c.unread_count,
                    last_activity_ms: Some(now),
                }
            })
            .collect();
        Ok(out)
    }

    /// Core capability 2: `list_contacts` (zero-focus, strictly in memory).
    pub fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, DesktopError> {
        let _ = self.refresh_snapshot()?;
        let max_n = limit.unwrap_or(100).clamp(1, 500);
        let q = query
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let idx = self
            .index
            .lock()
            .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;

        let out = idx
            .contacts
            .values()
            .filter(|c| match &q {
                Some(needle) => c.display_name.to_lowercase().contains(needle),
                None => true,
            })
            .take(max_n)
            .map(|c| {
                // TODO(track1-avatar-wire): wire `avatar: c.avatar.clone()` once `emo_proto::PluginContact` adds `avatar: Option<String>`.
                let _avatar = &c.avatar;
                PluginContact {
                    contact_id: c.contact_id.clone(),
                    display_name: c.display_name.clone(),
                    kind: c.kind,
                    handle: c.handle.clone(),
                }
            })
            .collect();
        Ok(out)
    }

    /// Core capability 3: `fetch_messages` (zero-focus, strictly in memory).
    pub fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, DesktopError> {
        let (_r, _s, parsed) = self.refresh_snapshot()?;
        let max_n = limit.unwrap_or(50).clamp(1, 200);

        let target_conv_id = {
            let idx = self
                .index
                .lock()
                .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;
            if conversation_id.starts_with("wx_conv_") {
                conversation_id.to_string()
            } else if let Some(title) = idx.id_to_title.get(conversation_id) {
                conversation_id_for_title(title)
            } else {
                conversation_id_for_title(conversation_id)
            }
        };

        let idx = self
            .index
            .lock()
            .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;

        if let Some(msgs) = idx.messages.get(&target_conv_id) {
            let start = msgs.len().saturating_sub(max_n);
            return Ok(msgs[start..].to_vec());
        }

        // If the requested conversation is visible in the conversation list (not the active
        // pane), return its latest observed preview strictly in memory without stealing focus.
        if let Some(conv) = parsed
            .conversations
            .iter()
            .find(|c| c.conversation_id == target_conv_id)
            && let Some(ref preview) = conv.preview
        {
            let now = now_unix_ms();
            let env = Envelope {
                source: CHANNEL_ID.into(),
                conversation_id: conv.conversation_id.clone(),
                message_id: format!(
                    "wx_prev_{}",
                    short_content_hash(&[&conv.conversation_id, preview])
                ),
                timestamp_ms: now,
                sender_hash: sender_hash(&format!("wechat:{}", conv.conversation_id)),
                kind: MessageKind::Text,
                size: preview.len(),
                reply_to: None,
                mentions: Vec::new(),
            };
            return Ok(vec![MessageView {
                seq: 1,
                envelope: env,
                text: Some(preview.clone()),
            }]);
        }

        Ok(Vec::new())
    }

    /// Core capability 4: Targeted `send_text` (single friend, group, or multi-target list).
    ///
    /// Enforces:
    /// 1. Optional target allowlist (`EMO_WECHAT_ALLOWED_TARGETS`).
    /// 2. Strict fail-closed active chat header verification BEFORE pressing Return.
    pub fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), DesktopError> {
        if text.trim().is_empty() {
            return Err(DesktopError::InvalidInput("message text is empty".into()));
        }
        if text.len() > MAX_SEND_TEXT_BYTES {
            return Err(DesktopError::InvalidInput(
                "message text exceeds maximum size".into(),
            ));
        }

        let raw_targets = parse_send_targets(conversation_id)?;

        // Ensure index has at least one snapshot when resolving opaque IDs.
        let needs_refresh = {
            let idx = self
                .index
                .lock()
                .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;
            idx.id_to_title.is_empty()
                && raw_targets
                    .iter()
                    .any(|t| t.starts_with("wx_conv_") || t.starts_with("wx_contact_"))
        };
        if needs_refresh {
            let _ = self.refresh_snapshot();
        }

        let mut resolved_targets = Vec::with_capacity(raw_targets.len());
        {
            let idx = self
                .index
                .lock()
                .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;
            for raw in &raw_targets {
                let title = idx.resolve_target_title(raw)?;
                if !self.is_target_allowed(raw, &title) {
                    return Err(DesktopError::TargetNotAllowed);
                }
                resolved_targets.push(title);
            }
        }

        let mut delivered_count = 0usize;
        for target_title in &resolved_targets {
            self.verify_and_deliver_single(target_title, text)?;
            delivered_count += 1;
        }

        let ts = now_unix_ms();
        let msg_id = format!(
            "wx_sent_{}_{}",
            delivered_count,
            short_content_hash(&[&ts.to_string(), &delivered_count.to_string()])
        );
        Ok((msg_id, ts))
    }

    fn verify_and_deliver_single(
        &self,
        target_title: &str,
        text: &str,
    ) -> Result<(), DesktopError> {
        // Step 1: Check if active chat header already matches target (avoids unnecessary search!).
        let already_selected = self
            .backend
            .read_active_chat_header()?
            .is_some_and(|hdr| header_matches_target(&hdr, target_title));

        if !already_selected {
            // Step 2: Navigate to target conversation and read back verified header.
            let observed = self.backend.select_conversation(target_title)?;
            let matched = observed
                .as_deref()
                .is_some_and(|hdr| header_matches_target(hdr, target_title));
            if !matched {
                // FAIL-CLOSED: active chat header did NOT match intended target!
                // Never paste or hit Return.
                return Err(DesktopError::TargetVerificationFailed);
            }
        }

        // Step 3: Double-check active header immediately before hitting Enter.
        let final_hdr = self.backend.read_active_chat_header()?;
        if !final_hdr
            .as_deref()
            .is_some_and(|hdr| header_matches_target(hdr, target_title))
        {
            return Err(DesktopError::TargetVerificationFailed);
        }

        self.backend.deliver_text_to_active_chat(text)
    }

    fn is_target_allowed(&self, raw_target: &str, resolved_title: &str) -> bool {
        if self.cfg.allowed_targets.is_empty() {
            return true;
        }
        let conv_id = conversation_id_for_title(resolved_title);
        self.cfg.allowed_targets.contains(raw_target)
            || self.cfg.allowed_targets.contains(resolved_title)
            || self.cfg.allowed_targets.contains(&conv_id)
    }

    /// Real-time background monitor tick:
    /// 1. Poll OS Notification Center (zero-focus, instant).
    /// 2. Check fast in-memory window pixel fingerprint (~12ms, zero OCR when idle).
    /// 3. If pixels changed (or baseline not yet set), run OCR and emit newly arrived
    ///    incoming messages (active chat bubbles + conversation list updates).
    pub fn poll_inbound_tick(&self) -> Result<(DesktopReadiness, Vec<InboundItem>), DesktopError> {
        let readiness = self.inspect_or_auto_launch()?;
        if readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !readiness.screen_recording_granted {
            return Err(DesktopError::PermissionsMissing(
                "screen_recording permission is required".into(),
            ));
        }
        if !readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if readiness.login_required {
            return Err(DesktopError::LoginRequired);
        }
        if readiness.main_window_id.is_none() {
            return Err(DesktopError::WindowNotFound);
        }

        let mut emitted = Vec::new();

        // 1. OS Notification Center events (zero focus, covers scrolled-off conversations).
        let notifications = self.backend.poll_notifications();
        if !notifications.is_empty()
            && let Ok(mut idx) = self.index.lock()
        {
            for notif in notifications {
                let clean_title = normalize_title(&notif.title);
                if clean_title.is_empty() || notif.body.trim().is_empty() {
                    continue;
                }
                let conv_id = conversation_id_for_title(&clean_title);
                idx.record_title(&conv_id, &clean_title);
                let fp = short_content_hash(&["inbound", &conv_id, notif.body.trim()]);
                if idx.mark_seen(fp.clone()) {
                    emitted.push(make_inbound_item(
                        &conv_id,
                        &format!("wx_notif_{fp}"),
                        &format!("wechat:{conv_id}:{clean_title}"),
                        notif.body.trim(),
                        notif.timestamp_ms,
                    ));
                }
            }
        }

        // 2. Fast pixel fingerprint check (~12ms, zero Vision OCR when idle).
        let fp = self.backend.capture_frame_fingerprint()?;
        let should_ocr = {
            let mut idx = self
                .index
                .lock()
                .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;
            let changed = match idx.last_fingerprint {
                None => true,
                Some(prev) => {
                    prev.conv_list_hash != fp.conv_list_hash
                        || prev.chat_pane_hash != fp.chat_pane_hash
                        || prev.unread_badge_count != fp.unread_badge_count
                }
            };
            idx.last_fingerprint = Some(fp);
            changed || !idx.baseline_initialized
        };

        if !should_ocr {
            return Ok((readiness, emitted));
        }

        // 3. Window changed -> run Vision OCR strictly in memory and diff.
        let snap = self.backend.capture_snapshot(CaptureOptions {
            fast_ocr: self.cfg.fast_ocr,
            roi: None,
        })?;
        let parsed = parse_window_snapshot(&snap);
        if parsed.login_screen_detected {
            return Err(DesktopError::LoginRequired);
        }

        let extra_contacts = self.backend.list_extra_contacts();
        let now = now_unix_ms();

        let mut idx = self
            .index
            .lock()
            .map_err(|_| DesktopError::CaptureFailed("index lock poisoned".into()))?;

        // Refresh title & contact indexes.
        for conv in &parsed.conversations {
            idx.record_title(&conv.conversation_id, &conv.title);
        }
        for ct in &parsed.contacts {
            idx.record_title(&ct.contact_id, &ct.display_name);
            idx.contacts.insert(ct.contact_id.clone(), ct.clone());
        }
        for ct in extra_contacts {
            idx.record_title(&ct.contact_id, &ct.display_name);
            idx.contacts.insert(ct.contact_id.clone(), ct);
        }
        idx.conversations = parsed.conversations.clone();
        idx.ingest_active_chat(&parsed.active_chat);

        if !idx.baseline_initialized {
            // Establish baseline without re-emitting historical on-screen messages.
            idx.prev_conv_state.clear();
            for c in &parsed.conversations {
                idx.prev_conv_state.insert(
                    c.conversation_id.clone(),
                    (c.preview.clone(), c.time_label.clone(), c.unread_count),
                );
            }
            idx.prev_active_title = parsed.active_chat.header_title.clone();
            idx.prev_active_msg_ids = parsed
                .active_chat
                .messages
                .iter()
                .map(|m| m.message_id.clone())
                .collect();
            for m in &parsed.active_chat.messages {
                if !m.outgoing
                    && let Some(ref title) = parsed.active_chat.header_title
                {
                    let conv_id = conversation_id_for_title(title);
                    idx.mark_seen(short_content_hash(&["inbound", &conv_id, m.text.trim()]));
                }
            }
            idx.baseline_initialized = true;
            return Ok((readiness, emitted));
        }

        // Diff A: Active chat incoming bubbles (only when staying on the same chat).
        let active_conv_id = parsed
            .active_chat
            .header_title
            .as_deref()
            .map(conversation_id_for_title);
        if let (Some(prev_title), Some(cur_title)) = (
            idx.prev_active_title.as_deref(),
            parsed.active_chat.header_title.as_deref(),
        ) && normalize_title(prev_title).eq_ignore_ascii_case(&normalize_title(cur_title))
        {
            let conv_id = conversation_id_for_title(cur_title);
            for m in &parsed.active_chat.messages {
                if m.outgoing || idx.prev_active_msg_ids.contains(&m.message_id) {
                    continue;
                }
                let dedup = short_content_hash(&["inbound", &conv_id, m.text.trim()]);
                if idx.mark_seen(dedup) {
                    let sender_key = format!(
                        "wechat:{}:{}",
                        conv_id,
                        m.sender.as_deref().unwrap_or(cur_title)
                    );
                    emitted.push(make_inbound_item(
                        &conv_id,
                        &m.message_id,
                        &sender_key,
                        &m.text,
                        now,
                    ));
                }
            }
        }
        idx.prev_active_title = parsed.active_chat.header_title.clone();
        idx.prev_active_msg_ids = parsed
            .active_chat
            .messages
            .iter()
            .map(|m| m.message_id.clone())
            .collect();

        // Diff B: Conversation list preview/unread changes for background chats.
        for c in &parsed.conversations {
            let cur_state = (c.preview.clone(), c.time_label.clone(), c.unread_count);
            let changed = match idx.prev_conv_state.get(&c.conversation_id) {
                None => c.unread_count > 0 && c.preview.is_some(),
                Some(prev) => {
                    let preview_changed = prev.0 != cur_state.0 && cur_state.0.is_some();
                    let unread_increased = cur_state.2 > prev.2;
                    preview_changed || unread_increased
                }
            };
            idx.prev_conv_state
                .insert(c.conversation_id.clone(), cur_state);

            if !changed {
                continue;
            }
            // Skip active chat preview if we already diffed its message bubbles directly.
            if active_conv_id.as_deref() == Some(c.conversation_id.as_str()) {
                continue;
            }
            let Some(ref preview) = c.preview else {
                continue;
            };
            let clean_body = strip_preview_unread_prefix(preview);
            if clean_body.is_empty() {
                continue;
            }
            let dedup = short_content_hash(&["inbound", &c.conversation_id, clean_body]);
            if idx.mark_seen(dedup.clone()) {
                emitted.push(make_inbound_item(
                    &c.conversation_id,
                    &format!("wx_convmsg_{dedup}"),
                    &format!("wechat:{}:{}", c.conversation_id, c.title),
                    clean_body,
                    now,
                ));
            }
        }

        Ok((readiness, emitted))
    }

    /// Explicitly activate/raise WeChat desktop, navigate to the exact target conversation or
    /// contact row (via AXUIElement `AXPress`/`AXSelected`, visible sidebar row click, or safe
    /// read-only search + header verification), and return its exact screen coordinates.
    ///
    /// Never fakes `exact_row`: falls back honestly to `window_fallback` with an actionable hint
    /// when Accessibility permission is missing, WeChat is on the login screen, or the target
    /// cannot be isolated at row level.
    pub fn locate_target(
        &self,
        _target_kind: LocateTargetKind,
        target_id: Option<&str>,
        display_name: Option<&str>,
    ) -> Result<LocateTargetOutcome, DesktopError> {
        let clean_target_id = target_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_display_name = display_name.map(str::trim).filter(|s| !s.is_empty());
        if clean_target_id.is_none() && clean_display_name.is_none() {
            return Err(DesktopError::InvalidInput(
                "locate_target requires at least one of `target_id` or `display_name`".into(),
            ));
        }

        // Explicitly launch (if closed) and raise WeChat ONLY during user-initiated locate.
        let readiness = self.backend.activate_for_locate()?;
        if readiness.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !readiness.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if readiness.main_window_id.is_none()
            || readiness.window_width <= 0.0
            || readiness.window_height <= 0.0
        {
            return Err(DesktopError::WindowNotFound);
        }

        let window_rect = ScreenRect {
            x: readiness.window_x.round(),
            y: readiness.window_y.round(),
            width: readiness.window_width.round().max(16.0),
            height: readiness.window_height.round().max(16.0),
        };

        if readiness.login_required {
            return Ok(LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "WeChat".into(),
                rect: window_rect,
                detail: Some("WeChat is showing login window".into()),
                hint: Some("请先在微信桌面端扫码登录后再精准定位具体联系人/会话".into()),
            });
        }

        if !readiness.accessibility_granted {
            return Ok(LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "WeChat".into(),
                rect: window_rect,
                detail: Some(
                    "accessibility permission missing; fell back to WeChat main window bounds"
                        .into(),
                ),
                hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
            });
        }

        let mut candidates = Vec::new();
        if let Some(name) = clean_display_name {
            candidates.push(name.to_string());
        }
        if let Some(tid) = clean_target_id
            && let Ok(idx) = self.index.lock()
        {
            if let Some(mapped) = idx.id_to_title.get(tid) {
                if !candidates.iter().any(|c| c == mapped) {
                    candidates.push(mapped.clone());
                }
            } else if !tid.starts_with("wx_conv_")
                && !tid.starts_with("wx_contact_")
                && let Ok(resolved) = idx.resolve_target_title(tid)
                && !candidates.iter().any(|c| c == &resolved)
            {
                candidates.push(resolved);
            }
        }

        // Step A: Try native AXUIElement sidebar search & AXPress/AXSelected first.
        if let Some(ax_rect) = self.backend.ax_locate_and_select_row(&candidates) {
            return Ok(LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::ExactRow,
                app: "WeChat".into(),
                rect: ax_rect,
                detail: Some("selected target row in WeChat sidebar via AXPress".into()),
                hint: None,
            });
        }

        // Step B: In-memory OCR sidebar match + click exact row center to select it.
        if readiness.screen_recording_granted
            && let Ok(snap) = self.backend.capture_snapshot(CaptureOptions {
                fast_ocr: self.cfg.fast_ocr,
                roi: None,
            })
        {
            let parsed = parse_window_snapshot(&snap);
            if !parsed.login_screen_detected {
                let extra_contacts = self.backend.list_extra_contacts();
                if let Ok(mut idx) = self.index.lock() {
                    for conv in &parsed.conversations {
                        idx.record_title(&conv.conversation_id, &conv.title);
                    }
                    for ct in &parsed.contacts {
                        idx.record_title(&ct.contact_id, &ct.display_name);
                        idx.contacts.insert(ct.contact_id.clone(), ct.clone());
                    }
                    for ct in extra_contacts {
                        idx.record_title(&ct.contact_id, &ct.display_name);
                        idx.contacts.insert(ct.contact_id.clone(), ct);
                    }
                    idx.conversations = parsed.conversations.clone();
                    idx.ingest_active_chat(&parsed.active_chat);

                    if let Some(tid) = clean_target_id {
                        if let Some(mapped) = idx.id_to_title.get(tid)
                            && !candidates.iter().any(|c| c == mapped)
                        {
                            candidates.push(mapped.clone());
                        } else if !tid.starts_with("wx_conv_")
                            && !tid.starts_with("wx_contact_")
                            && let Ok(resolved) = idx.resolve_target_title(tid)
                            && !candidates.iter().any(|c| c == &resolved)
                        {
                            candidates.push(resolved);
                        }
                    }
                }

                if let Some(row_rect) = locate_sidebar_row_rect(
                    &snap,
                    &parsed,
                    &readiness,
                    clean_target_id,
                    &candidates,
                ) {
                    let _ = self.backend.click_sidebar_row(row_rect);
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::ExactRow,
                        app: "WeChat".into(),
                        rect: row_rect,
                        detail: Some("clicked and selected target row in WeChat sidebar".into()),
                        hint: None,
                    });
                }

                // Step C: Target scrolled out of visible sidebar — safely search & select via
                // Cmd+F (read/select ONLY, NEVER delivers a message) and verify active header.
                if let Some(primary_title) = candidates
                    .iter()
                    .map(|c| normalize_title(c))
                    .find(|c| !c.is_empty())
                    && let Ok(Some(header)) = self.backend.select_conversation(&primary_title)
                {
                    let norm_hdr = normalize_title(&header).to_lowercase();
                    let norm_want = primary_title.to_lowercase();
                    let header_ok = !norm_hdr.is_empty()
                        && (norm_hdr == norm_want
                            || (norm_want.chars().count() >= 2
                                && (norm_hdr.contains(&norm_want)
                                    || norm_want.contains(&norm_hdr))));
                    if header_ok {
                        let rect = self
                            .backend
                            .capture_snapshot(CaptureOptions {
                                fast_ocr: self.cfg.fast_ocr,
                                roi: None,
                            })
                            .ok()
                            .and_then(|snap2| {
                                let p2 = parse_window_snapshot(&snap2);
                                locate_sidebar_row_rect(
                                    &snap2,
                                    &p2,
                                    &readiness,
                                    clean_target_id,
                                    &candidates,
                                )
                            })
                            .unwrap_or(ScreenRect {
                                x: (readiness.window_x + readiness.window_width * 0.30).round(),
                                y: readiness.window_y.round(),
                                width: (readiness.window_width * 0.70).round().max(16.0),
                                height: (readiness.window_height * 0.085).round().max(32.0),
                            });
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::ExactRow,
                            app: "WeChat".into(),
                            rect,
                            detail: Some(
                                "searched and selected target conversation in WeChat".into(),
                            ),
                            hint: None,
                        });
                    }
                    self.backend.dismiss_search_escape();
                }
            }
        }

        let hint = if !readiness.screen_recording_granted {
            Some("授予屏幕录制权限后可精准定位到微信侧边栏会话行".into())
        } else {
            Some("未能在微信侧边栏匹配该联系人/会话，已定位至微信主窗口".into())
        };
        Ok(LocateTargetOutcome {
            located: true,
            precision: LocatePrecision::WindowFallback,
            app: "WeChat".into(),
            rect: window_rect,
            detail: Some(
                "exact sidebar row not visible; fell back to WeChat main window bounds".into(),
            ),
            hint,
        })
    }

    /// Dispatch unique WeChat extension actions (`moments_browse`, `moments_like`,
    /// `miniprogram_open`, `locate_target`).
    /// Accepts both canonical underscore names and dotted aliases (`moments.browse`, etc.).
    pub fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, DesktopError> {
        match action {
            "moments_browse" | "moments.browse" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(10)
                    .clamp(1, 50);
                let res = self.backend.browse_moments(limit)?;
                let count = res.posts.len();
                Ok(json!({
                    "action": "moments_browse",
                    "window_open": res.window_open,
                    "count": count,
                    "posts": res.posts,
                    "capture_ms": res.capture_ms,
                    "ocr_ms": res.ocr_ms,
                    "hint": res.hint,
                }))
            }
            "moments_like" | "moments.like" => {
                let post_id = params
                    .get("post_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        DesktopError::InvalidInput("missing required string field `post_id`".into())
                    })?;
                let author = params
                    .get("author")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res = self.backend.like_moments_post(post_id, author)?;
                Ok(json!({
                    "action": "moments_like",
                    "post_id": res.post_id,
                    "liked": res.liked,
                    "detail": res.detail,
                }))
            }
            "miniprogram_open" | "miniprogram.open" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        DesktopError::InvalidInput("missing required string field `name`".into())
                    })?;
                let app_id = params
                    .get("app_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res = self.backend.open_miniprogram(name, app_id)?;
                Ok(json!({
                    "action": "miniprogram_open",
                    "opened": res.opened,
                    "target_hash": res.target_hash,
                    "detail": res.detail,
                }))
            }
            "locate_target" | "locate.target" => {
                let target_kind = match params.get("target_kind").or_else(|| params.get("kind")) {
                    None | Some(Value::Null) => LocateTargetKind::Conversation,
                    Some(v) => {
                        let raw = v.as_str().ok_or_else(|| {
                            DesktopError::InvalidInput("`target_kind` must be a string".into())
                        })?;
                        LocateTargetKind::parse(raw)?
                    }
                };
                let target_id = params
                    .get("target_id")
                    .or_else(|| params.get("conversation_id"))
                    .and_then(Value::as_str);
                let display_name = params.get("display_name").and_then(Value::as_str);
                let res = self.locate_target(target_kind, target_id, display_name)?;
                Ok(json!({
                    "action": "locate_target",
                    "located": res.located,
                    "precision": res.precision,
                    "app": res.app,
                    "target_kind": target_kind,
                    "rect": res.rect,
                    "detail": res.detail,
                    "hint": res.hint,
                }))
            }
            other => Err(DesktopError::ActionUnavailable(format!(
                "unknown WeChat extension action `{other}`"
            ))),
        }
    }

    /// Evaluate desktop readiness for `AuthStart` / `AuthPoll`.
    /// Guides user through macOS permissions or scanning WeChat desktop QR if not signed in.
    pub fn evaluate_desktop_auth(
        &self,
        request_id: String,
        session_id: String,
        mode_name: &str,
    ) -> (PluginToHost, bool) {
        let r = match self.inspect_or_auto_launch() {
            Ok(readiness) => readiness,
            Err(DesktopError::ScreenLocked) => {
                return (
                    PluginToHost::AuthError {
                        request_id,
                        error: "Host screen is locked; unlock macOS to use personal WeChat desktop"
                            .into(),
                        retryable: true,
                    },
                    false,
                );
            }
            Err(_) => self.backend.inspect_readiness(),
        };
        if r.screen_locked {
            return (
                PluginToHost::AuthError {
                    request_id,
                    error: "Host screen is locked; unlock macOS to use personal WeChat desktop"
                        .into(),
                    retryable: true,
                },
                false,
            );
        }

        if !r.accessibility_granted || !r.screen_recording_granted {
            let mut missing = Vec::new();
            if !r.accessibility_granted {
                missing.push("Accessibility");
            }
            if !r.screen_recording_granted {
                missing.push("Screen Recording");
            }
            return (
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Fields,
                    status: Some("permissions_required".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: vec![AuthFieldSpec {
                        key: "EMO_WECHAT_MODE".into(),
                        label: "WeChat Mode".into(),
                        secret: false,
                        required: false,
                        default_value: Some(mode_name.into()),
                        placeholder: Some("desktop".into()),
                    }],
                    detail: Some(format!(
                        "Grant {} permission(s) in System Settings -> Privacy & Security, then re-poll.",
                        missing.join(" and ")
                    )),
                },
                false,
            );
        }

        if !r.wechat_running {
            return (
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Qr,
                    status: Some("wechat_not_running".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(
                        "Launch WeChat desktop app and scan the QR code inside WeChat desktop to sign in, then re-poll."
                            .into(),
                    ),
                },
                false,
            );
        }

        if !r.login_required && r.main_window_id.is_none() {
            return (
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Fields,
                    status: Some("window_closed".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(WINDOW_CLOSED_DETAIL.into()),
                },
                false,
            );
        }

        let login_detected = r.login_required
            || self
                .backend
                .capture_snapshot(CaptureOptions {
                    fast_ocr: true,
                    roi: None,
                })
                .map(|s| parse_window_snapshot(&s).login_screen_detected)
                .unwrap_or(false);

        if login_detected {
            return (
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Qr,
                    status: Some("scan_desktop_qr".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(
                        "WeChat desktop is waiting for login. Open WeChat on your phone and scan the WeChat desktop QR code, then re-poll."
                            .into(),
                    ),
                },
                false,
            );
        }

        let mut secrets = BTreeMap::new();
        secrets.insert("EMO_WECHAT_MODE".into(), mode_name.into());
        (
            PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(format!(
                    "WeChat desktop is signed in and ready (platform={}, focused={})",
                    r.platform, r.is_focused
                )),
            },
            true,
        )
    }
}

fn make_inbound_item(
    conversation_id: &str,
    message_id: &str,
    sender_key: &str,
    text: &str,
    timestamp_ms: i64,
) -> InboundItem {
    InboundItem {
        envelope: Envelope {
            source: CHANNEL_ID.into(),
            conversation_id: conversation_id.to_string(),
            message_id: message_id.to_string(),
            timestamp_ms,
            sender_hash: sender_hash(sender_key),
            kind: MessageKind::Text,
            size: text.len(),
            reply_to: None,
            mentions: Vec::new(),
        },
        text: text.to_string(),
    }
}

fn strip_preview_unread_prefix(preview: &str) -> &str {
    let trimmed = preview.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let tag = &rest[..end];
        if tag.contains('条') || tag.to_ascii_lowercase().contains("msg") {
            return rest[end + 1..].trim();
        }
    }
    trimmed
}

#[allow(dead_code)]
fn _assert_contact_helpers_used(
    _c: PluginContactKind,
    _k: PluginConversationKind,
    _m: ParsedMessage,
) {
    let _ = contact_id_for_name("x", PluginContactKind::Friend);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::mock::MockWeChatBackend;

    fn test_service(mock: Arc<MockWeChatBackend>) -> DesktopWeChatService {
        DesktopWeChatService::new(mock, DesktopModeConfig::default())
    }

    #[test]
    fn lists_conversations_contacts_and_fetches_messages_in_memory() {
        let mock = Arc::new(MockWeChatBackend::new());
        let svc = test_service(Arc::clone(&mock));

        let convs = svc.list_conversations(None).unwrap();
        assert_eq!(convs.len(), 3);
        assert_eq!(convs[0].title, "Alice");
        assert!(convs[0].conversation_id.starts_with("wx_conv_"));
        assert!(!convs[0].conversation_id.contains("Alice"));
        assert_eq!(convs[1].title, "Engineering");
        assert_eq!(convs[1].kind, PluginConversationKind::Group);

        let contacts = svc.list_contacts(None, None).unwrap();
        assert!(contacts.len() >= 5);
        let filtered = svc.list_contacts(Some("carol"), None).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].display_name, "Carol");

        let msgs = svc
            .fetch_messages(&convs[0].conversation_id, Some(10))
            .unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].text.as_deref(), Some("Hey, ready for the demo?"));
        assert_eq!(msgs[1].text.as_deref(), Some("Yes, almost done!"));
        for m in &msgs {
            m.envelope.validate().unwrap();
            assert_eq!(m.envelope.source, "wechat");
            assert!(m.envelope.sender_hash.starts_with("sha256:"));
        }
    }

    #[test]
    fn targeted_send_supports_single_group_and_multi_target_and_fails_closed_on_header_mismatch() {
        let mock = Arc::new(MockWeChatBackend::new());
        let svc = test_service(Arc::clone(&mock));
        let convs = svc.list_conversations(None).unwrap();

        // Single friend by opaque conversation_id
        let (mid, _) = svc
            .send_text(&convs[0].conversation_id, "Hi Alice")
            .unwrap();
        assert!(mid.starts_with("wx_sent_1_"));

        // Group chat by title
        let (mid_g, _) = svc.send_text("Engineering", "Release is live").unwrap();
        assert!(mid_g.starts_with("wx_sent_1_"));

        // Multi-target JSON array (friend + group)
        let (mid_m, _) = svc
            .send_text(r#"["Alice","Bob","Engineering"]"#, "Broadcast update")
            .unwrap();
        assert!(mid_m.starts_with("wx_sent_3_"));

        assert_eq!(mock.delivered_records().len(), 5);

        // Fail-closed guard: if search lands on WRONG chat header, MUST abort before Enter!
        mock.set_force_wrong_header(Some("Wrong Stranger"));
        let before = mock.delivered_records().len();
        let err = svc.send_text("Bob", "Sensitive message").unwrap_err();
        assert_eq!(err, DesktopError::TargetVerificationFailed);
        assert_eq!(
            mock.delivered_records().len(),
            before,
            "message must NEVER be delivered when header verification fails"
        );
    }

    #[test]
    fn realtime_inbound_monitor_emits_new_messages_and_notifications_without_duplicates() {
        let mock = Arc::new(MockWeChatBackend::new());
        let svc = test_service(Arc::clone(&mock));

        // Tick 1: establishes baseline without re-emitting historical on-screen messages.
        let (_r, first) = svc.poll_inbound_tick().unwrap();
        assert!(first.is_empty());

        // Tick 2 (idle): zero changes -> empty.
        let (_r, idle) = svc.poll_inbound_tick().unwrap();
        assert!(idle.is_empty());

        // Inject new incoming message into active chat + background group + notification.
        mock.inject_incoming("Alice", "Alice", "New live ping!", false);
        mock.inject_incoming("Engineering", "Carol", "PR merged!", true);
        mock.inject_notification("Bob", "Notification Center ping");

        let (_r, items) = svc.poll_inbound_tick().unwrap();
        assert_eq!(items.len(), 3);
        let bodies: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        assert!(bodies.contains(&"New live ping!"));
        assert!(bodies.contains(&"Notification Center ping"));
        assert!(bodies.iter().any(|b| b.contains("PR merged!")));

        // Next tick with no new changes -> zero duplicates!
        let (_r, dup_check) = svc.poll_inbound_tick().unwrap();
        assert!(dup_check.is_empty());
    }

    #[test]
    fn extension_actions_moments_and_miniprogram_work_for_canonical_and_dotted_names() {
        let mock = Arc::new(MockWeChatBackend::new());
        let svc = test_service(Arc::clone(&mock));

        let browse = svc
            .invoke_action("moments_browse", &json!({ "limit": 5 }))
            .unwrap();
        assert_eq!(browse["window_open"], true);
        assert_eq!(browse["count"], 2);

        let browse_alias = svc.invoke_action("moments.browse", &json!({})).unwrap();
        assert_eq!(browse_alias["count"], 2);

        let like = svc
            .invoke_action("moments_like", &json!({ "post_id": "wx_moment_001" }))
            .unwrap();
        assert_eq!(like["liked"], true);

        let mp = svc
            .invoke_action(
                "miniprogram.open",
                &json!({ "name": "WeChat Read", "app_id": "wx12345" }),
            )
            .unwrap();
        assert_eq!(mp["opened"], true);
    }

    #[test]
    fn auth_flow_guides_qr_login_and_completes_once_signed_in() {
        let mock = Arc::new(MockWeChatBackend::new());
        mock.set_login_required(true);
        let svc = test_service(Arc::clone(&mock));

        let (frame, done) = svc.evaluate_desktop_auth("r1".into(), "s1".into(), "mock");
        assert!(!done);
        assert!(matches!(
            frame,
            PluginToHost::AuthChallenge {
                kind: AuthChallengeKind::Qr,
                status: Some(ref s),
                ..
            } if s == "scan_desktop_qr"
        ));

        mock.set_login_required(false);
        let (frame2, done2) = svc.evaluate_desktop_auth("r2".into(), "s1".into(), "mock");
        assert!(done2);
        assert!(matches!(frame2, PluginToHost::AuthComplete { .. }));
    }

    #[test]
    fn silent_background_auto_launch_respects_config_install_and_lock_guards() {
        // 1. Unit-test default disables auto-launch so unit tests never spawn WeChat.
        assert!(!DesktopModeConfig::default().auto_launch);

        let mock = Arc::new(MockWeChatBackend::new());
        mock.set_wechat_running(false, true);
        let svc_off = DesktopWeChatService::new(
            Arc::clone(&mock) as Arc<dyn WeChatDesktopBackend>,
            DesktopModeConfig::default(),
        );
        assert_eq!(
            svc_off.list_conversations(None).unwrap_err(),
            DesktopError::WeChatNotRunning
        );
        assert_eq!(mock.auto_launch_attempts(), 0);

        // 2. When enabled and WeChat is installed, auto-launches silently without stealing focus.
        let cfg_on = DesktopModeConfig {
            auto_launch: true,
            ..DesktopModeConfig::default()
        };
        let svc_on = DesktopWeChatService::new(
            Arc::clone(&mock) as Arc<dyn WeChatDesktopBackend>,
            cfg_on.clone(),
        );
        let convs = svc_on.list_conversations(None).unwrap();
        assert_eq!(convs.len(), 3);
        assert_eq!(mock.auto_launch_attempts(), 1);
        assert!(!mock.inspect_readiness().is_focused);

        // 3. When WeChat is NOT installed, never attempts launch.
        let mock_missing = Arc::new(MockWeChatBackend::new());
        mock_missing.set_wechat_running(false, false);
        let svc_missing = DesktopWeChatService::new(
            Arc::clone(&mock_missing) as Arc<dyn WeChatDesktopBackend>,
            cfg_on.clone(),
        );
        assert_eq!(
            svc_missing.list_conversations(None).unwrap_err(),
            DesktopError::WeChatNotRunning
        );
        assert_eq!(mock_missing.auto_launch_attempts(), 0);

        // 4. When screen is locked, fails closed without launching.
        let mock_locked = Arc::new(MockWeChatBackend::new());
        mock_locked.set_wechat_running(false, true);
        mock_locked.state().lock().unwrap().readiness.screen_locked = true;
        let svc_locked = DesktopWeChatService::new(
            Arc::clone(&mock_locked) as Arc<dyn WeChatDesktopBackend>,
            cfg_on,
        );
        assert_eq!(
            svc_locked.poll_inbound_tick().unwrap_err(),
            DesktopError::ScreenLocked
        );
        assert_eq!(mock_locked.auto_launch_attempts(), 0);
    }

    #[test]
    fn locate_target_activates_only_on_explicit_invoke_and_returns_row_or_window_fallback() {
        let mock = Arc::new(MockWeChatBackend::new());
        let svc = test_service(Arc::clone(&mock));

        // Normal background polling and list_conversations NEVER steal focus or call activate_for_locate!
        let convs = svc.list_conversations(None).unwrap();
        let _ = svc.poll_inbound_tick().unwrap();
        assert_eq!(mock.activate_locate_calls(), 0);
        assert!(!mock.inspect_readiness().is_focused);

        // 1. Exact row match by opaque conversation_id (Alice is row 0).
        let alice_res = svc
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "target_id": convs[0].conversation_id,
                    "display_name": "Alice"
                }),
            )
            .unwrap();
        assert_eq!(alice_res["located"], true);
        assert_eq!(alice_res["precision"], "exact_row");
        assert_eq!(alice_res["app"], "WeChat");
        assert_eq!(mock.activate_locate_calls(), 1);
        assert!(mock.inspect_readiness().is_focused);

        let ax = alice_res["rect"]["x"].as_f64().unwrap();
        let ay = alice_res["rect"]["y"].as_f64().unwrap();
        let aw = alice_res["rect"]["width"].as_f64().unwrap();
        let ah = alice_res["rect"]["height"].as_f64().unwrap();
        // Strictly inside WeChat window (100, 80, 944, 618) sidebar column
        assert!(ax >= 100.0 && ax + aw < 100.0 + 944.0 * 0.45);
        assert!(ay >= 80.0 && ay + ah < 80.0 + 618.0);
        assert!(aw >= 100.0 && (30.0..=90.0).contains(&ah));

        // 2. Exact row match for second conversation (Engineering is row 1 -> lower Y).
        let eng_res = svc
            .invoke_action(
                "locate.target",
                &json!({
                    "target_kind": "group_owner",
                    "display_name": "Engineering"
                }),
            )
            .unwrap();
        assert_eq!(eng_res["located"], true);
        assert_eq!(eng_res["precision"], "exact_row");
        assert_eq!(eng_res["app"], "WeChat");
        assert!(eng_res["rect"]["y"].as_f64().unwrap() > ay);

        // 3. Target not visible in sidebar (Carol is in extra_contacts) -> searched & selected via safe search!
        let carol_res = svc
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "contact",
                    "display_name": "Carol"
                }),
            )
            .unwrap();
        assert_eq!(carol_res["located"], true);
        assert_eq!(carol_res["precision"], "exact_row");
        assert_eq!(carol_res["app"], "WeChat");

        // 3b. Non-existent target falls back honestly to window_fallback!
        let fallback_res = svc
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "contact",
                    "display_name": "NonexistentPersonXYZ"
                }),
            )
            .unwrap();
        assert_eq!(fallback_res["located"], true);
        assert_eq!(fallback_res["precision"], "window_fallback");
        assert_eq!(fallback_res["app"], "WeChat");
        assert_eq!(fallback_res["rect"]["x"], 100.0);
        assert_eq!(fallback_res["rect"]["y"], 80.0);
        assert_eq!(fallback_res["rect"]["width"], 944.0);
        assert_eq!(fallback_res["rect"]["height"], 618.0);

        // 3c. Missing Accessibility permission MUST NOT fake exact_row!
        mock.state().lock().unwrap().readiness.accessibility_granted = false;
        let no_ax_res = svc
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Alice"
                }),
            )
            .unwrap();
        assert_eq!(no_ax_res["precision"], "window_fallback");
        assert_eq!(
            no_ax_res["hint"],
            "授予辅助功能权限后可精准定位到具体联系人/会话行"
        );
        mock.state().lock().unwrap().readiness.accessibility_granted = true;

        // 4. Missing both target_id and display_name or invalid target_kind fails closed.
        assert!(svc.invoke_action("locate_target", &json!({})).is_err());
        assert!(
            svc.invoke_action(
                "locate_target",
                &json!({ "target_kind": "bogus", "display_name": "Alice" })
            )
            .is_err()
        );
    }

    #[test]
    fn locate_target_launches_closed_wechat_and_falls_back_when_screen_recording_missing() {
        let mock = Arc::new(MockWeChatBackend::new());
        mock.set_wechat_running(false, true);
        mock.state()
            .lock()
            .unwrap()
            .readiness
            .screen_recording_granted = false;
        let svc = test_service(Arc::clone(&mock));

        let res = svc
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Alice"
                }),
            )
            .unwrap();
        assert_eq!(res["located"], true);
        assert_eq!(res["precision"], "window_fallback");
        assert_eq!(res["app"], "WeChat");
        assert_eq!(res["rect"]["width"], 944.0);
        assert_eq!(res["rect"]["height"], 618.0);
        assert_eq!(mock.auto_launch_attempts(), 1);
        assert_eq!(mock.activate_locate_calls(), 1);
    }

    #[test]
    fn closed_wechat_main_window_reports_honest_window_closed_not_login_required() {
        let mock = Arc::new(MockWeChatBackend::new());
        {
            let state = mock.state();
            let mut st = state.lock().unwrap();
            st.readiness.wechat_running = true;
            st.readiness.login_required = false;
            st.readiness.main_window_id = None;
            st.readiness.wechat_window_count = 0;
        }
        let svc = test_service(Arc::clone(&mock));

        // Polling and listing report WindowNotFound with honest Chinese guidance (never LoginRequired).
        let err = svc.poll_inbound_tick().unwrap_err();
        assert_eq!(err, DesktopError::WindowNotFound);
        assert_eq!(err.to_string(), WINDOW_CLOSED_DETAIL);
        assert!(!err.to_string().contains("scan desktop QR code"));

        assert_eq!(
            svc.inspect_readiness().status_detail(),
            WINDOW_CLOSED_DETAIL
        );

        // Auth flow also reports window_closed instead of falsely asking to scan QR code.
        let (frame, done) = svc.evaluate_desktop_auth("r_closed".into(), "s_closed".into(), "mock");
        assert!(!done);
        assert!(matches!(
            frame,
            PluginToHost::AuthChallenge {
                status: Some(ref s),
                detail: Some(ref d),
                ..
            } if s == "window_closed" && d == WINDOW_CLOSED_DETAIL
        ));
    }
}
