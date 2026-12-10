//! Shared application layer for emo's CLI and MCP clients.
//!
//! This crate owns the stable JSON envelope that the CLI and the MCP server
//! exchange with the resident daemon over the local Unix-socket IPC
//! protocol. It owns no channel connection and no policy authority: the
//! resident daemon remains the only process that owns channels, sessions,
//! approvals, and destination policy.
//!
//! The Stage 2 collaboration contract (session, actor, visibility, handoff,
//! approval, TTL, revision, revocation, and typed-error semantics) lives in
//! the `emo-collab` crate, which depends on neither this crate nor
//! `emo-daemon`. Both may depend on `emo-collab`, so the session authority
//! can be hosted by the daemon without a dependency cycle. The contract types
//! are re-exported here so existing `emo_api::` paths keep working.

pub use emo_collab::{
    ActorId, ActorKind, ActorScope, ApprovalGrant, ApprovalId, COLLAB_CONTRACT_VERSION,
    CollabError, CollabOperation, CollabRequest, CollabResult, DeliveryId, DeliveryState,
    DeliveryStatus, ExpectedOutput, HandoffFacts, HandoffId, HandoffState, MAX_REF_BYTES,
    OperationId, PayloadId, SessionFacts, SessionId, SessionState, SourceRef, Visibility,
};

pub use emo_collab::session;

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    ChannelInfo, EmoError, Envelope as MessageEnvelope, MessageView, OutboundMessage, SecretBytes,
    SentRef,
};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, RingStats, ensure_running};
use serde::{Deserialize, Serialize};

/// Protocol version of the stable JSON envelope and the IPC protocol it rides
/// on. Bumped only for incompatible envelope changes.
pub const ENVELOPE_PROTOCOL: u32 = 1;

/// Stable CLI exit codes. `0` is success, `1` is an unexpected internal error.
pub mod exit {
    pub const SUCCESS: u8 = 0;
    pub const INTERNAL: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const DENIED: u8 = 3;
    pub const NOT_FOUND: u8 = 4;
    pub const TIMEOUT: u8 = 5;
    pub const CANCELLED: u8 = 6;
    pub const LIMIT: u8 = 7;
    pub const UNAVAILABLE: u8 = 8;
}

/// The operation a client asked for. Used for request ids and for the
/// `operation` field of the JSON envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Unknown,
    Setup,
    DaemonStatus,
    ChannelsList,
    MessagesRead,
    MessagesWait,
    MessagesCancel,
    MessagesSend,
    Doctor,
    DesktopStatus,
    DesktopConversations,
    DesktopConversation,
    CollabSessions,
}

/// Stable JSON envelope. `data` and `error` are mutually exclusive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
    pub meta: Meta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub protocol: u32,
    pub operation: Operation,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

