use std::collections::BTreeMap;

use emo_proto::{PluginConversationKind, RosterEntry, RosterSource};

use crate::CoreError;
use crate::security::canonical_target;

/// Result of attempting to unpin a conversation from the managed roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpinOutcome {
    /// Entry was removed completely (no active AI takeover).
    Removed,
    /// Entry was not present in the roster.
    NotFound,
    /// Entry was unpinned (`pinned = false`), but MUST remain surfaced in the
    /// roster (`source = AiTakeover`) because an AI actor is currently active
    /// on this conversation (zero shadow AI takeovers invariant).
    KeptForActiveAi(Box<RosterEntry>),
}

/// Result of synchronizing roster state after an AI session is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterSyncOutcome {
    /// Entry remains in roster and was updated (persist via upsert).
    Updated(Box<RosterEntry>),
    /// Auto-surfaced unpinned entry had its last AI session resolved and was removed (delete from store).
    Removed,
}

/// Metadata-only Managed Platform Roster engine.
///
/// Enforces the **Auto-Surface on AI Takeover** invariant:
/// 1. Owner may curate specific friends, groups, or friend-groups (`group_tag`)
///    from any channel with explicit source-channel badges (`channel_id` + `channel_display_name`).
/// 2. The instant ANY AI takes over an uncurated conversation, it is automatically
///    inserted/promoted into the managed roster (`source = AiTakeover`, `active_actor_id = Some(actor_id)`).
/// 3. Unpinning a conversation under active AI takeover keeps it surfaced until
///    the AI session is resolved — zero shadow AI takeovers.
#[derive(Default)]
pub struct RosterEngine {
    entries: BTreeMap<(String, String), RosterEntry>,
}

