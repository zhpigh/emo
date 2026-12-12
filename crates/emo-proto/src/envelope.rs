use serde::{Deserialize, Serialize};

use crate::{ProtoError, validate_identifier};

/// Frozen protocol version for IPC and Channel Plugin Protocol v1.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum UTF-8 byte length for any opaque identifier in metadata.
pub const MAX_IDENTIFIER_BYTES: usize = 512;

/// Maximum NDJSON frame size in bytes (2 MiB).
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Notice,
    System,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Received,
    Sent,
    Failed,
}

/// Metadata-only message envelope. Never holds message bodies or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub source: String,
    pub conversation_id: String,
    pub message_id: String,
    pub timestamp_ms: i64,
    pub sender_hash: String,
    pub kind: MessageKind,
    pub size: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
}

impl Envelope {
    pub fn validate(&self) -> Result<(), ProtoError> {
        validate_identifier("source", &self.source)?;
        validate_identifier("conversation_id", &self.conversation_id)?;
        validate_identifier("message_id", &self.message_id)?;
        validate_identifier("sender_hash", &self.sender_hash)?;
        if let Some(reply_to) = &self.reply_to {
            validate_identifier("reply_to", reply_to)?;
        }
        for mention in &self.mentions {
            validate_identifier("mentions", mention)?;
        }
        Ok(())
    }
}

/// Ephemeral in-memory message view returned to IPC/MCP/UI callers.
/// Never persisted to disk. `text` is `None` when the caller lacks `SourceBody`
/// visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageView {
    pub seq: u64,
    pub envelope: Envelope,
    pub text: Option<String>,
}

/// Metadata-only summary of an active in-memory conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub channel: String,
    pub conversation_id: String,
    pub last_message_id: String,
    pub last_timestamp_ms: i64,
    pub last_seq: u64,
    pub message_count: usize,
}

/// Live status of a supervised channel plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelStatus {
    pub channel_id: String,
    pub plugin_id: String,
    pub display_name: String,
    pub connected: bool,
    pub enabled: bool,
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Strictly in-memory sanitized `data:image/...;base64,...` icon (<= 32 KiB). Never persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}