/// The success payload of every shared operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Data {
    Status(StatusData),
    Channels {
        channels: Vec<ChannelInfo>,
    },
    Messages {
        messages: Vec<MessageView>,
    },
    /// Reference-only payload used by `recv --json --ids-only`. No plaintext or
    /// optional text field is serialized in this variant.
    MessageReferences {
        envelopes: Vec<MessageEnvelope>,
    },
    Wait {
        messages: Vec<MessageView>,
        timed_out: bool,
    },
    /// Reference-only wait payload. A reference-only response cannot be
    /// accidentally downgraded to the body-bearing `wait` payload.
    WaitReferences {
        envelopes: Vec<MessageEnvelope>,
        timed_out: bool,
    },
    WaitCancelled {
        wait_id: String,
        cancelled: bool,
    },
    Sent {
        sent: SentRef,
    },
    /// A prepared-but-not-yet-approved external email send. The payload holds
    /// an opaque server-issued handle only.
    EmailPrepared {
        prepared: emo_core::EmailPreparation,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusData {
    pub started_unix_ms: i64,
    pub ring: RingStats,
    pub task_facts: usize,
    pub waiters: usize,
}

/// Which payload an outbound send carries. Exactly one variant is present.
///
/// The text variant keeps its body in a wiping owner so the shared layer never
/// holds a plaintext message body in ordinary memory.
#[derive(Debug, Clone)]
pub enum Outbound {
    Text(zeroize::Zeroizing<String>),
    /// A body that is not necessarily UTF-8 text, such as an email body with a
    /// binary attachment. The bytes stay in a wiping owner.
    Bytes(emo_core::SecretBytes),
    File {
        path: PathBuf,
        file_name: String,
    },
}

/// A normalized send request. The body is never logged and never persisted.
///
/// The `email` field carries the namespaced email request. It is `None` for
/// every non-email channel, and email sends without it are rejected by the
/// daemon.
#[derive(Debug, Clone)]
pub struct SendRequest {
    pub channel: String,
    pub conversation_id: String,
    pub outbound: Outbound,
    pub reply_to: Option<String>,
    /// Namespaced email request. Internal account ids and provider names are
    /// never accepted here.
    pub email: Option<serde_json::Value>,
    /// Exact display name of an explicitly chosen visible conversation.
    /// Required by personal WeChat text sends; ignored by other channels. It is
    /// UI text, never message content, and is never persisted.
    pub desktop_target_label: Option<String>,
}

/// One bounded page of messages plus the paging state the daemon reported.
#[derive(Debug, Clone, Default)]
pub struct MessagePage {
    pub messages: Vec<MessageView>,
    /// Opaque cursor for the next page when `overflow` is true.
    pub next_cursor: Option<String>,
    /// True when matching messages were omitted by the count or byte bound.
    pub overflow: bool,
}

/// A normalized read or wait request.
#[derive(Debug, Clone, Default)]
pub struct ReadRequest {
    pub conversation_id: Option<String>,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

/// Result of a daemon-side wait. A deadline is a normal result, not a transport
/// failure, so `timed_out` is carried in the success payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitOutcome {
    pub messages: Vec<MessageView>,
    pub timed_out: bool,
}

/// Default number of messages returned by a read or wait.
pub const DEFAULT_LIMIT: usize = 50;
/// Hard ceiling the daemon enforces on a read or wait result.
pub const MAX_LIMIT: usize = 100;
/// Longest wait the daemon accepts.
pub const MAX_WAIT: Duration = Duration::from_secs(300);

/// The shared application layer. One instance owns one IPC client.
pub struct Application {
    client: IpcClient,
    request_id: String,
}

impl Application {
    /// Connect to the resident daemon, starting it when it is not yet up.
    pub async fn connect(paths: &EmoPaths, operation: Operation) -> Result<Self, EmoError> {
        Self::connect_with_request_id(paths, operation, new_request_id(operation)).await
    }

    /// Connect while preserving a caller-generated envelope request id. The CLI
    /// uses this so a connection failure still has stable operation metadata.
    pub async fn connect_with_request_id(
        paths: &EmoPaths,
        _operation: Operation,
        request_id: impl Into<String>,
    ) -> Result<Self, EmoError> {
        Ok(Self {
            client: ensure_running(paths).await?,
            request_id: request_id.into(),
        })
    }

    /// Use an existing IPC client. Tests and adapters that already hold a
    /// client use this instead of `connect`.
    pub fn with_client(client: IpcClient, operation: Operation) -> Self {
        Self {
            client,
            request_id: new_request_id(operation),
        }
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub async fn status(&self) -> Result<StatusData, EmoError> {
        match self.client.request(Command::Status).await? {
            ResponseBody::Status {
                started_unix_ms,
                ring,
                task_facts,
                waiters,
            } => Ok(StatusData {
                started_unix_ms,
                ring,
                task_facts,
                waiters,
            }),
            _ => Err(EmoError::Ipc("unexpected status response".into())),
        }
    }

    pub async fn channels(&self) -> Result<Vec<ChannelInfo>, EmoError> {
        match self.client.request(Command::ListChannels).await? {
            ResponseBody::Channels { channels } => Ok(channels),
            _ => Err(EmoError::Ipc("unexpected channels response".into())),
        }
    }

    /// Run one Stage 2 collaboration operation against the daemon-hosted
    /// session authority.
    ///
    /// The `credential` identifies the acting actor to the daemon. The
    /// `request.actor` field is transport only: the daemon binds the acting
    /// identity to the credential and refuses a request that names a different
    /// actor.
    pub async fn collab(
        &self,
        credential: &str,
        request: &CollabRequest,
    ) -> Result<CollabResult, EmoError> {
        match self
            .client
            .request(Command::Collab {
                credential: emo_core::SecretString::from_text(credential),
                request: request.clone(),
            })
            .await?
        {
            ResponseBody::Collab { result } => Ok(result),
            ResponseBody::Error { code, message, .. } => {
                Err(EmoError::Ipc(format!("{code}: {message}")))
            }
            _ => Err(EmoError::Ipc("unexpected collaboration response".into())),
        }
    }

    /// The metadata of every collaboration session the credential-identified
    /// actor may observe.
    pub async fn collab_sessions(&self, credential: &str) -> Result<Vec<SessionFacts>, EmoError> {
        match self
            .client
            .request(Command::CollabSessions {
                credential: emo_core::SecretString::from_text(credential),
            })
            .await?
        {
            ResponseBody::CollabSessions { sessions } => Ok(sessions),
            ResponseBody::Error { code, message, .. } => {
                Err(EmoError::Ipc(format!("{code}: {message}")))
            }
            _ => Err(EmoError::Ipc(
                "unexpected collaboration sessions response".into(),
            )),
        }
    }

    /// Store one transient collaboration payload in the daemon's memory.
    ///
    /// The body never leaves the daemon: it is decoded into a zeroizing buffer
    /// on the far side of the socket and dropped when the payload TTL expires.
    pub async fn collab_put_payload(
        &self,
        credential: &str,
        payload_id: &PayloadId,
        body: &SecretBytes,
    ) -> Result<(), EmoError> {
        match self
            .client
            .request(Command::CollabPutPayload {
                credential: emo_core::SecretString::from_text(credential),
                payload_id: payload_id.clone(),
                body_base64: body.to_base64_zeroizing(),
            })
            .await?
        {
            ResponseBody::CollabPayloadStored { .. } => Ok(()),
            ResponseBody::Error { code, message, .. } => {
                Err(EmoError::Ipc(format!("{code}: {message}")))
            }
            _ => Err(EmoError::Ipc(
                "unexpected collaboration payload response".into(),
            )),
        }
    }

    /// Bind one inbound channel message body to a session as its source body.
    ///
    /// The daemon reads the body from its own inbound ring, so no content
    /// crosses the socket in either direction.
    pub async fn collab_attach_source(
        &self,
        credential: &str,
        session_id: &SessionId,
        source: &SourceRef,
    ) -> Result<(), EmoError> {
        match self
            .client
            .request(Command::CollabAttachSource {
                credential: emo_core::SecretString::from_text(credential),
                session_id: session_id.clone(),
                source: source.clone(),
            })
            .await?
        {
            ResponseBody::CollabSourceAttached { .. } => Ok(()),
            ResponseBody::Error { code, message, .. } => {
                Err(EmoError::Ipc(format!("{code}: {message}")))
            }
            _ => Err(EmoError::Ipc(
                "unexpected collaboration source response".into(),
            )),
        }
    }

    /// Send one approved collaboration delivery.
    ///
    /// The body never leaves the daemon: it is read from the daemon's own
    /// transient payload and dropped after the send.
    pub async fn collab_send(
        &self,
        credential: &str,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
    ) -> Result<DeliveryStatus, EmoError> {
        match self
            .client
            .request(Command::CollabSend {
                credential: emo_core::SecretString::from_text(credential),
                session_id: session_id.clone(),
                delivery_id: delivery_id.clone(),
            })
            .await?
        {
            ResponseBody::CollabDelivered { status } => Ok(status),
            ResponseBody::Error { code, message, .. } => {
                Err(EmoError::Ipc(format!("{code}: {message}")))
            }
            _ => Err(EmoError::Ipc(
                "unexpected collaboration delivery response".into(),
            )),
        }
    }

    /// Read one bounded page of messages.
    ///
    /// The daemon omits an individual message that exceeds the IPC line bound
    /// rather than truncating it. `next_cursor` names the last returned
    /// message so a caller can continue past an omitted message without an
    /// ambiguous partial result.
    pub async fn read(&self, request: &ReadRequest) -> Result<MessagePage, EmoError> {
        match self
            .client
            .request(Command::ReadMessages {
                conversation_id: request.conversation_id.clone(),
                after: request.after.clone(),
                limit: Some(limit_of(request)),
            })
            .await?
        {
            ResponseBody::Messages {
                messages,
                next_cursor,
                overflow,
            } => Ok(MessagePage {
                messages,
                next_cursor,
                overflow,
            }),
            _ => Err(EmoError::Ipc("unexpected read response".into())),
        }
    }

    /// Wait server-side for a matching message or the deadline with a generated
    /// wait id. Use [`Application::wait_with_id`] when another caller must be
    /// able to cancel the wait.
    pub async fn wait(
        &self,
        request: &ReadRequest,
        timeout: Duration,
    ) -> Result<WaitOutcome, EmoError> {
        self.wait_with_id(new_wait_id(), request, timeout).await
    }

    /// Wait server-side for a matching message or the deadline.
    ///
    /// The wait runs inside the daemon; the client does not poll. `wait_id` is
    /// caller-supplied so a separate CLI/MCP call can cancel the active wait.
    /// Timeouts above [`MAX_WAIT`] are clamped; a zero timeout is invalid.
    pub async fn wait_with_id(
        &self,
        wait_id: impl Into<String>,
        request: &ReadRequest,
        timeout: Duration,
    ) -> Result<WaitOutcome, EmoError> {
        let wait_id = wait_id.into();
        validate_wait_id(&wait_id)?;
        if timeout.is_zero() {
            return Err(EmoError::InvalidInput(
                "wait timeout must be positive".into(),
            ));
        }
        let timeout = timeout.min(MAX_WAIT);
        let response = self
            .client
            .request_with_timeout(
                Command::WaitMessages {
                    wait_id,
                    conversation_id: request.conversation_id.clone(),
                    after: request.after.clone(),
                    limit: Some(limit_of(request)),
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                },
                timeout + Duration::from_secs(5),
            )
            .await
            .map_err(map_wait_disconnect)?;
        match response {
            ResponseBody::WaitResult {
                messages,
                timed_out,
            } => Ok(WaitOutcome {
                messages,
                timed_out,
            }),
            _ => Err(EmoError::Ipc("unexpected wait response".into())),
        }
    }

    /// Cancel an active wait. Returns `false` when the wait is already gone.
    pub async fn cancel(&self, wait_id: &str) -> Result<bool, EmoError> {
        validate_wait_id(wait_id)?;
        match self
            .client
            .request(Command::CancelWait {
                wait_id: wait_id.to_owned(),
            })
            .await?
        {
            ResponseBody::WaitCancelled { cancelled, .. } => Ok(cancelled),
            _ => Err(EmoError::Ipc("unexpected cancel response".into())),
        }
    }

    /// Send a message. The daemon owns the policy, the allowlist, the rate
    /// budget, and the send itself; the client cannot skip any of them.
    pub async fn send(&self, request: &SendRequest) -> Result<SentRef, EmoError> {
        let (body, file_name) = match &request.outbound {
            Outbound::Text(text) => (text.as_bytes().to_vec(), None),
            Outbound::Bytes(bytes) => (bytes.as_bytes().to_vec(), None),
            Outbound::File { path, file_name } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root(
                    &request.channel,
                    &request.conversation_id,
                    path,
                    Some(&root),
                )?;
                (outbound.body.as_bytes().to_vec(), Some(file_name.clone()))
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::SendMessage {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
                file_name,
                reply_to: request.reply_to.clone(),
                email: request.email.clone(),
                desktop_target_label: request.desktop_target_label.clone(),
            })
            .await?
        {
            ResponseBody::Sent { sent } => Ok(sent),
            // The message was delivered; only the metadata-only task fact
            // failed to record. Treat it as success so callers do not retry a
            // send that already happened. The daemon body stays distinguishable
            // for callers that inspect `ResponseBody` directly.
            ResponseBody::SentButRecordingFailed { sent } => Ok(sent),
            _ => Err(EmoError::Ipc("unexpected send response".into())),
        }
    }

    /// Prepare a send on a channel that requires explicit human confirmation.
    ///
    /// Nothing is transmitted. The returned preview binds the approval to one
    /// exact target and body hash and carries a one-time confirmation code.
    pub async fn prepare_send(
        &self,
        request: &SendRequest,
    ) -> Result<emo_core::SendPreview, EmoError> {
        let body = match &request.outbound {
            Outbound::Text(text) => text.as_bytes().to_vec(),
            Outbound::Bytes(bytes) => bytes.as_bytes().to_vec(),
            Outbound::File { path, .. } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
                outbound.body.as_bytes().to_vec()
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::PrepareSend {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
            })
            .await?
        {
            ResponseBody::ApprovalPending { preview } => Ok(preview),
            _ => Err(EmoError::Ipc("unexpected prepare-send response".into())),
        }
    }

    /// Send a prepared message after a human confirmed it.
    ///
    /// The daemon re-validates the approval id, the confirmation code, the
    /// target, and the body hash, then consumes the one-time approval before
    /// any network I/O.
    pub async fn send_confirmed(
        &self,
        request: &SendRequest,
        approval_id: &str,
        confirmation_code: &str,
    ) -> Result<SentRef, EmoError> {
        let body = match &request.outbound {
            Outbound::Text(text) => text.as_bytes().to_vec(),
            Outbound::Bytes(bytes) => bytes.as_bytes().to_vec(),
            Outbound::File { path, .. } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
                outbound.body.as_bytes().to_vec()
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::SendMessageConfirmed {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
                approval_id: approval_id.to_owned(),
                confirmation_code: emo_core::SecretString::from_text(confirmation_code),
            })
            .await?
        {
            ResponseBody::Sent { sent } => Ok(sent),
            ResponseBody::SentButRecordingFailed { sent } => Ok(sent),
            _ => Err(EmoError::Ipc("unexpected confirmed send response".into())),
        }
    }

    /// Prepare an external email send without delivering it.
    ///
    /// Preparation binds the request, the body, and the attachment name to a
    /// short-lived server-owned pending send and returns an opaque handle. It
    /// performs no delivery and grants no approval: a later send still requires
    /// explicit per-send owner approval.
    pub async fn prepare_email(
        &self,
        request: &serde_json::Value,
        body: &emo_core::SecretBytes,
        file_name: Option<&str>,
    ) -> Result<emo_core::EmailPreparation, EmoError> {
        let body_base64 = body.to_base64_zeroizing();
        match self
            .client
            .request(Command::PrepareEmail {
                email: request.clone(),
                body_base64,
                file_name: file_name.map(str::to_owned),
            })
            .await?
        {
            ResponseBody::EmailPrepared { prepared } => Ok(prepared),
            _ => Err(EmoError::Ipc(
                "unexpected email preparation response".into(),
            )),
        }
    }

    /// Review one prepared external email send.
    ///
    /// The review is metadata only: it never returns a body, MIME bytes, an
    /// attachment payload, or an approval capability.
    pub async fn review_email(
        &self,
        draft: &str,
    ) -> Result<emo_core::EmailApprovalReview, EmoError> {
        match self
            .client
            .request(Command::ReviewEmail {
                draft: draft.to_owned(),
            })
            .await?
        {
            ResponseBody::EmailReview { review } => Ok(review),
            _ => Err(EmoError::Ipc("unexpected email review response".into())),
        }
    }
}

/// Directory that outbound file sends are restricted to. File sending is off
/// until the owner sets it explicitly.
pub fn send_root() -> Result<PathBuf, EmoError> {
    std::env::var_os("EMO_SEND_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| EmoError::InvalidInput("file send is disabled: set EMO_SEND_ROOT".into()))
}

/// Resolve a file argument into a file name plus the path that will be read.
/// The path is validated against the send root before it is used.
pub fn resolve_outbound_file(path: &Path) -> Result<(PathBuf, String), EmoError> {
    let root = send_root()?;
    let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| EmoError::InvalidInput("file path has no valid file name".into()))?
        .to_owned();
    drop(outbound);
    Ok((path.to_path_buf(), file_name))
}

/// Stable error code for an [`EmoError`]. The daemon's own classification is
/// preserved where it exists; every code is a fixed identifier so clients can
/// branch on it without parsing prose.
pub fn error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::MessageTooLarge { .. } => "message_too_large",
        EmoError::NotPermitted => "policy_denied",
        EmoError::BudgetExceeded { .. } => "rate_limited",
        EmoError::Unauthorized => "unauthorized",
        EmoError::NotFound => "not_found",
        EmoError::TimedOut => "timeout",
        EmoError::Cancelled => "cancelled",
        EmoError::WaiterLimit => "waiter_limit",
        EmoError::DaemonStopping => "daemon_stopping",
        EmoError::Unavailable => "daemon_unavailable",
        EmoError::DaemonIncompatible => "daemon_incompatible",
        // The email channel fails closed without an owner-provenance broker.
        // The code is stable so a client can branch on it without parsing prose.
        EmoError::HumanApprovalUnavailable => "human_approval_unavailable",
        // A channel that requires an explicit human confirmation refuses a
        // direct send. The code is stable so a client can branch on it.
        EmoError::SendConfirmationRequired => "send_confirmation_required",
        EmoError::InvalidSendConfirmation => "invalid_send_confirmation",
        // A channel that is not configured, or that cannot perform the
        // requested operation, is a stable, content-free condition.
        EmoError::ChannelUnavailable => "channel_unavailable",
        // A revoked channel grant is distinct from an unconfigured channel:
        // the caller must not silently re-approve it.
        EmoError::ChannelAuthorizationRevoked => "channel_authorization_revoked",
        // An unknown delivery outcome is never retryable and never re-approvable.
        EmoError::DeliveryOutcomeUnknown => "delivery_outcome_unknown",
        // The send succeeded but the metadata-only task fact was not recorded.
        EmoError::SentButRecordingFailed { .. } => "sent_but_recording_failed",
        EmoError::DesktopNotFound(_) => "desktop_not_found",
        EmoError::DesktopUnsupported => "desktop_unsupported",
        EmoError::DesktopInternal(_) => "desktop_internal",
        EmoError::Desktop { .. } => "desktop_error",
        EmoError::IpcDisconnected => "daemon_unavailable",
        EmoError::Ipc(_) => "ipc_error",
        EmoError::Channel(_) | EmoError::Io(_) | EmoError::Json(_) => "internal_error",
    }
}

