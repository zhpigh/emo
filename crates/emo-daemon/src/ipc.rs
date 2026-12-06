use serde::{Deserialize, Serialize};

use crate::ring::RingStats;
use emo_core::{
    ChannelInfo, ConversationInfo, DesktopConversation, DesktopConversationView, DesktopFailure,
    DesktopStatus, MessageView, PROTOCOL_VERSION, SentRef,
};
use emo_webhook::ConnectionDiagnostic;

pub const MAX_WAITERS: usize = 64;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const MAX_WAIT_ID_BYTES: usize = 128;
pub const MAX_SUBSCRIBERS: usize = 64;
pub const SUBSCRIPTION_CAPACITY: usize = 64;
pub const CONNECTION_QUEUE_CAPACITY: usize = 128;
pub const MAX_CONNECTION_REQUESTS: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize)]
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
        body_base64: String,
        file_name: Option<String>,
        reply_to: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub token: String,
    pub id: u64,
    #[serde(flatten)]
    pub command: Command,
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
