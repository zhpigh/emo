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
    /// Prepare an exact LINE text push for owner confirmation. This command
    /// never charges budget or calls the channel adapter.
    PrepareLineSend {
        conversation_id: String,
        body_base64: String,
    },
    /// Retrieve a still-pending LINE operation by its unguessable operation id.
    GetLineSendPending {
        operation_id: String,
    },
    /// Confirm and execute exactly one prepared LINE operation.
    ConfirmLineSend {
        operation_id: String,
        owner_confirmation: String,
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
            Self::PrepareSend { .. } => "prepare_send",
            Self::SendMessageConfirmed { .. } => "send_message_confirmed",
            Self::PrepareLineSend { .. } => "prepare_line_send",
            Self::GetLineSendPending { .. } => "get_line_send_pending",
            Self::ConfirmLineSend { .. } => "confirm_line_send",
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

#[derive(Clone, Serialize, Deserialize)]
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
    LineSendPrepared {
        prepared: crate::confirmation::LineSendPrepared,
    },
    LineSendPending {
        pending: crate::confirmation::LineSendPending,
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

impl std::fmt::Debug for ResponseBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Pong { .. } => "pong",
            Self::Status { .. } => "status",
            Self::Stopping => "stopping",
            Self::Channels { .. } => "channels",
            Self::Connections { .. } => "connections",
            Self::Connection { .. } => "connection",
            Self::Conversations { .. } => "conversations",
            Self::Messages { .. } => "messages",
            Self::Sent { .. } => "sent",
            Self::EmailPrepared { .. } => "email_prepared",
            Self::EmailReview { .. } => "email_review",
            Self::EmailApproved => "email_approved",
            Self::SentButRecordingFailed { .. } => "sent_but_recording_failed",
            Self::ApprovalPending { .. } => "approval_pending",
            Self::LineSendPrepared { .. } => "line_send_prepared",
            Self::LineSendPending { .. } => "line_send_pending",
            Self::Subscribed => "subscribed",
            Self::Event { .. } => "event",
            Self::DesktopStatus { .. } => "desktop_status",
            Self::DesktopConversations { .. } => "desktop_conversations",
            Self::DesktopConversation { .. } => "desktop_conversation",
            Self::Error { .. } => "error",
        };
        f.debug_tuple("ResponseBody").field(&kind).finish()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_bodies_proofs_and_capability_tokens() {
        let command = Command::PrepareLineSend {
            conversation_id: "user:U123".into(),
            body_base64: "c2VjcmV0LWJvZHk=".into(),
        };
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token: "capability-canary".into(),
            id: 7,
            command,
        };
        let rendered = format!("{request:?}");
        assert!(rendered.contains("prepare_line_send"));
        assert!(!rendered.contains("c2VjcmV0LWJvZHk="));
        assert!(!rendered.contains("capability-canary"));

        let response = Response::new(
            7,
            ResponseBody::LineSendPending {
                pending: crate::confirmation::LineSendPending {
                    operation_id: "operation-canary".into(),
                    channel: "line".into(),
                    conversation_id: "user:U123".into(),
                    body_base64: "c2VjcmV0LWJvZHk=".into(),
                    content_sha256: "digest-canary".into(),
                    operation_digest: "operation-digest-canary".into(),
                    expires_at_unix_ms: 1,
                },
            },
        );
        let rendered = format!("{response:?}");
        assert!(rendered.contains("line_send_pending"));
        assert!(!rendered.contains("c2VjcmV0LWJvZHk="));
        assert!(!rendered.contains("operation-canary"));

        let prepared = Response::new(
            8,
            ResponseBody::LineSendPrepared {
                prepared: crate::confirmation::LineSendPrepared {
                    operation_id: "prepared-operation".into(),
                    channel: "line".into(),
                    conversation_id: "user:U123".into(),
                    content_sha256: "prepared-digest".into(),
                    expires_at_unix_ms: 123,
                },
            },
        );
        let encoded = serde_json::to_string(&prepared).unwrap();
        assert!(encoded.contains("line_send_prepared"));
        assert!(!encoded.contains("body"));
        assert!(!encoded.contains("operation_digest"));
        let rendered = format!("{prepared:?}");
        assert!(rendered.contains("line_send_prepared"));
        assert!(!rendered.contains("prepared-operation"));

        let recording_failed = Response::new(
            9,
            ResponseBody::SentButRecordingFailed {
                sent: SentRef {
                    channel: "line".into(),
                    conversation_id: "user:U123".into(),
                    message_id: "42".into(),
                    timestamp: 1,
                    size: 17,
                },
            },
        );
        let encoded = serde_json::to_value(&recording_failed).unwrap();
        assert_eq!(encoded["kind"], "sent_but_recording_failed");
        assert_eq!(encoded["sent"]["message_id"], "42");
        let rendered = format!("{recording_failed:?}");
        assert!(rendered.contains("sent_but_recording_failed"));
        assert!(!rendered.contains("user:U123"));
        assert!(!rendered.contains("\"42\""));
    }
}