/// Default error classification for callers without an operation context.
/// Prefer [`api_error_for`] at every adapter boundary.
pub fn api_error(error: &EmoError) -> ApiError {
    api_error_for(Operation::Unknown, error)
}

/// Operation-aware error classification. Send operations are never retryable:
/// a failure can be ambiguous after the daemon has handed the message to the
/// channel, and replay could duplicate a side effect. Other operations may retry
/// transient transport, shutdown, and bounded-resource failures.
pub fn api_error_for(operation: Operation, error: &EmoError) -> ApiError {
    let retryable = if operation == Operation::MessagesSend {
        false
    } else {
        matches!(
            error,
            EmoError::Unavailable
                | EmoError::IpcDisconnected
                | EmoError::TimedOut
                | EmoError::DaemonStopping
                | EmoError::Cancelled
                | EmoError::BudgetExceeded { .. }
                | EmoError::WaiterLimit
        )
    };
    ApiError {
        code: error_code(error).to_owned(),
        message: error.to_string(),
        retryable,
    }
}

/// Map an error onto the stable CLI exit code.
pub fn exit_code(error: &EmoError) -> u8 {
    match error {
        EmoError::InvalidInput(_) => exit::USAGE,
        EmoError::NotPermitted | EmoError::Unauthorized => exit::DENIED,
        // Approval is unavailable, not denied by policy. The send never
        // happened, so it is a usage problem rather than a permission one.
        EmoError::HumanApprovalUnavailable => exit::USAGE,
        // A required confirmation and a rejected confirmation are both usage
        // problems: the caller must prepare a fresh approval.
        EmoError::SendConfirmationRequired | EmoError::InvalidSendConfirmation => exit::USAGE,
        EmoError::NotFound | EmoError::DesktopNotFound(_) => exit::NOT_FOUND,
        EmoError::TimedOut => exit::TIMEOUT,
        EmoError::Cancelled => exit::CANCELLED,
        EmoError::WaiterLimit
        | EmoError::MessageTooLarge { .. }
        | EmoError::BudgetExceeded { .. } => exit::LIMIT,
        EmoError::Unavailable
        | EmoError::DaemonIncompatible
        | EmoError::IpcDisconnected
        | EmoError::DaemonStopping => exit::UNAVAILABLE,
        _ => exit::INTERNAL,
    }
}

