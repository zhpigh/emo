//! Zero-disk-body bounded in-memory client store for emo mobile.
//!
//! Hard architectural invariants:
//! - ZERO message bodies, previews, approval drafts, or avatars are ever written to disk.
//! - All live messages, previews, avatars, and pending approval drafts live strictly inside
//!   bounded RAM ring buffers and are explicitly zeroized on eviction and `clear_memory()`.
//! - Only non-secret `PersistedDeviceMetadata` (device key ID, endpoint, public key
//!   fingerprint) is permitted to cross the persistence boundary.
//! - `wecom` ("企业微信") and `wechat` ("微信") remain strictly separate channel IDs and badges.

use crate::avatar::{sanitize_avatar_data_uri, sanitize_owner_name};
use crate::pairing::PersistedDeviceMetadata;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use thiserror::Error;
use zeroize::Zeroize;

/// Default hard memory caps for bounded mobile RAM usage.
pub const DEFAULT_MAX_ROSTER_ENTRIES: usize = 256;
pub const DEFAULT_MAX_MESSAGES_PER_CONVERSATION: usize = 200;
pub const DEFAULT_MAX_TOTAL_MESSAGES: usize = 2000;
pub const DEFAULT_MAX_APPROVALS: usize = 128;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateLimits {
    pub max_roster_entries: usize,
    pub max_messages_per_conversation: usize,
    pub max_total_messages: usize,
    pub max_approvals: usize,
}

