use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::PluginConversationKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Human,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub id: String,
    pub kind: ActorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

impl Actor {
    pub fn human() -> Self {
        Self {
            id: "human".to_string(),
            kind: ActorKind::Human,
            display_name: Some("Human Owner".to_string()),
        }
    }

    pub fn agent(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: ActorKind::Agent,
            display_name: None,
        }
    }
}

/// Server-side visibility tier enforced by `emo-daemon`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Metadata,
    HandoffPayload,
    SourceBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Active,
    HandoffPending,
    Resolved,
}

/// Stage 2 metadata-only session authority record. Never carries message bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub channel: String,
    pub conversation_id: String,
    pub owner_actor_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_actor_id: Option<String>,
    pub state: SessionState,
    pub revision: u64,
    pub actor_visibility: BTreeMap<String, Visibility>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_handoff: Option<Handoff>,
}

/// Metadata-only record of an atomic AI-to-AI (or human-initiated) handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub handoff_id: String,
    pub session_id: String,
    pub from_actor: String,
    pub to_actor: String,
    pub target_visibility: Visibility,
    pub from_revision: u64,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
}

/// Origin of a conversation entry in the managed emo platform roster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterSource {
    OwnerCurated,
    AiTakeover,
}

/// Metadata-only entry in the managed emo platform roster.
/// Strictly zero message bodies — carries only routing, display, curation, and AI takeover state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub channel_id: String,
    pub channel_display_name: String,
    pub conversation_id: String,
    pub title: String,
    pub kind: PluginConversationKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_tag: Option<String>,
    pub source: RosterSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_actor_id: Option<String>,
    pub pinned: bool,
    pub updated_at_ms: i64,
    /// Strictly in-memory avatar data URI enriched at response time; NEVER persisted to SQLite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Strictly in-memory group owner avatar data URI enriched at response time; NEVER persisted to SQLite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_avatar: Option<String>,
}