pub fn success(operation: Operation, data: Data, request_id: impl Into<String>) -> Envelope<Data> {
    Envelope {
        ok: true,
        data: Some(data),
        error: None,
        meta: Meta {
            protocol: ENVELOPE_PROTOCOL,
            operation,
            request_id: request_id.into(),
        },
    }
}

pub fn failure(
    operation: Operation,
    error: &EmoError,
    request_id: impl Into<String>,
) -> Envelope<Data> {
    Envelope {
        ok: false,
        data: None,
        error: Some(api_error_for(operation, error)),
        meta: Meta {
            protocol: ENVELOPE_PROTOCOL,
            operation,
            request_id: request_id.into(),
        },
    }
}

fn limit_of(request: &ReadRequest) -> usize {
    request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// A closed connection during a wait means the daemon went away.
fn map_wait_disconnect(error: EmoError) -> EmoError {
    match error {
        EmoError::IpcDisconnected => EmoError::DaemonStopping,
        other => other,
    }
}

/// Generate the request id used in the stable CLI envelope.
pub fn new_request_id(operation: Operation) -> String {
    let mut bytes = [0_u8; 8];
    use rand::RngCore;
    rand::rng().fill_bytes(&mut bytes);
    format!("{}-{}", operation_code(operation), hex::encode(bytes))
}

/// Generate a wait id suitable for [`Application::wait_with_id`].
pub fn new_wait_id() -> String {
    let mut bytes = [0_u8; 8];
    use rand::RngCore;
    rand::rng().fill_bytes(&mut bytes);
    format!("wait-{}", hex::encode(bytes))
}

fn validate_wait_id(wait_id: &str) -> Result<(), EmoError> {
    if wait_id.is_empty() || wait_id.len() > 128 {
        return Err(EmoError::InvalidInput(
            "wait_id must be 1..=128 bytes".into(),
        ));
    }
    Ok(())
}

fn operation_code(operation: Operation) -> &'static str {
    match operation {
        Operation::Unknown => "unknown",
        Operation::Setup => "setup",
        Operation::DaemonStatus => "status",
        Operation::ChannelsList => "channels",
        Operation::MessagesRead => "read",
        Operation::MessagesWait => "wait",
        Operation::MessagesCancel => "cancel-wait",
        Operation::MessagesSend => "send",
        Operation::Doctor => "doctor",
        Operation::DesktopStatus => "desktop-status",
        Operation::DesktopConversations => "desktop-conversations",
        Operation::DesktopConversation => "desktop-conversation",
        Operation::CollabSessions => "collab-sessions",
    }
}