impl Default for StateLimits {
    fn default() -> Self {
        Self {
            max_roster_entries: DEFAULT_MAX_ROSTER_ENTRIES,
            max_messages_per_conversation: DEFAULT_MAX_MESSAGES_PER_CONVERSATION,
            max_total_messages: DEFAULT_MAX_TOTAL_MESSAGES,
            max_approvals: DEFAULT_MAX_APPROVALS,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StateError {
    #[error("approval `{0}` not found")]
    ApprovalNotFound(String),
    #[error("approval `{0}` already decided ({1:?}); replay rejected")]
    ApprovalAlreadyDecided(String, ApprovalStatus),
    #[error("approval `{0}` body SHA-256 binding mismatch")]
    ApprovalBindingMismatch(String),
    #[error("expected_body_sha256 is required when approving `{0}`")]
    MissingBindingHash(String),
    #[error("metadata persistence I/O error: {0}")]
    MetadataIo(String),
}

/// Canonical channel display badge lookup.
/// Keeps `wecom` ("企业微信") and `wechat` ("微信") strictly separate.
pub fn canonical_channel_badge(channel_id: &str) -> String {
    match channel_id.trim().to_ascii_lowercase().as_str() {
        "wechat" => "微信".to_string(),
        "wecom" => "企业微信".to_string(),
        "feishu" => "飞书".to_string(),
        "dingtalk" => "钉钉".to_string(),
        "qq" => "QQ".to_string(),
        "telegram" => "Telegram".to_string(),
        "slack" => "Slack".to_string(),
        "whatsapp" => "WhatsApp".to_string(),
        "email" => "Email".to_string(),
        "loopback" => "Loopback".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "Unknown".to_string(),
    }
}

/// Compute lowercase hex SHA-256 digest of a UTF-8 message or approval body.
pub fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RosterSource {
    AiTakeover,
    Manual,
    Pinned,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RosterEntry {
    pub conversation_id: String,
    pub title: String,
    pub channel_id: String,
    pub channel_badge: String,
    pub source: RosterSource,
    pub ai_takeover: bool,
    pub active_actor_id: Option<String>,
    pub auto_surfaced: bool,
    pub unread_count: u32,
    pub pending_approvals: u32,
    pub last_activity_ms: u64,
    /// RAM-only ephemeral preview snippet; zeroized on eviction or `clear_memory()`.
    pub last_preview: Option<String>,
    /// Strictly in-memory validated `data:image/...;base64,...` URI (<= 32 KiB).
    /// NEVER persisted to disk; zeroized on overwrite, eviction, or `clear_memory()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Optional group/channel owner display name (RAM-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// Optional group/channel owner avatar data URI (<= 32 KiB, RAM-only).
    /// NEVER persisted to disk; zeroized on overwrite, eviction, or `clear_memory()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_avatar: Option<String>,
}

/// Canonical alias for an in-memory mobile conversation model (`RosterEntry`).
pub type MobileConversation = RosterEntry;

impl RosterEntry {
    fn sanitize_in_memory_media(&mut self) {
        self.avatar = self.avatar.as_deref().and_then(sanitize_avatar_data_uri);
        self.owner_name = self.owner_name.as_deref().and_then(sanitize_owner_name);
        self.owner_avatar = self
            .owner_avatar
            .as_deref()
            .and_then(sanitize_avatar_data_uri);
    }

    fn wipe_ram_sensitive(&mut self) {
        if let Some(ref mut preview) = self.last_preview {
            preview.zeroize();
        }
        self.last_preview = None;
        if let Some(ref mut avatar) = self.avatar {
            avatar.zeroize();
        }
        self.avatar = None;
        if let Some(ref mut owner_name) = self.owner_name {
            owner_name.zeroize();
        }
        self.owner_name = None;
        if let Some(ref mut owner_avatar) = self.owner_avatar {
            owner_avatar.zeroize();
        }
        self.owner_avatar = None;
    }
}

/// Strictly in-memory mobile contact model with optional real-client avatar and
/// group/team owner metadata (validated `data:image/...` URIs <= 32 KiB, NEVER persisted).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MobileContact {
    pub contact_id: String,
    pub channel_id: String,
    #[serde(default)]
    pub channel_badge: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Strictly in-memory validated `data:image/...;base64,...` URI (<= 32 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Optional group/org owner display name (RAM-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// Optional group/org owner avatar data URI (<= 32 KiB, RAM-only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_avatar: Option<String>,
}

impl MobileContact {
    fn sanitize_in_memory_media(&mut self) {
        if self.channel_badge.trim().is_empty() {
            self.channel_badge = canonical_channel_badge(&self.channel_id);
        }
        self.avatar = self.avatar.as_deref().and_then(sanitize_avatar_data_uri);
        self.owner_name = self.owner_name.as_deref().and_then(sanitize_owner_name);
        self.owner_avatar = self
            .owner_avatar
            .as_deref()
            .and_then(sanitize_avatar_data_uri);
    }

    fn wipe_ram_sensitive(&mut self) {
        if let Some(ref mut avatar) = self.avatar {
            avatar.zeroize();
        }
        self.avatar = None;
        if let Some(ref mut owner_name) = self.owner_name {
            owner_name.zeroize();
        }
        self.owner_name = None;
        if let Some(ref mut owner_avatar) = self.owner_avatar {
            owner_avatar.zeroize();
        }
        self.owner_avatar = None;
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessageDirection {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LiveMessage {
    pub message_id: String,
    pub conversation_id: String,
    pub channel_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub direction: MessageDirection,
    /// RAM-only untrusted message body; zeroized on eviction or `clear_memory()`.
    pub body: String,
    pub body_sha256: String,
    pub timestamp_ms: u64,
    pub actor_id: Option<String>,
}

impl LiveMessage {
    fn wipe_body(&mut self) {
        self.body.zeroize();
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub approval_id: String,
    pub conversation_id: String,
    pub channel_id: String,
    pub channel_badge: String,
    pub actor_id: String,
    pub recipient_label: String,
    /// RAM-only untrusted draft body awaiting human decision; zeroized on wipe/eviction.
    pub draft_body: String,
    pub body_sha256: String,
    pub created_at_ms: u64,
    pub status: ApprovalStatus,
    pub decided_at_ms: Option<u64>,
}

impl ApprovalRequest {
    fn wipe_draft(&mut self) {
        self.draft_body.zeroize();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalReceipt {
    pub approval_id: String,
    pub conversation_id: String,
    pub status: ApprovalStatus,
    pub body_sha256: String,
    pub decided_at_ms: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RosterFilter {
    pub channel_id: Option<String>,
    pub ai_only: Option<bool>,
    pub auto_surfaced_only: Option<bool>,
    pub pending_approvals_only: Option<bool>,
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryStats {
    pub roster_count: usize,
    pub contact_count: usize,
    pub live_message_count: usize,
    pub pending_approval_count: usize,
    pub total_approval_count: usize,
    pub limits: StateLimits,
    /// Hard invariant indicator: emo mobile NEVER writes message bodies to disk.
    pub disk_body_bytes: u64,
    /// Hard invariant indicator: emo mobile NEVER writes avatars to disk.
    pub disk_avatar_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateSnapshot {
    pub stats: MemoryStats,
    pub roster: Vec<RosterEntry>,
    pub contacts: Vec<MobileContact>,
    pub messages: Vec<LiveMessage>,
    pub approvals: Vec<ApprovalRequest>,
}

/// Input payload for upserting a live message into RAM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingMessageInput {
    pub message_id: String,
    pub conversation_id: String,
    pub conversation_title: Option<String>,
    pub channel_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub direction: MessageDirection,
    pub body: String,
    pub timestamp_ms: u64,
    pub actor_id: Option<String>,
    pub ai_takeover: Option<bool>,
    pub auto_surface: Option<bool>,
    /// Optional validated avatar data URI (<= 32 KiB, strictly RAM-only).
    #[serde(default)]
    pub conversation_avatar: Option<String>,
    /// Optional group/channel owner display name (RAM-only).
    #[serde(default)]
    pub owner_name: Option<String>,
    /// Optional group/channel owner avatar data URI (<= 32 KiB, strictly RAM-only).
    #[serde(default)]
    pub owner_avatar: Option<String>,
}

/// Input payload for upserting a pending approval request into RAM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingApprovalInput {
    pub approval_id: String,
    pub conversation_id: String,
    pub conversation_title: Option<String>,
    pub channel_id: String,
    pub actor_id: String,
    pub recipient_label: String,
    pub draft_body: String,
    pub created_at_ms: u64,
}

/// Bounded in-memory client store for mobile UI state.
pub struct ClientState {
    limits: StateLimits,
    roster: BTreeMap<String, RosterEntry>,
    roster_order: VecDeque<String>,
    contacts: BTreeMap<String, MobileContact>,
    contact_order: VecDeque<String>,
    messages_by_conv: BTreeMap<String, VecDeque<LiveMessage>>,
    global_message_order: VecDeque<(String, String)>,
    approvals: VecDeque<ApprovalRequest>,
}

impl Default for ClientState {
    fn default() -> Self {
        Self::new(StateLimits::default())
    }
}

impl Drop for ClientState {
    fn drop(&mut self) {
        self.clear_memory();
    }
}

impl ClientState {
    pub fn new(limits: StateLimits) -> Self {
        Self {
            limits,
            roster: BTreeMap::new(),
            roster_order: VecDeque::new(),
            contacts: BTreeMap::new(),
            contact_order: VecDeque::new(),
            messages_by_conv: BTreeMap::new(),
            global_message_order: VecDeque::new(),
            approvals: VecDeque::new(),
        }
    }

    pub fn limits(&self) -> StateLimits {
        self.limits
    }

    /// Insert or update a roster entry, validating in-memory avatar data URIs and
    /// enforcing the bounded roster cap.
    pub fn upsert_roster(&mut self, mut entry: RosterEntry) {
        if entry.channel_badge.trim().is_empty() {
            entry.channel_badge = canonical_channel_badge(&entry.channel_id);
        }
        entry.sanitize_in_memory_media();
        let conv_id = entry.conversation_id.clone();

        if let Some(existing) = self.roster.get_mut(&conv_id) {
            existing.wipe_ram_sensitive();
            *existing = entry;
            self.touch_roster_order(&conv_id);
        } else {
            self.roster.insert(conv_id.clone(), entry);
            self.roster_order.push_back(conv_id);
            self.enforce_roster_cap();
        }
        self.recompute_pending_approval_counts();
    }

    /// Insert or update a strictly in-memory mobile contact, validating avatar data URIs
    /// (<= 32 KiB) and enforcing the bounded contact cap.
    pub fn upsert_contact(&mut self, mut contact: MobileContact) {
        contact.sanitize_in_memory_media();
        let key = format!(
            "{}::{}",
            contact.channel_id.trim().to_ascii_lowercase(),
            contact.contact_id
        );

        if let Some(existing) = self.contacts.get_mut(&key) {
            existing.wipe_ram_sensitive();
            *existing = contact;
            self.touch_contact_order(&key);
        } else {
            self.contacts.insert(key.clone(), contact);
            self.contact_order.push_back(key);
            self.enforce_contact_cap();
        }
    }

    /// Return all in-memory mobile contacts sorted deterministically by channel and display name.
    pub fn contacts(&self) -> Vec<MobileContact> {
        let mut list: Vec<MobileContact> = self.contacts.values().cloned().collect();
        list.sort_by(|a, b| {
            a.channel_id
                .cmp(&b.channel_id)
                .then_with(|| a.display_name.cmp(&b.display_name))
                .then_with(|| a.contact_id.cmp(&b.contact_id))
        });
        list
    }

    /// Push a live message into the RAM ring buffer.
    ///
    /// Automatically surfaces the conversation in the roster if `ai_takeover` or `auto_surface`
    /// is true (or updates an already-surfaced roster entry).
    pub fn push_message(&mut self, input: IncomingMessageInput) -> LiveMessage {
        let body_sha256 = sha256_hex(&input.body);
        let preview = truncate_preview(&input.body, 96);

        let message = LiveMessage {
            message_id: input.message_id.clone(),
            conversation_id: input.conversation_id.clone(),
            channel_id: input.channel_id.clone(),
            sender_id: input.sender_id,
            sender_name: input.sender_name,
            direction: input.direction,
            body: input.body,
            body_sha256,
            timestamp_ms: input.timestamp_ms,
            actor_id: input.actor_id.clone(),
        };

        // Store in per-conversation bounded ring buffer.
        let conv_deque = self
            .messages_by_conv
            .entry(input.conversation_id.clone())
            .or_default();

        // Deduplicate by message_id within conversation if re-delivered.
        if let Some(pos) = conv_deque
            .iter()
            .position(|m| m.message_id == message.message_id)
            && let Some(mut old) = conv_deque.remove(pos)
        {
            old.wipe_body();
        }

        conv_deque.push_back(message.clone());
        while conv_deque.len() > self.limits.max_messages_per_conversation {
            if let Some(mut evicted) = conv_deque.pop_front() {
                evicted.wipe_body();
            }
        }

        self.global_message_order
            .push_back((input.conversation_id.clone(), input.message_id));
        self.enforce_global_message_cap();

        // Update or auto-surface roster entry.
        let ai_takeover = input.ai_takeover.unwrap_or(false);
        let auto_surface = input.auto_surface.unwrap_or(ai_takeover);

        if let Some(existing) = self.roster.get_mut(&input.conversation_id) {
            existing.last_activity_ms = existing.last_activity_ms.max(input.timestamp_ms);
            if let Some(ref mut old_preview) = existing.last_preview {
                old_preview.zeroize();
            }
            existing.last_preview = Some(preview);
            if let Some(ref raw_av) = input.conversation_avatar
                && let Some(clean_av) = sanitize_avatar_data_uri(raw_av)
            {
                if let Some(ref mut old_av) = existing.avatar {
                    old_av.zeroize();
                }
                existing.avatar = Some(clean_av);
            }
            if let Some(ref raw_owner) = input.owner_name
                && let Some(clean_owner) = sanitize_owner_name(raw_owner)
            {
                if let Some(ref mut old_owner) = existing.owner_name {
                    old_owner.zeroize();
                }
                existing.owner_name = Some(clean_owner);
            }
            if let Some(ref raw_oav) = input.owner_avatar
                && let Some(clean_oav) = sanitize_avatar_data_uri(raw_oav)
            {
                if let Some(ref mut old_oav) = existing.owner_avatar {
                    old_oav.zeroize();
                }
                existing.owner_avatar = Some(clean_oav);
            }
            if matches!(input.direction, MessageDirection::Inbound) {
                existing.unread_count = existing.unread_count.saturating_add(1);
            }
            if ai_takeover {
                existing.ai_takeover = true;
                existing.source = RosterSource::AiTakeover;
                existing.auto_surfaced = true;
            }
            if let Some(actor) = input.actor_id {
                existing.active_actor_id = Some(actor);
            }
            let cid = input.conversation_id.clone();
            self.touch_roster_order(&cid);
        } else if auto_surface {
            let entry = RosterEntry {
                conversation_id: input.conversation_id.clone(),
                title: input
                    .conversation_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| input.conversation_id.clone()),
                channel_badge: canonical_channel_badge(&input.channel_id),
                channel_id: input.channel_id,
                source: if ai_takeover {
                    RosterSource::AiTakeover
                } else {
                    RosterSource::Manual
                },
                ai_takeover,
                active_actor_id: input.actor_id,
                auto_surfaced: true,
                unread_count: u32::from(matches!(input.direction, MessageDirection::Inbound)),
                pending_approvals: 0,
                last_activity_ms: input.timestamp_ms,
                last_preview: Some(preview),
                avatar: input.conversation_avatar,
                owner_name: input.owner_name,
                owner_avatar: input.owner_avatar,
            };
            self.upsert_roster(entry);
        }

        message
    }

    /// Push or update a pending human approval request in RAM, auto-surfacing its conversation.
    pub fn push_approval(&mut self, input: IncomingApprovalInput) -> ApprovalRequest {
        let body_sha256 = sha256_hex(&input.draft_body);
        let badge = canonical_channel_badge(&input.channel_id);
        let req = ApprovalRequest {
            approval_id: input.approval_id.clone(),
            conversation_id: input.conversation_id.clone(),
            channel_id: input.channel_id.clone(),
            channel_badge: badge.clone(),
            actor_id: input.actor_id.clone(),
            recipient_label: input.recipient_label,
            draft_body: input.draft_body,
            body_sha256,
            created_at_ms: input.created_at_ms,
            status: ApprovalStatus::Pending,
            decided_at_ms: None,
        };

        if let Some(pos) = self
            .approvals
            .iter()
            .position(|a| a.approval_id == req.approval_id)
            && let Some(mut old) = self.approvals.remove(pos)
        {
            old.wipe_draft();
        }

        self.approvals.push_back(req.clone());
        while self.approvals.len() > self.limits.max_approvals {
            if let Some(mut evicted) = self.approvals.pop_front() {
                evicted.wipe_draft();
            }
        }

        // Ensure conversation is surfaced in the roster when an AI stages an approval.
        if !self.roster.contains_key(&input.conversation_id) {
            self.upsert_roster(RosterEntry {
                conversation_id: input.conversation_id.clone(),
                title: input
                    .conversation_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| input.conversation_id.clone()),
                channel_id: input.channel_id,
                channel_badge: badge,
                source: RosterSource::AiTakeover,
                ai_takeover: true,
                active_actor_id: Some(input.actor_id),
                auto_surfaced: true,
                unread_count: 0,
                pending_approvals: 1,
                last_activity_ms: input.created_at_ms,
                last_preview: None,
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        } else {
            self.recompute_pending_approval_counts();
        }

        req
    }

    /// Apply a single-use human decision to a pending approval request.
    ///
    /// Enforces:
    /// - Single-use semantics (replays fail closed with `ApprovalAlreadyDecided`).
    /// - Exact SHA-256 body binding on `Approve` (`ApprovalBindingMismatch`).
    pub fn decide_approval(
        &mut self,
        approval_id: &str,
        decision: ApprovalDecision,
        expected_body_sha256: Option<&str>,
        decided_at_ms: u64,
    ) -> Result<ApprovalReceipt, StateError> {
        let item = self
            .approvals
            .iter_mut()
            .find(|a| a.approval_id == approval_id)
            .ok_or_else(|| StateError::ApprovalNotFound(approval_id.to_string()))?;

        if item.status != ApprovalStatus::Pending {
            return Err(StateError::ApprovalAlreadyDecided(
                approval_id.to_string(),
                item.status,
            ));
        }

        if matches!(decision, ApprovalDecision::Approve) {
            let expected = expected_body_sha256
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| StateError::MissingBindingHash(approval_id.to_string()))?;
            if !expected.eq_ignore_ascii_case(&item.body_sha256) {
                return Err(StateError::ApprovalBindingMismatch(approval_id.to_string()));
            }
        }

        item.status = match decision {
            ApprovalDecision::Approve => ApprovalStatus::Approved,
            ApprovalDecision::Reject => ApprovalStatus::Rejected,
        };
        item.decided_at_ms = Some(decided_at_ms);

        let receipt = ApprovalReceipt {
            approval_id: item.approval_id.clone(),
            conversation_id: item.conversation_id.clone(),
            status: item.status,
            body_sha256: item.body_sha256.clone(),
            decided_at_ms,
        };

        self.recompute_pending_approval_counts();
        Ok(receipt)
    }

    /// Filter roster entries by channel, AI takeover status, auto-surfaced flag, pending approvals, or search query.
    pub fn filter_roster(&self, filter: &RosterFilter) -> Vec<RosterEntry> {
        let channel_filter = filter
            .channel_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(str::to_ascii_lowercase);
        let query_filter = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut list: Vec<RosterEntry> = self
            .roster
            .values()
            .filter(|entry| {
                if let Some(ref ch) = channel_filter
                    && !entry.channel_id.eq_ignore_ascii_case(ch)
                {
                    return false;
                }
                if filter.ai_only == Some(true) && !entry.ai_takeover {
                    return false;
                }
                if filter.auto_surfaced_only == Some(true) && !entry.auto_surfaced {
                    return false;
                }
                if filter.pending_approvals_only == Some(true) && entry.pending_approvals == 0 {
                    return false;
                }
                if let Some(ref q) = query_filter {
                    let hay_title = entry.title.to_ascii_lowercase();
                    let hay_conv = entry.conversation_id.to_ascii_lowercase();
                    let hay_badge = entry.channel_badge.to_ascii_lowercase();
                    let hay_actor = entry
                        .active_actor_id
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !hay_title.contains(q)
                        && !hay_conv.contains(q)
                        && !hay_badge.contains(q)
                        && !hay_actor.contains(q)
                    {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();

        list.sort_by(|a, b| {
            b.pending_approvals
                .cmp(&a.pending_approvals)
                .then_with(|| b.last_activity_ms.cmp(&a.last_activity_ms))
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });
        list
    }

    /// Return a point-in-time RAM snapshot for the mobile UI.
    pub fn snapshot(&self, conversation_id: Option<&str>) -> StateSnapshot {
        let roster = self.filter_roster(&RosterFilter::default());
        let messages = match conversation_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(cid) => self
                .messages_by_conv
                .get(cid)
                .map(|dq| dq.iter().cloned().collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let approvals: Vec<ApprovalRequest> = self.approvals.iter().cloned().collect();
        let live_message_count = self.messages_by_conv.values().map(VecDeque::len).sum();
        let pending_approval_count = self
            .approvals
            .iter()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .count();

        StateSnapshot {
            stats: MemoryStats {
                roster_count: self.roster.len(),
                contact_count: self.contacts.len(),
                live_message_count,
                pending_approval_count,
                total_approval_count: self.approvals.len(),
                limits: self.limits,
                disk_body_bytes: 0,
                disk_avatar_bytes: 0,
            },
            roster,
            contacts: self.contacts(),
            messages,
            approvals,
        }
    }

    /// Explicitly zeroize all RAM message bodies, avatars, approval drafts, and previews,
    /// then drop all collections.
    pub fn clear_memory(&mut self) {
        for entry in self.roster.values_mut() {
            entry.wipe_ram_sensitive();
        }
        self.roster.clear();
        self.roster_order.clear();

        for contact in self.contacts.values_mut() {
            contact.wipe_ram_sensitive();
        }
        self.contacts.clear();
        self.contact_order.clear();

        for deque in self.messages_by_conv.values_mut() {
            for msg in deque.iter_mut() {
                msg.wipe_body();
            }
            deque.clear();
        }
        self.messages_by_conv.clear();
        self.global_message_order.clear();

        for approval in self.approvals.iter_mut() {
            approval.wipe_draft();
        }
        self.approvals.clear();
    }

    fn touch_roster_order(&mut self, conv_id: &str) {
        if let Some(pos) = self.roster_order.iter().position(|id| id == conv_id) {
            self.roster_order.remove(pos);
        }
        self.roster_order.push_back(conv_id.to_string());
    }

    fn touch_contact_order(&mut self, key: &str) {
        if let Some(pos) = self.contact_order.iter().position(|id| id == key) {
            self.contact_order.remove(pos);
        }
        self.contact_order.push_back(key.to_string());
    }

    fn enforce_roster_cap(&mut self) {
        while self.roster.len() > self.limits.max_roster_entries {
            if let Some(evicted_id) = self.roster_order.pop_front() {
                if let Some(mut entry) = self.roster.remove(&evicted_id) {
                    entry.wipe_ram_sensitive();
                }
                if let Some(mut msgs) = self.messages_by_conv.remove(&evicted_id) {
                    for msg in msgs.iter_mut() {
                        msg.wipe_body();
                    }
                }
            } else {
                break;
            }
        }
    }

    fn enforce_contact_cap(&mut self) {
        while self.contacts.len() > self.limits.max_roster_entries {
            if let Some(evicted_key) = self.contact_order.pop_front() {
                if let Some(mut contact) = self.contacts.remove(&evicted_key) {
                    contact.wipe_ram_sensitive();
                }
            } else {
                break;
            }
        }
    }

    fn enforce_global_message_cap(&mut self) {
        let mut total: usize = self.messages_by_conv.values().map(VecDeque::len).sum();
        while total > self.limits.max_total_messages {
            let Some((conv_id, msg_id)) = self.global_message_order.pop_front() else {
                break;
            };
            if let Some(deque) = self.messages_by_conv.get_mut(&conv_id)
                && let Some(pos) = deque.iter().position(|m| m.message_id == msg_id)
                && let Some(mut evicted) = deque.remove(pos)
            {
                evicted.wipe_body();
                total -= 1;
            }
        }
    }

    fn recompute_pending_approval_counts(&mut self) {
        let mut counts = BTreeMap::<String, u32>::new();
        for approval in &self.approvals {
            if approval.status == ApprovalStatus::Pending {
                *counts.entry(approval.conversation_id.clone()).or_insert(0) += 1;
            }
        }
        for (conv_id, entry) in &mut self.roster {
            entry.pending_approvals = counts.get(conv_id).copied().unwrap_or(0);
        }
    }
}

/// Write ONLY non-secret `PersistedDeviceMetadata` to a JSON file.
///
/// Enforces the zero-disk-body invariant at the Rust type boundary: it is impossible
/// to pass `ClientState`, `LiveMessage`, or `ApprovalRequest` to this API.
pub fn write_metadata_only_file(
    path: &Path,
    metadata: &PersistedDeviceMetadata,
) -> Result<(), StateError> {
    let bytes = serde_json::to_vec_pretty(metadata)
        .map_err(|e| StateError::MetadataIo(format!("serialize metadata: {e}")))?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| StateError::MetadataIo(format!("create parent dir: {e}")))?;
    }
    std::fs::write(path, bytes)
        .map_err(|e| StateError::MetadataIo(format!("write metadata: {e}")))?;
    Ok(())
}

/// Read strictly non-secret `PersistedDeviceMetadata` from a JSON file.
pub fn read_metadata_only_file(path: &Path) -> Result<PersistedDeviceMetadata, StateError> {
    let bytes =
        std::fs::read(path).map_err(|e| StateError::MetadataIo(format!("read metadata: {e}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| StateError::MetadataIo(format!("parse metadata: {e}")))
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        if ch == '\n' || ch == '\r' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_global_message_and_roster_caps() {
        let mut st = ClientState::new(StateLimits {
            max_roster_entries: 2,
            max_messages_per_conversation: 5,
            max_total_messages: 3,
            max_approvals: 2,
        });

        for i in 1..=5 {
            st.push_message(IncomingMessageInput {
                message_id: format!("m-{i}"),
                conversation_id: format!("c-{}", (i % 3) + 1),
                conversation_title: None,
                channel_id: "feishu".into(),
                sender_id: "u1".into(),
                sender_name: "U".into(),
                direction: MessageDirection::Inbound,
                body: format!("body-{i}"),
                timestamp_ms: i * 100,
                actor_id: Some("codex".into()),
                ai_takeover: Some(true),
                auto_surface: Some(true),
                conversation_avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        }

        let snap = st.snapshot(None);
        assert!(snap.stats.roster_count <= 2);
        assert!(snap.stats.live_message_count <= 3);
        assert_eq!(snap.stats.disk_body_bytes, 0);
        assert_eq!(snap.stats.disk_avatar_bytes, 0);
    }

    #[test]
    fn mobile_models_sanitize_avatars_and_keep_zero_bytes_on_disk() {
        use crate::avatar::encode_avatar_data_uri;

        let dir = tempfile::tempdir().expect("tempdir");
        let meta_path = dir.path().join("meta.json");

        let valid_png = encode_avatar_data_uri(
            "image/png",
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 8, 7, 6],
        )
        .expect("valid png uri");
        let owner_svg = encode_avatar_data_uri(
            "image/svg+xml",
            br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7" fill="#10b981"/></svg>"##,
        )
        .expect("valid svg uri");

        let mut st = ClientState::default();
        st.upsert_roster(MobileConversation {
            conversation_id: "conv-grp-1".into(),
            title: "Core Team".into(),
            channel_id: "feishu".into(),
            channel_badge: String::new(),
            source: RosterSource::AiTakeover,
            ai_takeover: true,
            active_actor_id: Some("claude-code".into()),
            auto_surfaced: true,
            unread_count: 1,
            pending_approvals: 0,
            last_activity_ms: 1_750_000_000_000,
            last_preview: Some("Ready".into()),
            avatar: Some(valid_png.clone()),
            owner_name: Some("  Alice\n".into()),
            owner_avatar: Some(owner_svg.clone()),
        });
        // Reject external URLs / oversized / XSS SVGs fail-closed on MobileContact.
        st.upsert_contact(MobileContact {
            contact_id: "u-bad".into(),
            channel_id: "wechat".into(),
            channel_badge: String::new(),
            display_name: "Bob".into(),
            handle: Some("bob_wx".into()),
            avatar: Some("https://evil.example/tracker.png".into()),
            owner_name: Some("Carol".into()),
            owner_avatar: Some("file:///etc/passwd".into()),
        });
        st.upsert_contact(MobileContact {
            contact_id: "u-good".into(),
            channel_id: "wecom".into(),
            channel_badge: String::new(),
            display_name: "Dave".into(),
            handle: None,
            avatar: Some(valid_png.clone()),
            owner_name: Some("Erin".into()),
            owner_avatar: Some(owner_svg.clone()),
        });

        let snap = st.snapshot(None);
        assert_eq!(snap.stats.disk_avatar_bytes, 0);
        assert_eq!(snap.roster[0].avatar.as_deref(), Some(valid_png.as_str()));
        assert_eq!(snap.roster[0].owner_name.as_deref(), Some("Alice"));
        assert_eq!(
            snap.roster[0].owner_avatar.as_deref(),
            Some(owner_svg.as_str())
        );

        let bad_contact = snap
            .contacts
            .iter()
            .find(|c| c.contact_id == "u-bad")
            .unwrap();
        assert_eq!(bad_contact.avatar, None);
        assert_eq!(bad_contact.owner_avatar, None);
        assert_eq!(bad_contact.owner_name.as_deref(), Some("Carol"));

        let good_contact = snap
            .contacts
            .iter()
            .find(|c| c.contact_id == "u-good")
            .unwrap();
        assert_eq!(good_contact.avatar.as_deref(), Some(valid_png.as_str()));
        assert_eq!(
            good_contact.owner_avatar.as_deref(),
            Some(owner_svg.as_str())
        );
        assert_eq!(good_contact.channel_badge, "企业微信");

        // Persisting device metadata must never leak avatar or owner_avatar payloads to disk.
        let meta = PersistedDeviceMetadata {
            schema_version: 1,
            device_key_id: "ios-zero-avatar-test".into(),
            desktop_endpoint: "tcp://127.0.0.1:8787".into(),
            relay_endpoint: None,
            desktop_public_key_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            desktop_key_fingerprint: "0000-0000-0000-0000".into(),
            desktop_device_id: Some("mac-1".into()),
            paired_at_ms: 1_750_000_000_000,
        };
        write_metadata_only_file(&meta_path, &meta).unwrap();
        let disk_text = std::fs::read_to_string(&meta_path).unwrap();
        assert!(!disk_text.contains(&valid_png));
        assert!(!disk_text.contains(&owner_svg));
        assert!(!disk_text.contains("data:image/"));

        st.clear_memory();
        let wiped = st.snapshot(None);
        assert_eq!(wiped.roster.len(), 0);
        assert_eq!(wiped.contacts.len(), 0);
        assert_eq!(wiped.stats.disk_avatar_bytes, 0);
    }
}
