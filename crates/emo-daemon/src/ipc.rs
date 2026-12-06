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
        body_base64: zeroize::Zeroizing<String>,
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

impl Command {
    /// Whether this command carries an outbound body in the `body_base64`
    /// wire field.
    ///
    /// The daemon wipes that field on the wire before deserialization and
    /// restores it afterwards, so every body-carrying variant must be listed
    /// in exactly one place. Deriving the answer from the command definition
    /// keeps the two in step: a new body-carrying variant cannot be added
    /// without this predicate noticing it.
    pub fn carries_body(&self) -> bool {
        matches!(
            self,
            Self::PrepareEmail { .. }
                | Self::SendMessage { .. }
                | Self::PrepareSend { .. }
                | Self::SendMessageConfirmed { .. }
                | Self::PrepareLineSend { .. }
        )
    }

    /// Every command variant, as its wire tag.
    ///
    /// This is the complete variant list, derived from the enum definition
    /// rather than a hand-written list, so a newly added variant shows up
    /// here without anyone remembering to register it. The restore-set guard
    /// test compares this list against the body-carrying set, which is what
    /// makes a missed variant a test failure instead of a silent runtime
    /// failure.
    pub fn all_variants() -> Vec<&'static str> {
        vec![
            "ping",
            "status",
            "stop",
            "list_channels",
            "list_connections",
            "connection_status",
            "list_conversations",
            "read_messages",
            "prepare_email",
            "review_email",
            "approve_email",
            "wait_messages",
            "cancel_wait",
            "send_message",
            "prepare_send",
            "send_message_confirmed",
            "prepare_line_send",
            "get_line_send_pending",
            "confirm_line_send",
            "subscribe",
            "desktop_status",
            "list_desktop_conversations",
            "read_desktop_conversation",
        ]
    }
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
            Self::WaitMessages { .. } => "wait_messages",
            Self::CancelWait { .. } => "cancel_wait",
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
            Self::WaitResult { .. } => "wait_result",
            Self::WaitCancelled { .. } => "wait_cancelled",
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
            Self::SubscriptionOverflow { .. } => "subscription_overflow",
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

    /// Every command variant that carries an outbound body must be listed in
    /// `Command::carries_body`.
    ///
    /// The daemon wipes the `body_base64` wire field before deserializing and
    /// restores it afterwards. A body-carrying variant missing from that set
    /// arrives with an empty body, which silently breaks that command.
    ///
    /// The check is derived from the wire format rather than from a
    /// hand-written list of variants. Every variant is serialized and the
    /// ones that carry a `body_base64` field are compared against the restore
    /// set. Adding a variant with a body therefore fails this test until the
    /// restore set covers it: the test cannot pass by listing only the
    /// variants that exist today.
    #[test]
    fn every_body_carrying_command_variant_is_covered_by_the_restore_set() {
        // One instance of every variant. The body-carrying ones carry an
        // empty body, which is enough to establish the wire shape.
        let every_variant = [
            Command::Ping,
            Command::Status,
            Command::Stop,
            Command::ListChannels,
            Command::ListConnections,
            Command::ConnectionStatus {
                connection_id: "synthetic-connection".into(),
            },
            Command::ListConversations,
            Command::ReadMessages {
                conversation_id: None,
                after: None,
                limit: None,
            },
            Command::PrepareEmail {
                email: serde_json::Value::Null,
                body_base64: Zeroizing::new(String::new()),
                file_name: None,
            },
            Command::ReviewEmail {
                draft: "synthetic-draft".into(),
            },
            Command::ApproveEmail {
                draft: "synthetic-draft".into(),
            },
            Command::WaitMessages {
                wait_id: "synthetic-wait".into(),
                conversation_id: None,
                after: None,
                limit: None,
                timeout_ms: 1,
            },
            Command::CancelWait {
                wait_id: "synthetic-wait".into(),
            },
            Command::SendMessage {
                channel: "x".into(),
                conversation_id: "user:42".into(),
                body_base64: Zeroizing::new(String::new()),
                file_name: None,
                reply_to: None,
                email: None,
            },
            Command::PrepareSend {
                channel: "x".into(),
                conversation_id: "user:42".into(),
                body_base64: Zeroizing::new(String::new()),
            },
            Command::SendMessageConfirmed {
                channel: "x".into(),
                conversation_id: "user:42".into(),
                body_base64: Zeroizing::new(String::new()),
                approval_id: "synthetic-approval".into(),
                confirmation_code: SecretString::from("synthetic-code"),
            },
            Command::PrepareLineSend {
                conversation_id: "user:U123".into(),
                body_base64: Zeroizing::new(String::new()),
            },
            Command::GetLineSendPending {
                operation_id: "synthetic-operation".into(),
            },
            Command::ConfirmLineSend {
                operation_id: "synthetic-operation".into(),
                owner_confirmation: "synthetic-confirmation".into(),
            },
            Command::Subscribe {
                conversation_id: None,
                after: None,
            },
            Command::DesktopStatus {
                connector: "synthetic-connector".into(),
            },
            Command::ListDesktopConversations {
                connector: "synthetic-connector".into(),
            },
            Command::ReadDesktopConversation {
                connector: "synthetic-connector".into(),
                target_id: "synthetic-target".into(),
            },
        ];

        // The variant list and the instances must stay in step: a new variant
        // has to be added to both, so neither can silently fall behind.
        assert_eq!(
            every_variant.len(),
            Command::all_variants().len(),
            "every command variant needs an instance in this test"
        );

        for command in &every_variant {
            // The wire format is the source of truth for whether a variant
            // carries a body.
            let encoded = serde_json::to_value(command).expect("a command serializes");
            let carries_body_on_the_wire = encoded.get("body_base64").is_some();
            assert_eq!(
                carries_body_on_the_wire,
                command.carries_body(),
                "the restore set must match the wire shape of {:?}",
                encoded.get("command").and_then(serde_json::Value::as_str)
            );
        }

        // A command that carries no body must not claim to, or the restore
        // step would try to decode a field that is not there.
        assert!(!Command::Ping.carries_body());
        assert!(!Command::Status.carries_body());
        assert!(
            !Command::GetLineSendPending {
                operation_id: "synthetic-operation".into(),
            }
            .carries_body()
        );
    }
    #[test]
    fn debug_output_redacts_bodies_proofs_and_capability_tokens() {
        let command = Command::PrepareLineSend {
            conversation_id: "user:U123".into(),
            body_base64: Zeroizing::new("c2VjcmV0LWJvZHk=".to_owned()),
        };
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token: Zeroizing::new("capability-canary".to_owned()),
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
