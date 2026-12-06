use std::io::{self, Write};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::ring::RingStats;
use emo_core::{
    ChannelInfo, ConversationInfo, DesktopConversation, DesktopConversationView, DesktopFailure,
    DesktopStatus, EmailApprovalReview, EmailPreparation, MessageView, PROTOCOL_VERSION,
    SecretString, SendPreview, SentRef,
};
use emo_webhook::ConnectionDiagnostic;

pub const MAX_WAITERS: usize = 64;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const MAX_WAIT_ID_BYTES: usize = 128;
pub const MAX_SUBSCRIBERS: usize = 64;
pub const SUBSCRIPTION_CAPACITY: usize = 64;
pub const CONNECTION_QUEUE_CAPACITY: usize = 128;
pub const MAX_CONNECTION_REQUESTS: usize = 128;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    Ping,
    Status,
    Stop,
    ListChannels,
    ListConnections,
    ConnectionStatus {
        connection_id: String,
    },
    ListConversations,
    ReadMessages {
        conversation_id: Option<String>,
        after: Option<String>,
        limit: Option<usize>,
    },
    PrepareEmail {
        email: serde_json::Value,
        body_base64: zeroize::Zeroizing<String>,
        file_name: Option<String>,
    },
    /// Owner-only CLI review path; never exposed by emo-mcp.
    ReviewEmail {
        draft: String,
    },
    /// Owner-only CLI approval path; never exposed by emo-mcp.
    ApproveEmail {
        draft: String,
    },
    WaitMessages {
        wait_id: String,
        conversation_id: Option<String>,
        after: Option<String>,
        limit: Option<usize>,
        timeout_ms: u64,
    },
    CancelWait {
        wait_id: String,
    },
    SendMessage {
        channel: String,
        conversation_id: String,
        body_base64: zeroize::Zeroizing<String>,
        file_name: Option<String>,
        reply_to: Option<String>,
        /// Namespaced email request. Internal account ids and provider names
        /// are never accepted here.
        #[serde(default)]
        email: Option<serde_json::Value>,
    },
    /// Prepare an outbound message that requires an explicit human
    /// confirmation. Nothing is transmitted.
    PrepareSend {
        channel: String,
        conversation_id: String,
        body_base64: zeroize::Zeroizing<String>,
    },
    /// Send a message that was prepared and confirmed by a human.
    SendMessageConfirmed {
        channel: String,
        conversation_id: String,
        body_base64: zeroize::Zeroizing<String>,
        approval_id: String,
        confirmation_code: SecretString,
    },
    Subscribe {
        conversation_id: Option<String>,
        after: Option<String>,
    },
    DesktopStatus {
        connector: String,
    },
    ListDesktopConversations {
        connector: String,
    },
    ReadDesktopConversation {
        connector: String,
        target_id: String,
    },
}

// IPC bodies and email fields are sensitive. Never expose their Debug values.
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Ping => "ping",
            Self::Status => "status",
            Self::Stop => "stop",
            Self::ListChannels => "list_channels",
            Self::ListConnections => "list_connections",
            Self::ConnectionStatus { .. } => "connection_status",
            Self::ListConversations => "list_conversations",
            Self::ReadMessages { .. } => "read_messages",
            Self::PrepareEmail { .. } => "prepare_email",
            Self::ReviewEmail { .. } => "review_email",
            Self::ApproveEmail { .. } => "approve_email",
            Self::SendMessage { .. } => "send_message",
            Self::Subscribe { .. } => "subscribe",
            Self::DesktopStatus { .. } => "desktop_status",
            Self::ListDesktopConversations { .. } => "list_desktop_conversations",
            Self::ReadDesktopConversation { .. } => "read_desktop_conversation",
        };
        f.write_str(name)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub token: Zeroizing<String>,
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("protocol", &self.protocol)
            .field("id", &self.id)
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponseBody {
    Pong {
        version: String,
    },
    Status {
        started_unix_ms: i64,
        ring: RingStats,
        task_facts: usize,
        #[serde(default)]
        waiters: usize,
    },
    Stopping,
    Channels {
        channels: Vec<ChannelInfo>,
    },
    Connections {
        connections: Vec<ConnectionDiagnostic>,
    },
    Connection {
        connection: ConnectionDiagnostic,
    },
    Conversations {
        conversations: Vec<ConversationInfo>,
    },
    Messages {
        messages: Vec<MessageView>,
        /// Opaque cursor for the next page when `overflow` is true. It may name
        /// an omitted oversized message so callers can safely page past it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_cursor: Option<String>,
        /// True when matching messages were omitted by the count or byte bound.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        overflow: bool,
    },
    WaitResult {
        messages: Vec<MessageView>,
        timed_out: bool,
    },
    WaitCancelled {
        wait_id: String,
        cancelled: bool,
    },
    Sent {
        sent: SentRef,
    },
    EmailPrepared {
        prepared: EmailPreparation,
    },
    EmailReview {
        review: EmailApprovalReview,
    },
    EmailApproved,
    /// The send completed, but metadata-only task-fact recording failed. The
    /// one-time approval is consumed, so clients must not retry automatically.
    SentButRecordingFailed {
        sent: SentRef,
    },
    /// A bounded in-memory approval was created. Nothing was sent or delivered.
    ApprovalPending {
        preview: SendPreview,
    },
    Subscribed,
    Event {
        message: MessageView,
    },
    SubscriptionOverflow {
        cursor: Option<String>,
    },
    DesktopStatus {
        status: DesktopStatus,
    },
    DesktopConversations {
        status: DesktopStatus,
        conversations: Vec<DesktopConversation>,
        error: Option<DesktopFailure>,
    },
    DesktopConversation {
        status: DesktopStatus,
        conversation: Option<DesktopConversationView>,
        error: Option<DesktopFailure>,
    },
    Error {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub protocol: u32,
    #[serde(flatten)]
    pub body: ResponseBody,
}

impl Response {
    pub fn new(id: u64, body: ResponseBody) -> Self {
        Self {
            id,
            protocol: PROTOCOL_VERSION,
            body,
        }
    }

    pub fn error(id: u64, code: &str, message: impl Into<String>) -> Self {
        Self::new(
            id,
            ResponseBody::Error {
                code: code.into(),
                message: message.into(),
                size: None,
                limit: None,
            },
        )
    }
}