impl RosterEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads persisted metadata-only roster entries (e.g. from `facts.db` at daemon start).
    pub fn load(&mut self, entries: Vec<RosterEntry>) {
        self.entries.clear();
        for entry in entries {
            self.entries.insert(
                (entry.channel_id.clone(), entry.conversation_id.clone()),
                entry,
            );
        }
    }

    /// Owner curates (pins) a friend, group, or friend-group into the managed emo roster.
    #[allow(clippy::too_many_arguments)]
    pub fn pin_entry(
        &mut self,
        channel_id: &str,
        channel_display_name: &str,
        conversation_id: &str,
        title: Option<String>,
        kind: Option<PluginConversationKind>,
        owner_name: Option<String>,
        group_tag: Option<String>,
        now_ms: i64,
    ) -> Result<RosterEntry, CoreError> {
        let channel_id = canonical_target(channel_id)?;
        let conversation_id = canonical_target(conversation_id)?;
        let display_name = sanitize_display(channel_display_name, &channel_id)?;
        let clean_title = sanitize_optional_label(title)?;
        let clean_owner = sanitize_optional_label(owner_name)?;
        let clean_group_tag = sanitize_optional_label(group_tag)?;

        let key = (channel_id.clone(), conversation_id.clone());
        let entry = match self.entries.get_mut(&key) {
            Some(existing) => {
                existing.channel_display_name = display_name;
                if let Some(t) = clean_title {
                    existing.title = t;
                }
                if let Some(k) = kind {
                    existing.kind = k;
                }
                if clean_owner.is_some() {
                    existing.owner_name = clean_owner;
                }
                if clean_group_tag.is_some() {
                    existing.group_tag = clean_group_tag;
                }
                existing.source = RosterSource::OwnerCurated;
                existing.pinned = true;
                existing.updated_at_ms = now_ms;
                existing.clone()
            }
            None => {
                let entry = RosterEntry {
                    channel_id,
                    channel_display_name: display_name,
                    conversation_id: conversation_id.clone(),
                    title: clean_title.unwrap_or(conversation_id),
                    kind: kind.unwrap_or(PluginConversationKind::Direct),
                    owner_name: clean_owner,
                    group_tag: clean_group_tag,
                    source: RosterSource::OwnerCurated,
                    active_actor_id: None,
                    pinned: true,
                    updated_at_ms: now_ms,
                    avatar: None,
                    owner_avatar: None,
                };
                self.entries.insert(key, entry.clone());
                entry
            }
        };
        Ok(entry)
    }

    /// Removes a curated entry from the roster, EXCEPT when an AI actor is
    /// currently in active takeover: in that case, it is unpinned (`pinned = false`)
    /// and kept surfaced (`source = AiTakeover`) until the AI session resolves.
    pub fn unpin_entry(
        &mut self,
        channel_id: &str,
        conversation_id: &str,
        now_ms: i64,
    ) -> Result<UnpinOutcome, CoreError> {
        let channel_id = canonical_target(channel_id)?;
        let conversation_id = canonical_target(conversation_id)?;
        let key = (channel_id, conversation_id);

        let Some(existing) = self.entries.get_mut(&key) else {
            return Ok(UnpinOutcome::NotFound);
        };
        if existing.active_actor_id.is_some() {
            existing.pinned = false;
            existing.source = RosterSource::AiTakeover;
            existing.updated_at_ms = now_ms;
            return Ok(UnpinOutcome::KeptForActiveAi(Box::new(existing.clone())));
        }
        self.entries.remove(&key);
        Ok(UnpinOutcome::Removed)
    }

    /// **HARD INVARIANT**: Auto-surfaces or promotes any conversation taken over
    /// by an AI actor (`TakeoverConversation`, `CreateSession`, `AssignSession`,
    /// `HandoffSession`, or Stage 3 `DispatchGoal`).
    #[allow(clippy::too_many_arguments)]
    pub fn surface_ai_takeover(
        &mut self,
        channel_id: &str,
        channel_display_name: &str,
        conversation_id: &str,
        title_hint: Option<String>,
        kind_hint: Option<PluginConversationKind>,
        owner_name_hint: Option<String>,
        actor_id: &str,
        now_ms: i64,
    ) -> Result<RosterEntry, CoreError> {
        let channel_id = canonical_target(channel_id)?;
        let conversation_id = canonical_target(conversation_id)?;
        let actor_id = canonical_target(actor_id)?;
        let display_name = sanitize_display(channel_display_name, &channel_id)?;
        let clean_title = sanitize_optional_label(title_hint)?;
        let clean_owner = sanitize_optional_label(owner_name_hint)?;

        let key = (channel_id.clone(), conversation_id.clone());
        let entry = match self.entries.get_mut(&key) {
            Some(existing) => {
                existing.channel_display_name = display_name;
                if let Some(t) = clean_title
                    && (existing.title == existing.conversation_id || !existing.pinned)
                {
                    existing.title = t;
                }
                if let Some(k) = kind_hint {
                    existing.kind = k;
                }
                if existing.owner_name.is_none() && clean_owner.is_some() {
                    existing.owner_name = clean_owner;
                }
                if !existing.pinned {
                    existing.source = RosterSource::AiTakeover;
                }
                existing.active_actor_id = Some(actor_id);
                existing.updated_at_ms = now_ms;
                existing.clone()
            }
            None => {
                let entry = RosterEntry {
                    channel_id,
                    channel_display_name: display_name,
                    conversation_id: conversation_id.clone(),
                    title: clean_title.unwrap_or(conversation_id),
                    kind: kind_hint.unwrap_or(PluginConversationKind::Direct),
                    owner_name: clean_owner,
                    group_tag: None,
                    source: RosterSource::AiTakeover,
                    active_actor_id: Some(actor_id),
                    pinned: false,
                    updated_at_ms: now_ms,
                    avatar: None,
                    owner_avatar: None,
                };
                self.entries.insert(key, entry.clone());
                entry
            }
        };
        Ok(entry)
    }

    /// Synchronizes a roster entry after an AI session is resolved.
    /// If `remaining_active_actor` is `None` and the entry is NOT owner-pinned,
    /// the auto-surfaced entry is removed cleanly.
    pub fn sync_active_actor(
        &mut self,
        channel_id: &str,
        conversation_id: &str,
        remaining_active_actor: Option<String>,
        now_ms: i64,
    ) -> Option<RosterSyncOutcome> {
        let key = (channel_id.to_string(), conversation_id.to_string());
        let entry = self.entries.get_mut(&key)?;
        match remaining_active_actor {
            Some(actor_id) => {
                entry.active_actor_id = Some(actor_id);
                entry.updated_at_ms = now_ms;
                Some(RosterSyncOutcome::Updated(Box::new(entry.clone())))
            }
            None => {
                if entry.pinned {
                    entry.active_actor_id = None;
                    entry.updated_at_ms = now_ms;
                    Some(RosterSyncOutcome::Updated(Box::new(entry.clone())))
                } else {
                    self.entries.remove(&key);
                    Some(RosterSyncOutcome::Removed)
                }
            }
        }
    }

    /// Lists managed roster entries filtered by optional channel, group tag, and `ai_only`.
    pub fn list(
        &self,
        channel: Option<&str>,
        group_tag: Option<&str>,
        ai_only: bool,
    ) -> Vec<RosterEntry> {
        let mut out: Vec<RosterEntry> = self
            .entries
            .values()
            .filter(|e| {
                if let Some(ch) = channel
                    && e.channel_id != ch
                {
                    return false;
                }
                if let Some(tag) = group_tag
                    && e.group_tag.as_deref() != Some(tag)
                {
                    return false;
                }
                !(ai_only && e.active_actor_id.is_none())
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.channel_id.cmp(&b.channel_id))
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });
        out
    }

    pub fn get(&self, channel_id: &str, conversation_id: &str) -> Option<&RosterEntry> {
        self.entries
            .get(&(channel_id.to_string(), conversation_id.to_string()))
    }
}

