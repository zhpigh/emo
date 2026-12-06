use std::io::{self, Write};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::ring::RingStats;
use emo_core::{
    ChannelInfo, ConversationInfo, DesktopConversation, DesktopConversationView, DesktopFailure,
    DesktopStatus, MessageView, PROTOCOL_VERSION, SecretString, SendPreview, SentRef,
};
use emo_webhook::ConnectionDiagnostic;

/// Encode one newline-delimited IPC value directly into zeroizing storage.
///
/// Confirmation codes and other secret-bearing fields must not be staged in an
/// ordinary serialization buffer before the protected value is constructed.
pub(crate) fn encode_json_line<T: Serialize>(
    value: &T,
) -> Result<Zeroizing<Vec<u8>>, serde_json::Error> {
    struct ZeroizingWriter(Zeroizing<Vec<u8>>);

    impl Write for ZeroizingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = ZeroizingWriter(Zeroizing::new(Vec::new()));
    serde_json::to_writer(&mut writer, value)?;
    writer.0.push(b'\n');
    Ok(writer.0)
}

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
    SendMessage {
        channel: String,
        conversation_id: String,
        body_base64: String,
        file_name: Option<String>,
        reply_to: Option<String>,
    },
    /// Prepare an outbound message that requires an explicit human
    /// confirmation. Nothing is transmitted.
    PrepareSend {
        channel: String,
        conversation_id: String,
        body_base64: String,
    },
    /// Send a message that was prepared and confirmed by a human.
    SendMessageConfirmed {
        channel: String,
        conversation_id: String,
        body_base64: String,
        approval_id: String,
        confirmation_code: SecretString,
    },
    Subscribe {
        conversation_id: Option<String>,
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
    Sent {
        sent: SentRef,
    },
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
            },
        )
    }
}