#[cfg(test)]
mod application_tests {
    use super::*;

    #[test]
    fn reference_only_payloads_never_serialize_message_views() {
        let message = MessageView {
            envelope: MessageEnvelope::new(
                "fake",
                "reference-only-conversation",
                "reference-only-message",
                "synthetic-sender",
                emo_core::MessageKind::Text,
                16,
                None,
                Vec::new(),
            ),
            text: Some("body-canary-7b29".into()),
            // The reference-only payload carries no email metadata.
            email: None,
        };
        let read = serde_json::to_value(success(
            Operation::MessagesRead,
            Data::MessageReferences {
                envelopes: vec![message.envelope.clone()],
            },
            "request-reference",
        ))
        .unwrap();
        let serialized = read.to_string();
        assert!(serialized.contains("reference-only-message"));
        assert!(!serialized.contains("body-canary-7b29"));
        assert!(read["data"]["envelopes"].is_array());
        assert!(read["data"].get("messages").is_none());

        let wait = serde_json::to_value(success(
            Operation::MessagesWait,
            Data::WaitReferences {
                envelopes: vec![message.envelope.clone()],
                timed_out: false,
            },
            "request-reference",
        ))
        .unwrap();
        let serialized = wait.to_string();
        assert!(!serialized.contains("body-canary-7b29"));
        assert_eq!(wait["data"]["kind"], "wait_references");
        assert_eq!(wait["data"]["timed_out"], false);
    }

    #[test]
    fn send_failures_are_never_retryable() {
        for error in [
            EmoError::Unavailable,
            EmoError::IpcDisconnected,
            EmoError::TimedOut,
            EmoError::DaemonStopping,
            EmoError::Cancelled,
            EmoError::BudgetExceeded { scope: "send" },
            EmoError::WaiterLimit,
            EmoError::InvalidInput("invalid send".into()),
            EmoError::Channel("ambiguous channel failure".into()),
        ] {
            assert!(!api_error_for(Operation::MessagesSend, &error).retryable);
        }
        assert!(api_error_for(Operation::MessagesRead, &EmoError::Unavailable).retryable);
        assert!(
            !api_error_for(
                Operation::MessagesRead,
                &EmoError::InvalidInput("bad cursor".into())
            )
            .retryable
        );
    }
}