fn sanitize_display(value: &str, fallback: &str) -> Result<String, CoreError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(fallback.to_string());
    }
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(CoreError::InvalidInput(
            "display label must be <= 128 bytes without control characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn sanitize_optional_label(value: Option<String>) -> Result<Option<String>, CoreError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(CoreError::InvalidInput(
            "metadata label must be <= 128 bytes without control characters".into(),
        ));
    }
    Ok(Some(trimmed.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_curates_and_filters_multi_channel_roster() {
        let mut roster = RosterEngine::new();
        let e1 = roster
            .pin_entry(
                "wechat",
                "微信",
                "friend_alice",
                Some("Alice".into()),
                Some(PluginConversationKind::Direct),
                None,
                Some("VIP".into()),
                1000,
            )
            .unwrap();
        assert_eq!(e1.source, RosterSource::OwnerCurated);
        assert!(e1.pinned);
        assert_eq!(e1.channel_display_name, "微信");
        assert_eq!(e1.group_tag.as_deref(), Some("VIP"));

        let e2 = roster
            .pin_entry(
                "telegram",
                "Telegram",
                "grp_eng",
                Some("Core Eng".into()),
                Some(PluginConversationKind::Group),
                Some("Bob".into()),
                Some("Work".into()),
                2000,
            )
            .unwrap();
        assert_eq!(e2.owner_name.as_deref(), Some("Bob"));

        assert_eq!(roster.list(None, None, false).len(), 2);
        assert_eq!(roster.list(Some("wechat"), None, false).len(), 1);
        assert_eq!(roster.list(None, Some("Work"), false).len(), 1);
        assert_eq!(roster.list(None, None, true).len(), 0);
    }

    #[test]
    fn ai_takeover_auto_surfaces_uncurated_chat_and_blocks_shadow_unpin() {
        let mut roster = RosterEngine::new();

        // Uncurated chat taken over by AI -> immediately auto-surfaced!
        let surfaced = roster
            .surface_ai_takeover(
                "whatsapp",
                "WhatsApp",
                "chat_uncurated_99",
                Some("Unpinned Client".into()),
                Some(PluginConversationKind::Direct),
                None,
                "ai-sales",
                3000,
            )
            .unwrap();
        assert_eq!(surfaced.source, RosterSource::AiTakeover);
        assert!(!surfaced.pinned);
        assert_eq!(surfaced.active_actor_id.as_deref(), Some("ai-sales"));
        assert_eq!(surfaced.channel_display_name, "WhatsApp");
        assert_eq!(roster.list(None, None, true).len(), 1);

        // Attempting to unpin while under active AI takeover MUST keep it surfaced!
        let unpin = roster
            .unpin_entry("whatsapp", "chat_uncurated_99", 3500)
            .unwrap();
        match unpin {
            UnpinOutcome::KeptForActiveAi(kept) => {
                assert_eq!(kept.active_actor_id.as_deref(), Some("ai-sales"));
                assert_eq!(kept.source, RosterSource::AiTakeover);
                assert!(!kept.pinned);
            }
            other => panic!("expected KeptForActiveAi, got {other:?}"),
        }
        assert_eq!(roster.list(None, None, false).len(), 1);

        // Once AI session resolves, unpinned auto-surfaced entry is cleanly removed.
        let synced = roster.sync_active_actor("whatsapp", "chat_uncurated_99", None, 4000);
        assert_eq!(synced, Some(RosterSyncOutcome::Removed));
        assert!(roster.list(None, None, false).is_empty());
    }

    #[test]
    fn curated_chat_keeps_pinned_after_ai_session_resolves() {
        let mut roster = RosterEngine::new();
        roster
            .pin_entry(
                "feishu",
                "飞书",
                "grp_ops",
                Some("Ops War Room".into()),
                Some(PluginConversationKind::Group),
                Some("Carol".into()),
                Some("Ops".into()),
                1000,
            )
            .unwrap();

        let promoted = roster
            .surface_ai_takeover(
                "feishu",
                "飞书",
                "grp_ops",
                None,
                None,
                None,
                "ai-oncall",
                2000,
            )
            .unwrap();
        assert!(promoted.pinned);
        assert_eq!(promoted.source, RosterSource::OwnerCurated);
        assert_eq!(promoted.active_actor_id.as_deref(), Some("ai-oncall"));

        let synced = roster.sync_active_actor("feishu", "grp_ops", None, 3000);
        match synced {
            Some(RosterSyncOutcome::Updated(e)) => {
                assert!(e.pinned);
                assert_eq!(e.active_actor_id, None);
                assert_eq!(e.title, "Ops War Room");
            }
            other => panic!("expected Updated pinned entry, got {other:?}"),
        }
    }
}
