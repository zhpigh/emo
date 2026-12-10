use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::ring::RingStats;
use emo_core::{
    ChannelInfo, ConversationInfo, DesktopConversation, DesktopConversationView, DesktopFailure,
    DesktopStatus, EmailApprovalReview, EmailPreparation, LoginStart, LoginStatusView, MessageView,
    PROTOCOL_VERSION, SecretString, SendPreview, SentRef,
};
use emo_webhook::ConnectionDiagnostic;

pub const MAX_WAITERS: usize = 64;
pub const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;
pub const MAX_WAIT_ID_BYTES: usize = 128;
pub const MAX_SUBSCRIBERS: usize = 64;
pub const SUBSCRIPTION_CAPACITY: usize = 64;
pub const CONNECTION_QUEUE_CAPACITY: usize = 128;
pub const MAX_CONNECTION_REQUESTS: usize = 128;

/// Explicit daemon contract, independent of the IPC schema and package versions.
pub const WECHAT_DETECTION_ONLY: &str = "wechat_detection_only_v1";

/// MCP `initialize` experimental capability declaring that the bridge enforces
/// the daemon contract on every operational connection and reports the pause.
pub const MCP_DESKTOP_CONTRACT_CAPABILITY: &str = "emo.desktopContract";

/// Define `Command` and derive its wire-tag set from the same definition.
///
/// The variant list is written exactly once, in the invocation below. The
/// macro emits the enum, [`Command::wire_tag`], and [`Command::all_variants`]
/// from that one list, so adding a variant automatically adds its tag to the
/// variant set. A guard test compares concrete instances against that generated
/// set, which makes a forgotten instance a failure instead of a silent gap.
macro_rules! command_enum {
    (
        $(#[$meta:meta])*
        pub enum Command {
            $(
                $(#[$vmeta:meta])*
                $variant:ident $({ $($field:tt)* })? => $tag:literal,
            )*
        }
    ) => {
        $(#[$meta])*
        pub enum Command {
            $(
                $(#[$vmeta])*
                #[serde(rename = $tag)]
                $variant $({ $($field)* })?
            ),*
        }

        impl Command {
            /// The wire tag for this command. The generated match is exhaustive,
            /// so adding a variant without a tag is a compile error.
            pub fn wire_tag(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $tag,)*
                }
            }

            /// Every command variant's wire tag, in definition order. Derived
            /// from the enum definition above, not a second hand-written list.
            pub fn all_variants() -> Vec<&'static str> {
                vec![$($tag),*]
            }
        }
    };
}

command_enum! {
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(tag = "command", rename_all = "snake_case")]
    pub enum Command {
        Ping => "ping",
        Status => "status",
        Stop => "stop",
        ListChannels => "list_channels",
        ListConnections => "list_connections",
        ConnectionStatus {
            connection_id: String,
        } => "connection_status",
        ListConversations => "list_conversations",
        ReadMessages {
            conversation_id: Option<String>,
            after: Option<String>,
            limit: Option<usize>,
        } => "read_messages",
        PrepareEmail {
            email: serde_json::Value,
            body_base64: zeroize::Zeroizing<String>,
            file_name: Option<String>,
        } => "prepare_email",
        /// Owner-only CLI review path; never exposed by emo-mcp.
        ReviewEmail {
            draft: String,
        } => "review_email",
        /// Owner-only CLI approval path; never exposed by emo-mcp.
        ApproveEmail {
            draft: String,
        } => "approve_email",
        WaitMessages {
            wait_id: String,
            conversation_id: Option<String>,
            after: Option<String>,
            limit: Option<usize>,
            timeout_ms: u64,
        } => "wait_messages",
        CancelWait {
            wait_id: String,
        } => "cancel_wait",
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
            /// Exact display name of an explicitly chosen visible conversation.
            /// Required for personal WeChat text sends; it is UI text, not a
            /// message body, and must never be persisted.
            #[serde(default)]
            desktop_target_label: Option<String>,
        } => "send_message",
        /// Prepare an outbound message that requires an explicit human
        /// confirmation. Nothing is transmitted.
        PrepareSend {
            channel: String,
            conversation_id: String,
            body_base64: zeroize::Zeroizing<String>,
        } => "prepare_send",
        /// Send a message that was prepared and confirmed by a human.
        SendMessageConfirmed {
            channel: String,
            conversation_id: String,
            body_base64: zeroize::Zeroizing<String>,
            approval_id: String,
            confirmation_code: SecretString,
        } => "send_message_confirmed",
        /// Prepare an exact LINE text push for owner confirmation. This command
        /// never charges budget or calls the channel adapter.
        PrepareLineSend {
            conversation_id: String,
            body_base64: zeroize::Zeroizing<String>,
        } => "prepare_line_send",
        /// Retrieve a still-pending LINE operation by its unguessable operation id.
        GetLineSendPending {
            operation_id: String,
        } => "get_line_send_pending",
        /// Confirm and execute exactly one prepared LINE operation.
        ConfirmLineSend {
            operation_id: String,
            owner_confirmation: String,
        } => "confirm_line_send",
        Subscribe {
            conversation_id: Option<String>,
            after: Option<String>,
        } => "subscribe",
        DesktopStatus {
            connector: String,
        } => "desktop_status",
        ListDesktopConversations {
            connector: String,
        } => "list_desktop_conversations",
        ReadDesktopConversation {
            connector: String,
            target_id: String,
        } => "read_desktop_conversation",
        /// Owner-only: start the official WeChat iLink QR login inside the
        /// daemon. Returns only the QR content and an opaque login id; the
        /// resulting bot token never crosses IPC.
        WechatLoginStart => "wechat_login_start",
        /// Owner-only: run one official long poll for a pending login. The
        /// optional phone PIN is a secret and is never logged or persisted.
        WechatLoginStatus {
            login_id: String,
            #[serde(default)]
            verify_code: Option<SecretString>,
        } => "wechat_login_status",
        /// Owner-only: revoke and zeroize the in-memory WeChat iLink session.
        WechatLogout => "wechat_logout",
        /// Run one Stage 2 collaboration operation against the daemon-hosted
        /// session authority.
        ///
        /// The `actor` inside `request` is transport only. The daemon binds the
        /// acting identity to the `credential` the client presented on this
        /// connection, and refuses a request whose transport actor names a
        /// different actor.
        Collab {
            credential: SecretString,
            request: emo_collab::CollabRequest,
        } => "collab",
        /// Read the metadata of the collaboration sessions the bound actor may
        /// observe.
        CollabSessions {
            credential: SecretString,
        } => "collab_sessions",
        /// Store one transient collaboration payload.
        ///
        /// The body is carried as base64 and lives only in the daemon's
        /// bounded memory. It is never written to the store, never logged,
        /// and never serialized into a session fact.
        CollabPutPayload {
            credential: SecretString,
            payload_id: emo_collab::PayloadId,
            body_base64: zeroize::Zeroizing<String>,
        } => "collab_put_payload",
        /// Bind one inbound channel message body to a session as its transient
        /// source body.
        ///
        /// The body is named by reference only: the daemon reads it from its
        /// own inbound ring, so no content crosses the socket. Only the owner
        /// may bind a source body.
        CollabAttachSource {
            credential: SecretString,
            session_id: emo_collab::SessionId,
            source: emo_collab::SourceRef,
        } => "collab_attach_source",
        /// Send one approved collaboration delivery.
        ///
        /// The owner approves the delivery first, then consumes the approval,
        /// then sends. This command performs the send only for a delivery whose
        /// approval was already consumed, and it reuses the daemon's own
        /// destination resolution and allowlist judgement.
        CollabSend {
            credential: SecretString,
            session_id: emo_collab::SessionId,
            delivery_id: emo_collab::DeliveryId,
        } => "collab_send",
        /// Owner-only: enroll a local Harness actor and bind a credential to
        /// it. The credential itself never crosses IPC; the daemon writes it
        /// to a private file in the run directory.
        CollabEnroll {
            credential: SecretString,
            adapter_id: String,
            actor: emo_collab::ActorId,
        } => "collab_enroll",
    }
}

impl Command {
    /// Whether this command carries an outbound body in the `body_base64`
    /// wire field.
    ///
    /// The daemon wipes that field on the wire before deserialization and
    /// restores it afterwards, so this predicate must match the wire shape. The
    /// guard test serializes every command variant and asserts it does; a new
    /// body-carrying variant missing here therefore fails that test instead of
    /// arriving with an empty body.
    ///
    /// It intentionally has no production caller after `decode_request` moved
    /// to an exhaustive restore match. It is retained as the single named,
    /// reviewable definition of the body-carrying set that the guard test checks
    /// against the wire shape, instead of inlining that set into the test.
    pub fn carries_body(&self) -> bool {
        matches!(
            self,
            Self::PrepareEmail { .. }
                | Self::SendMessage { .. }
                | Self::PrepareSend { .. }
                | Self::SendMessageConfirmed { .. }
                | Self::PrepareLineSend { .. }
                | Self::CollabPutPayload { .. }
        )
    }
}

// IPC bodies and email fields are sensitive. Never expose their Debug values.
// The wire tag is generated from the enum definition and is all a diagnostic
// needs, so it cannot accidentally format a body, proof, or capability token.
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.wire_tag())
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop_contract: Option<String>,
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
    /// The daemon fetched an official QR code. Only the QR content and an
    /// opaque login id are returned; no credential exists yet.
    LoginStarted {
        start: LoginStart,
    },
    /// One long-poll step of a pending login. Carries no credential.
    LoginStatus {
        status: LoginStatusView,
    },
    /// The in-memory session was revoked and zeroized.
    LoggedOut,
    /// The result of one collaboration operation, filtered for the bound
    /// actor's visibility.
    Collab {
        result: emo_collab::CollabResult,
    },
    /// The metadata of every collaboration session the bound actor may
    /// observe.
    CollabSessions {
        sessions: Vec<emo_collab::SessionFacts>,
    },
    /// A Harness actor was enrolled and bound to a credential. The credential
    /// itself never crosses IPC.
    CollabEnrolled {
        actor: emo_collab::ActorId,
    },
    /// One transient collaboration payload was stored in daemon memory. No
    /// body content is returned.
    CollabPayloadStored {
        payload_id: emo_collab::PayloadId,
    },
    /// One session's source body was bound from the daemon's inbound ring.
    /// No body content is returned.
    CollabSourceAttached {
        session_id: emo_collab::SessionId,
    },
    /// One collaboration delivery was sent. The response carries the metadata
    /// of the delivery, never the body that was sent.
    CollabDelivered {
        status: emo_collab::DeliveryStatus,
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
            Self::LoginStarted { .. } => "login_started",
            Self::LoginStatus { .. } => "login_status",
            Self::LoggedOut => "logged_out",
            Self::Collab { .. } => "collab",
            Self::CollabSessions { .. } => "collab_sessions",
            Self::CollabEnrolled { .. } => "collab_enrolled",
            Self::CollabPayloadStored { .. } => "collab_payload_stored",
            Self::CollabSourceAttached { .. } => "collab_source_attached",
            Self::CollabDelivered { .. } => "collab_delivered",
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

    /// One instance of every command variant, used to derive the concrete wire
    /// shape. Body-carrying instances carry an empty body, which is enough to
    /// establish the shape.
    fn every_command_variant() -> Vec<Command> {
        vec![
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

                desktop_target_label: None,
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
            Command::WechatLoginStart,
            Command::WechatLoginStatus {
                login_id: "synthetic-login".into(),
                verify_code: Some(SecretString::from("123456")),
            },
            Command::WechatLogout,
            Command::Collab {
                credential: SecretString::from("synthetic-credential"),
                request: emo_collab::CollabRequest {
                    contract: emo_collab::COLLAB_CONTRACT_VERSION,
                    operation_id: emo_collab::OperationId::new("synthetic-operation").unwrap(),
                    actor: emo_collab::ActorId::new("synthetic-actor").unwrap(),
                    expected_revision: None,
                    operation: emo_collab::CollabOperation::CancelSession {
                        session_id: emo_collab::SessionId::new("synthetic-session").unwrap(),
                    },
                },
            },
            Command::CollabSessions {
                credential: SecretString::from("synthetic-credential"),
            },
            Command::CollabPutPayload {
                credential: SecretString::from("synthetic-credential"),
                payload_id: emo_collab::PayloadId::new("synthetic-payload").unwrap(),
                body_base64: Zeroizing::new(String::new()),
            },
            Command::CollabAttachSource {
                credential: SecretString::from("synthetic-credential"),
                session_id: emo_collab::SessionId::new("synthetic-session").unwrap(),
                source: emo_collab::SourceRef::new(
                    "synthetic-channel",
                    "synthetic-conversation",
                    "synthetic-message",
                ),
            },
            Command::CollabSend {
                credential: SecretString::from("synthetic-credential"),
                session_id: emo_collab::SessionId::new("synthetic-session").unwrap(),
                delivery_id: emo_collab::DeliveryId::new("synthetic-delivery").unwrap(),
            },
            Command::CollabEnroll {
                credential: SecretString::from("synthetic-credential"),
                adapter_id: "synthetic-adapter".into(),
                actor: emo_collab::ActorId::new("synthetic-actor").unwrap(),
            },
        ]
    }

    /// Compare the set of tags produced by concrete instances against the set
    /// the enum declares. Both sides are compared as sets, so a missing
    /// instance and a duplicate instance both fail.
    fn variant_coverage(instances: &[Command]) -> Result<(), String> {
        let mut observed: Vec<&'static str> = instances.iter().map(Command::wire_tag).collect();
        observed.sort_unstable();
        let mut declared = Command::all_variants();
        declared.sort_unstable();
        if observed == declared {
            Ok(())
        } else {
            Err(format!(
                "command instances do not cover the enum exactly: instances {observed:?}, enum declares {declared:?}"
            ))
        }
    }

    /// Every command variant must have exactly one instance, and a
    /// body-carrying variant must be in `Command::carries_body`.
    ///
    /// `Command::all_variants` and `Command::wire_tag` are generated from the
    /// enum definition by `command_enum!`, so a newly added variant appears in
    /// the declared set automatically. That is what makes a forgotten instance
    /// fail here instead of passing silently: the declared set grows without a
    /// matching observed tag.
    #[test]
    fn every_body_carrying_command_variant_is_covered_by_the_restore_set() {
        let every_variant = every_command_variant();

        variant_coverage(&every_variant)
            .expect("every command variant needs exactly one instance in this test");

        for command in &every_variant {
            let encoded = serde_json::to_value(command).expect("a command serializes");
            // The serde tag and the generated wire tag must agree, so a
            // variant cannot be renamed on one side only.
            assert_eq!(
                encoded.get("command").and_then(serde_json::Value::as_str),
                Some(command.wire_tag()),
                "the serde tag must match the generated wire tag"
            );
            // The wire format is the source of truth for whether a variant
            // carries a body.
            let carries_body_on_the_wire = encoded.get("body_base64").is_some();
            assert_eq!(
                carries_body_on_the_wire,
                command.carries_body(),
                "the restore set must match the wire shape of {:?}",
                command.wire_tag()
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
    fn send_message_round_trips_the_optional_desktop_target_label() {
        let with_label = Command::SendMessage {
            channel: "wechat".into(),
            conversation_id: "wechat:target".into(),
            body_base64: Zeroizing::new("c2VjcmV0".into()),
            file_name: None,
            reply_to: None,
            email: None,
            desktop_target_label: Some("Alice 张".into()),
        };
        let encoded = serde_json::to_string(&with_label).unwrap();
        assert!(encoded.contains("\"desktop_target_label\":\"Alice 张\""));
        let decoded: Command = serde_json::from_str(&encoded).unwrap();
        let Command::SendMessage {
            desktop_target_label,
            ..
        } = decoded
        else {
            panic!("expected a send_message command");
        };
        assert_eq!(desktop_target_label.as_deref(), Some("Alice 张"));
        assert!(!format!("{with_label:?}").contains("Alice"));

        // Older callers that omit the field still deserialize with no label,
        // and the daemon rejects them for WeChat rather than guessing a target.
        let without_label: Command = serde_json::from_str(
            r#"{"command":"send_message","channel":"wechat","conversation_id":"wechat:target","body_base64":"","file_name":null,"reply_to":null}"#,
        )
        .unwrap();
        let Command::SendMessage {
            desktop_target_label,
            ..
        } = without_label
        else {
            panic!("expected a send_message command");
        };
        assert!(desktop_target_label.is_none());
    }

    /// Falsifiability: dropping one variant from the concrete instance list must
    /// make the coverage check fail, naming the missing tag. This proves the
    /// guard is not merely comparing today's list against itself.
    #[test]
    fn a_missing_command_instance_fails_the_coverage_check() {
        let mut missing = every_command_variant();
        missing.retain(|command| command.wire_tag() != "ping");
        let error = variant_coverage(&missing).expect_err("a missing variant must fail");
        assert!(
            error.contains("ping"),
            "the failure must name the missing variant: {error}"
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

    fn json_keys(value: &serde_json::Value, keys: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    keys.push(key.clone());
                    json_keys(child, keys);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    json_keys(item, keys);
                }
            }
            _ => {}
        }
    }

    /// Login responses are the only IPC surface of the QR flow. They carry the
    /// QR content, an opaque login id and a redacted status, never a bot token
    /// or session identity; the phone PIN never reaches Debug output.
    #[test]
    fn login_ipc_payloads_carry_no_credential() {
        let started = Response::new(
            1,
            ResponseBody::LoginStarted {
                start: LoginStart {
                    channel: "wechat".into(),
                    login_id: "login-abc".into(),
                    qr_url: "https://liteapp.weixin.qq.com/q/fixture".into(),
                    expires_in_ms: Some(480_000),
                },
            },
        );
        let connected = Response::new(
            2,
            ResponseBody::LoginStatus {
                status: LoginStatusView {
                    channel: "wechat".into(),
                    login_id: "login-abc".into(),
                    state: emo_core::LoginState::Connected,
                    needs_verify_code: false,
                    message: "connected".into(),
                },
            },
        );
        let logged_out = Response::new(3, ResponseBody::LoggedOut);
        for response in [&started, &connected, &logged_out] {
            let encoded = serde_json::to_value(response).unwrap();
            let mut keys = Vec::new();
            json_keys(&encoded, &mut keys);
            for key in &keys {
                let key = key.to_ascii_lowercase();
                assert!(
                    !key.contains("token")
                        && !key.contains("secret")
                        && !key.contains("user_id")
                        && !key.contains("bot_id")
                        && !key.contains("qrcode"),
                    "login payload exposes credential-shaped field {key}"
                );
            }
        }
        assert_eq!(
            serde_json::to_value(&connected).unwrap()["status"]["state"],
            "connected"
        );
        assert!(!format!("{started:?}").contains("liteapp"));

        let command = Command::WechatLoginStatus {
            login_id: "login-abc".into(),
            verify_code: Some(SecretString::from("864209")),
        };
        let request = Request {
            protocol: PROTOCOL_VERSION,
            token: Zeroizing::new("ipc-capability".into()),
            id: 4,
            command,
        };
        let rendered = format!("{request:?}");
        assert!(rendered.contains("wechat_login_status"));
        assert!(!rendered.contains("864209"));
        assert!(!rendered.contains("login-abc"));
        // The PIN still reaches the daemon intact on the wire.
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["command"], "wechat_login_status");
        let decoded: Request = serde_json::from_value(wire).unwrap();
        match decoded.command {
            Command::WechatLoginStatus { verify_code, .. } => {
                assert_eq!(verify_code.unwrap().as_str(), "864209");
            }
            other => panic!("unexpected command {other:?}"),
        }

        // The task-fact store is references-only. Keep this assertion next to
        // the IPC negative test so a login credential cannot quietly acquire a
        // persistence path through the daemon's store dependency.
        let store = emo_store::FactStore::open_in_memory().unwrap();
        let columns = store.table_columns().unwrap();
        assert!(columns.iter().all(|(name, _)| {
            !name.contains("body")
                && !name.contains("text")
                && !name.contains("content")
                && !name.contains("payload")
                && !name.contains("token")
                && !name.contains("secret")
        }));
        assert!(!format!("{columns:?}").contains("864209"));
        assert_eq!(store.count().unwrap(), 0);
    }
}
