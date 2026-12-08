//! Reference-only domain types for emo.
//!
//! Plaintext is held in [`SecretBytes`] and zeroized when dropped. Envelopes,
//! IPC views, store facts, and logs carry references and metadata only.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Maximum UTF-8 bytes for any single envelope identifier or reference.
///
/// Platform message, conversation, sender-hash, reply, and mention identifiers
/// are short. Rejecting larger values at validation prevents untrusted
/// plugin-provided references from being retained by the host or fact store.
pub const MAX_IDENTIFIER_BYTES: usize = 512;

pub mod config;
pub mod line;

#[derive(Debug, thiserror::Error)]
pub enum EmoError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("message exceeds policy limit of {limit} bytes")]
    MessageTooLarge { size: usize, limit: usize },
    #[error("rate budget exceeded for {scope}")]
    BudgetExceeded { scope: &'static str },
    #[error("channel or conversation is not permitted by policy")]
    NotPermitted,
    #[error("human approval is unavailable for this operation")]
    HumanApprovalUnavailable,
    #[error("explicit per-send confirmation is required")]
    SendConfirmationRequired,
    #[error("send confirmation is invalid, expired, or already used")]
    InvalidSendConfirmation,
    #[error(
        "channel authorization was revoked or is unavailable; do not retry or reapprove automatically"
    )]
    ChannelAuthorizationRevoked,
    #[error("desktop connector {state:?}: {reason:?}")]
    Desktop {
        state: DesktopConnectorState,
        reason: DesktopReasonCode,
    },
    #[error("desktop connector operation is unsupported")]
    DesktopUnsupported,
    #[error("desktop connector was not found: {0}")]
    DesktopNotFound(String),
    #[error("desktop connector internal error: {0}")]
    DesktopInternal(String),
    #[error("channel operation failed: {0}")]
    Channel(String),
    #[error("requested channel is not configured or cannot perform this operation")]
    ChannelUnavailable,
    #[error("daemon IPC failed: {0}")]
    Ipc(String),
    #[error("daemon IPC connection closed")]
    IpcDisconnected,
    #[error("delivery outcome is unknown; do not retry or reapprove automatically")]
    DeliveryOutcomeUnknown,
    #[error(
        "message was sent but the task fact could not be recorded; sent reference {sent:?}; do not retry or reapprove automatically"
    )]
    SentButRecordingFailed { sent: SentRef },
    #[error("daemon authorization failed")]
    Unauthorized,
    #[error("request timed out")]
    TimedOut,
    #[error("request was cancelled")]
    Cancelled,
    #[error("daemon waiter limit reached")]
    WaiterLimit,
    #[error("daemon is stopping")]
    DaemonStopping,
    #[error("requested item was not found")]
    NotFound,
    #[error("daemon is unavailable")]
    Unavailable,
    #[error(
        "daemon does not advertise the required WeChat detection-only contract; stop the old daemon on the same home, confirm exit and lock release, then start and verify the new binary"
    )]
    DaemonIncompatible,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type EmoResult<T> = Result<T, EmoError>;

/// Plaintext bytes with redacted debug output and zeroization on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Zeroizing<Vec<u8>>);

impl SecretBytes {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(Zeroizing::new(bytes.into()))
    }

    pub fn from_text(text: impl Into<String>) -> Self {
        Self::new(text.into().into_bytes())
    }

    /// Takes ownership of an already-zeroizing byte buffer without copying it.
    pub fn from_zeroizing(bytes: Zeroizing<Vec<u8>>) -> Self {
        Self(bytes)
    }

    /// Move text out of a zeroizing owner without making a plaintext copy.
    pub fn from_zeroizing_text(mut text: Zeroizing<String>) -> Self {
        Self(Zeroizing::new(std::mem::take(&mut *text).into_bytes()))
    }

    pub fn to_base64_zeroizing(&self) -> Zeroizing<String> {
        Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(self.as_bytes()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Hash suitable for logs and correlations. Never hashes are logged alone
    /// when they could be used to correlate sensitive content across systems.
    pub fn hash(&self) -> String {
        hash_bytes(self.as_bytes())
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretBytes")
            .field("len", &self.len())
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Join protocol fragments without reallocating a buffer holding credentials.
pub fn join_secret_strings(parts: &[&str]) -> Zeroizing<String> {
    let mut joined = Zeroizing::new(String::with_capacity(
        parts.iter().map(|part| part.len()).sum(),
    ));
    for part in parts {
        joined.push_str(part);
    }
    joined
}

/// Decode a raw JSON string into one wiping allocation. Callers should use a
/// borrowed raw JSON value so the parser does not unescape into ordinary scratch.
pub fn decode_secret_json_string(raw: &str) -> Option<Zeroizing<String>> {
    let mut remaining = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut output = Zeroizing::new(String::with_capacity(remaining.len()));
    while let Some((prefix, escape)) = remaining.split_once('\\') {
        output.push_str(prefix);
        let character = match *escape.as_bytes().first()? {
            b'u' => {
                let (first, rest) = decode_code_unit(escape)?;
                remaining = rest;
                let second = if (0xD800..=0xDBFF).contains(&first) {
                    let (second, rest) = decode_code_unit(remaining.strip_prefix('\\')?)?;
                    if !(0xDC00..=0xDFFF).contains(&second) {
                        return None;
                    }
                    remaining = rest;
                    Some(second)
                } else {
                    None
                };
                output.push(
                    char::decode_utf16(std::iter::once(first).chain(second))
                        .next()?
                        .ok()?,
                );
                continue;
            }
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            _ => return None,
        };
        output.push(character);
        remaining = &escape[1..];
    }
    output.push_str(remaining);
    Some(output)
}

fn decode_code_unit(escape: &str) -> Option<(u16, &str)> {
    let escape = escape.strip_prefix('u')?;
    let (hex, rest) = escape.split_at_checked(4)?;
    Some((u16::from_str_radix(hex, 16).ok()?, rest))
}

/// Plaintext text with redacted debug output and zeroization on drop.
///
/// Serialization is intentionally transparent so an authorized local IPC
/// response can carry a one-time confirmation code. Deserialization moves or
/// copies the input directly into zeroizing storage without an intermediate
/// owned plaintext clone.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    pub fn from_text(value: &str) -> Self {
        let mut owned = Zeroizing::new(String::with_capacity(value.len()));
        owned.push_str(value);
        Self(owned)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::ops::Deref for SecretString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::from_text(value)
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<Zeroizing<String>> for SecretString {
    fn from(value: Zeroizing<String>) -> Self {
        Self(value)
    }
}

impl std::str::FromStr for SecretString {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_text(value))
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretString")
            .field("len", &self.len())
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Serialize for SecretString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SecretStringVisitor;

        impl<'de> serde::de::Visitor<'de> for SecretStringVisitor {
            type Value = SecretString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a secret string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(SecretString::from_text(value))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(SecretString::new(value))
            }
        }

        deserializer.deserialize_str(SecretStringVisitor)
    }
}

impl zeroize::Zeroize for SecretString {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    File,
    Image,
    Unsupported,
}

/// References and metadata only. There is deliberately no body or text field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub source: String,
    pub conversation_id: String,
    pub message_id: String,
    pub timestamp: i64,
    pub sender_hash: String,
    pub kind: MessageKind,
    pub size: usize,
    pub reply_to: Option<String>,
    pub mentions: Vec<String>,
}

impl Envelope {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: impl Into<String>,
        conversation_id: impl Into<String>,
        message_id: impl Into<String>,
        sender: &str,
        kind: MessageKind,
        size: usize,
        reply_to: Option<String>,
        mentions: Vec<String>,
    ) -> Self {
        Self {
            source: source.into(),
            conversation_id: conversation_id.into(),
            message_id: message_id.into(),
            timestamp: now_unix_ms(),
            sender_hash: hash_bytes(sender.as_bytes()),
            kind,
            size,
            reply_to,
            mentions,
        }
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.source.is_empty()
            || self.conversation_id.is_empty()
            || self.message_id.is_empty()
            || self.sender_hash.is_empty()
        {
            return Err(EmoError::InvalidInput(
                "envelope references must not be empty".into(),
            ));
        }
        if self.size > DEFAULT_MAX_MESSAGE_BYTES {
            return Err(EmoError::MessageTooLarge {
                size: self.size,
                limit: DEFAULT_MAX_MESSAGE_BYTES,
            });
        }
        // Identifier bytes are bounded, not just identifier counts. A hostile
        // adapter must not be able to pin arbitrary memory with one long
        // reference that the host retains in the ring or the fact store.
        if self.source.len() > MAX_IDENTIFIER_BYTES
            || self.conversation_id.len() > MAX_IDENTIFIER_BYTES
            || self.message_id.len() > MAX_IDENTIFIER_BYTES
            || self.sender_hash.len() > MAX_IDENTIFIER_BYTES
            || self
                .reply_to
                .as_ref()
                .is_some_and(|reply| reply.len() > MAX_IDENTIFIER_BYTES)
            || self
                .mentions
                .iter()
                .any(|mention| mention.len() > MAX_IDENTIFIER_BYTES)
        {
            return Err(EmoError::InvalidInput(
                "envelope reference exceeds the identifier limit".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    pub file_key: String,
    pub file_name: Option<String>,
    pub message_id: String,
    pub file_type: Option<String>,
}

/// Plaintext exists only for the lifetime of this value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub envelope: Envelope,
    pub body: SecretBytes,
    pub attachments: Vec<AttachmentRef>,
}

impl InboundMessage {
    pub fn new(envelope: Envelope, body: SecretBytes) -> Self {
        Self {
            envelope,
            body,
            attachments: Vec::new(),
        }
    }

    pub fn validate(&self) -> EmoResult<()> {
        self.envelope.validate()?;
        if self.envelope.size != self.body.len() {
            return Err(EmoError::InvalidInput(
                "envelope size does not match plaintext length".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboundMessage {
    pub channel: String,
    pub conversation_id: String,
    pub body: SecretBytes,
    pub reply_to: Option<String>,
}

impl OutboundMessage {
    pub fn text(
        channel: impl Into<String>,
        conversation_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            body: SecretBytes::from_text(text),
            reply_to: None,
        }
    }

    pub fn file(
        channel: impl Into<String>,
        conversation_id: impl Into<String>,
        path: impl AsRef<std::path::Path>,
    ) -> EmoResult<Self> {
        Self::file_with_root(channel, conversation_id, path, None)
    }

    /// Read a file only when it is inside `allowed_root`. Both the supplied
    /// path and the root are canonicalized so a symlink inside the root cannot
    /// reach an arbitrary file outside it.
    pub fn file_with_root(
        channel: impl Into<String>,
        conversation_id: impl Into<String>,
        path: impl AsRef<std::path::Path>,
        allowed_root: Option<&std::path::Path>,
    ) -> EmoResult<Self> {
        let path = path.as_ref();
        let canonical = path.canonicalize()?;
        if !canonical.is_file() {
            return Err(EmoError::InvalidInput("not a regular file".into()));
        }
        if let Some(root) = allowed_root {
            let root = root.canonicalize().map_err(|_| EmoError::NotPermitted)?;
            if !canonical.starts_with(root) {
                return Err(EmoError::NotPermitted);
            }
        }
        let metadata = std::fs::metadata(&canonical)?;
        if metadata.len() > DEFAULT_MAX_MESSAGE_BYTES as u64 {
            return Err(EmoError::MessageTooLarge {
                size: metadata.len() as usize,
                limit: DEFAULT_MAX_MESSAGE_BYTES,
            });
        }
        let bytes = std::fs::read(canonical)?;
        Ok(Self {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            body: SecretBytes::new(bytes),
            reply_to: None,
        })
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.channel.is_empty() || self.conversation_id.is_empty() {
            return Err(EmoError::InvalidInput(
                "outbound channel and conversation must not be empty".into(),
            ));
        }
        if self.body.is_empty() {
            return Err(EmoError::InvalidInput("outbound body is empty".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentRef {
    pub channel: String,
    pub conversation_id: String,
    pub message_id: String,
    pub timestamp: i64,
    pub size: usize,
}

/// Opaque server-issued reference for a prepared email. It contains no mail
/// semantics, addresses, subjects, attachment labels, or body data. It is not
/// an approval token: every external send still requires explicit per-send
/// owner approval in addition to the per-account recipient allowlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailPreparation {
    pub conversation_id: String,
}

/// Metadata-only owner review of one pending external email send. It contains
/// no body, MIME bytes, attachment bytes, or approval capability. Debug output
/// is redacted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailApprovalReview {
    pub account_id: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    pub body_sha256: String,
    pub attachments: Vec<String>,
    pub expires_at_ms: i64,
}

impl std::fmt::Debug for EmailApprovalReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailApprovalReview(<redacted>)")
    }
}

/// Receive side of a channel. Implementations must not log event payloads.
#[async_trait::async_trait]
pub trait EventSource: Send + Sync {
    fn id(&self) -> &str;
    async fn next_event(&self) -> Option<InboundMessage>;

    /// Confirm that the daemon accepted an inbound message. Sources with
    /// host-side deduplication must record the id only after this callback;
    /// rejected or cancelled acceptance therefore leaves redelivery retryable.
    fn acknowledge(&self, _message_id: &str) {}

    /// Tell sources with staged deduplication that host acceptance failed. The
    /// source must leave the id retryable rather than committing it as seen.
    fn reject(&self, _message_id: &str) {}

    async fn shutdown(&self) {}
}

/// Send/download side of a channel.
#[async_trait::async_trait]
pub trait ChannelSender: Send + Sync {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef>;

    async fn send_file(
        &self,
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef>;

    async fn download_file(
        &self,
        attachment: &AttachmentRef,
        destination: &std::path::Path,
    ) -> EmoResult<u64>;
}

#[async_trait::async_trait]
pub trait Channel: EventSource + ChannelSender {
    fn info(&self) -> ChannelInfo;

    /// Metadata-only email view for a message id in the ring. Implementations
    /// must never return bodies, snippets, MIME bytes, attachment bytes,
    /// tokens, or secrets.
    fn email_metadata(&self, _message_id: &str) -> Option<serde_json::Value> {
        None
    }

    /// Bind an outbound request and body to a short-lived, server-owned pending
    /// send. Non-email channels reject preparation.
    async fn prepare_email(
        &self,
        _request: &serde_json::Value,
        _body: &SecretBytes,
        _file_name: Option<&str>,
    ) -> EmoResult<EmailPreparation> {
        Err(EmoError::NotPermitted)
    }

    /// Metadata-only owner review for a pending external email send. This
    /// operation is not exposed through the MCP surface and returns no approval
    /// capability or secret.
    fn email_approval_review(&self, _conversation_id: &str) -> Option<EmailApprovalReview> {
        None
    }

    /// Legacy direct approval entry point. Production channels fail closed:
    /// neither a TTY nor an IPC caller proves human provenance. A future owner
    /// broker must approve through a separate owner-controlled surface and must
    /// never expose its capability through this Harness-facing method.
    async fn approve_email(&self, _conversation_id: &str) -> EmoResult<()> {
        Err(EmoError::HumanApprovalUnavailable)
    }

    /// Check all approval, expiry, and exact-content bindings without consuming
    /// the pending send or charging budget. The daemon uses this immediately
    /// before budget reservation; delivery repeats the checks atomically with
    /// single-use consumption.
    fn authorize_email_send(
        &self,
        _conversation_id: &str,
        _body: &SecretBytes,
        _file_name: Option<&str>,
    ) -> EmoResult<()> {
        Err(EmoError::NotPermitted)
    }

    /// Deliver a server-issued pending send only to owner-allowlisted recipients
    /// after explicit per-send owner approval.
    async fn send_email_prepared(
        &self,
        _conversation_id: &str,
        _body: &SecretBytes,
        _file_name: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::NotPermitted)
    }

    /// Connect outbound network resources. The daemon calls this only after it
    /// has acquired the exclusive per-home lock.
    async fn connect(&self) -> EmoResult<()> {
        Ok(())
    }

    /// Desktop-driven connectors expose a platform-neutral capability surface.
    /// Network channels return `None`.
    fn desktop_connector(&self) -> Option<&dyn DesktopConnector> {
        None
    }

    /// Channels with a human confirmation boundary expose it here. Ordinary
    /// network channels keep the existing direct [`ChannelSender::send_text`]
    /// behavior and return `None`.
    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        None
    }

    /// Channels with an owner-completed interactive login (for example an
    /// official QR scan) expose it here. The surface never returns a
    /// credential; ordinary channels return `None`.
    fn login(&self) -> Option<&dyn LoginChannel> {
        None
    }
}

/// Honest operational readiness for adapters whose public API surface and live
/// account entitlement are separate facts. `None` on [`ChannelInfo`] means a
/// legacy channel that only exposes its connected bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelReadiness {
    MissingCredentials,
    ImplementedButUnverified,
    MissingEntitlement,
    LiveVerified,
}

impl ChannelReadiness {
    pub fn code(self) -> &'static str {
        match self {
            Self::MissingCredentials => "missing_credentials",
            Self::ImplementedButUnverified => "implemented_but_unverified",
            Self::MissingEntitlement => "missing_entitlement",
            Self::LiveVerified => "live_verified",
        }
    }
}

/// State reported by an owner-completed interactive login flow. It describes
/// only the login handshake; it never carries a token or other credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    Waiting,
    Scanned,
    NeedsVerifyCode,
    Connected,
    AlreadyConnected,
    Expired,
    VerifyCodeBlocked,
    Failed,
}

impl LoginState {
    pub fn code(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Scanned => "scanned",
            Self::NeedsVerifyCode => "needs_verify_code",
            Self::Connected => "connected",
            Self::AlreadyConnected => "already_connected",
            Self::Expired => "expired",
            Self::VerifyCodeBlocked => "verify_code_blocked",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Connected
                | Self::AlreadyConnected
                | Self::Expired
                | Self::VerifyCodeBlocked
                | Self::Failed
        )
    }
}

/// Start of an interactive owner login. `qr_url` is the official QR payload to
/// render; `login_id` is an opaque handle for later status calls. Neither field
/// is a credential, and no bot token is returned to an IPC caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStart {
    pub channel: String,
    pub login_id: String,
    pub qr_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_ms: Option<i64>,
}

/// One status observation for an interactive login. This type deliberately has
/// no credential field: the daemon keeps the confirmed token in memory and
/// never crosses the IPC boundary with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStatusView {
    pub channel: String,
    pub login_id: String,
    pub state: LoginState,
    pub needs_verify_code: bool,
    pub message: String,
}

/// Owner-completed interactive login surface. Channels that support an
/// out-of-band QR/PIN handshake implement this so the daemon and CLI can drive
/// it without exposing credentials over IPC.
#[async_trait::async_trait]
pub trait LoginChannel: Send + Sync {
    async fn login_start(&self) -> EmoResult<LoginStart>;

    /// Observe one status step. `verify_code` is the phone-displayed PIN and is
    /// only forwarded when the server asks for it; implementations must not
    /// retain it beyond the request.
    async fn login_status(
        &self,
        login_id: &str,
        verify_code: Option<&str>,
    ) -> EmoResult<LoginStatusView>;

    /// Revoke the current session, zeroizing any in-memory credential.
    async fn logout(&self) -> EmoResult<()>;
}

/// Content-free preview returned before a confirmed send. The one-time
/// confirmation code is deliberately redacted from `Debug`; it is displayed
/// only by the explicit human CLI flow.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendPreview {
    pub channel: String,
    pub conversation_id: String,
    pub target_display: String,
    pub body_size: usize,
    pub body_hash: String,
    pub approval_id: String,
    pub confirmation_code: SecretString,
    pub expires_unix_ms: i64,
}

/// Stable client-facing send outcomes. Approval creation is deliberately a
/// non-success outcome: it proves only that a bounded in-memory approval exists,
/// never that a message was sent or delivered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SendOutcome {
    Sent {
        sent: SentRef,
    },
    SentButRecordingFailed {
        sent: SentRef,
    },
    ApprovalPending {
        sent: bool,
        delivered: bool,
        preview: SendPreview,
    },
    NotSent {
        sent: bool,
        delivered: bool,
        reason: &'static str,
    },
}

impl SendOutcome {
    pub fn sent(sent: SentRef) -> Self {
        Self::Sent { sent }
    }

    pub fn sent_but_recording_failed(sent: SentRef) -> Self {
        Self::SentButRecordingFailed { sent }
    }

    pub fn approval_pending(preview: SendPreview) -> Self {
        Self::ApprovalPending {
            sent: false,
            delivered: false,
            preview,
        }
    }

    pub fn not_sent(reason: &'static str) -> Self {
        Self::NotSent {
            sent: false,
            delivered: false,
            reason,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(
            self,
            Self::Sent { .. } | Self::SentButRecordingFailed { .. }
        )
    }
}

impl fmt::Debug for SendPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendPreview")
            .field("channel", &self.channel)
            .field("conversation_id", &"<redacted>")
            .field("target_display", &"<redacted>")
            .field("body_size", &self.body_size)
            .field("body_hash", &"<redacted>")
            .field("approval_id", &"<redacted>")
            .field("confirmation_code", &"<redacted>")
            .field("expires_unix_ms", &self.expires_unix_ms)
            .finish()
    }
}

/// A per-send human confirmation boundary. Implementations keep pending
/// approvals in bounded volatile memory, bind them to the exact target and
/// body hash, expire them quickly, and consume them before any network send.
/// [`SendApprovalChannel::send_text_confirmed`] must repeat validation even
/// after a successful [`SendApprovalChannel::validate_send_confirmation`]
/// because another caller may consume or expire the approval in between.
#[async_trait::async_trait]
pub trait SendApprovalChannel: Send + Sync {
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview>;

    /// Validate a prepared send without consuming the approval or touching the
    /// network. The daemon calls this before attempting atomic budget admission
    /// so invalid confirmation attempts cannot throttle legitimate sends.
    async fn validate_send_confirmation(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<()>;

    /// Consume the one-time approval and perform the caller's budget admission
    /// before any network I/O. Only the caller that atomically consumes the
    /// approval may invoke `admit`; concurrent replays must fail without
    /// charging budget or sending. If admission fails, the approval stays
    /// consumed and no send is attempted, so the operator must prepare a fresh
    /// approval rather than risk a replay.
    async fn send_text_confirmed_with_admission<'a>(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
        admit: Box<dyn FnOnce() -> EmoResult<()> + Send + 'a>,
    ) -> EmoResult<SentRef>;

    async fn send_text_confirmed(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<SentRef>;
}

/// Explicit operational state for a local desktop connector. A desktop UI is
/// not a reliable network resource: the screen can lock, permission can be
/// revoked, the app can quit, or an update can change the accessibility tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopConnectorState {
    NeedsPermission,
    AppNotRunning,
    Locked,
    Ready,
    UnsupportedVersion,
    Error,
}

impl DesktopConnectorState {
    pub fn code(self) -> &'static str {
        match self {
            Self::NeedsPermission => "needs_permission",
            Self::AppNotRunning => "app_not_running",
            Self::Locked => "locked",
            Self::Ready => "ready",
            Self::UnsupportedVersion => "unsupported_version",
            Self::Error => "error",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "needs_permission" => Self::NeedsPermission,
            "app_not_running" => Self::AppNotRunning,
            "locked" => Self::Locked,
            "ready" => Self::Ready,
            "unsupported_version" => Self::UnsupportedVersion,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

/// Stable, content-free reason code. Logs may contain this code and the state,
/// never accessibility text, contact names, group names, or message bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopReasonCode {
    None,
    OptInRequired,
    AccessibilityPermissionDenied,
    AccessibilityPermissionUnknown,
    ScreenLocked,
    LockStateUnknown,
    AppNotRunning,
    UnsupportedAppVersion,
    VersionUnknown,
    AccessibilityTreeUnavailable,
    UiStructureUnrecognized,
    /// This release allows only content-free detection for this connector.
    DesktopOperationsPaused,
    UnsupportedHost,
    NoActiveConversation,
    SendTargetNotAllowed,
    UnstableTargetIdentity,
    ActiveTargetMismatch,
    DraftMismatch,
    DraftNotEmpty,
    SendControlUnavailable,
    /// The caller's display name matched no visible conversation.
    DesktopTargetNotFound,
    /// The caller's display name matched more than one visible conversation.
    DesktopTargetAmbiguous,
    /// A desktop text send was requested without a caller-provided display
    /// name, or with one that normalizes to nothing.
    ExplicitTargetLabelRequired,
    SendUnverified,
    /// The send control was pressed, but the new outgoing bubble could not be
    /// confirmed. This is deliberately distinct from any pre-press rejection:
    /// the message may have been sent, so callers must not auto-retry.
    SendConfirmationMissing,
    InternalError,
}

impl DesktopReasonCode {
    pub fn code(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OptInRequired => "opt_in_required",
            Self::AccessibilityPermissionDenied => "accessibility_permission_denied",
            Self::AccessibilityPermissionUnknown => "accessibility_permission_unknown",
            Self::ScreenLocked => "screen_locked",
            Self::LockStateUnknown => "lock_state_unknown",
            Self::AppNotRunning => "app_not_running",
            Self::UnsupportedAppVersion => "unsupported_app_version",
            Self::VersionUnknown => "version_unknown",
            Self::AccessibilityTreeUnavailable => "accessibility_tree_unavailable",
            Self::UiStructureUnrecognized => "ui_structure_unrecognized",
            Self::DesktopOperationsPaused => "desktop_operations_paused",
            Self::UnsupportedHost => "unsupported_host",
            Self::NoActiveConversation => "no_active_conversation",
            Self::SendTargetNotAllowed => "send_target_not_allowed",
            Self::UnstableTargetIdentity => "unstable_target_identity",
            Self::ActiveTargetMismatch => "active_target_mismatch",
            Self::DraftMismatch => "draft_mismatch",
            Self::DraftNotEmpty => "draft_not_empty",
            Self::SendControlUnavailable => "send_control_unavailable",
            Self::DesktopTargetNotFound => "desktop_target_not_found",
            Self::DesktopTargetAmbiguous => "desktop_target_ambiguous",
            Self::ExplicitTargetLabelRequired => "explicit_target_label_required",
            Self::SendUnverified => "send_unverified",
            Self::SendConfirmationMissing => "send_confirmation_missing",
            Self::InternalError => "internal_error",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "none" => Self::None,
            "opt_in_required" => Self::OptInRequired,
            "accessibility_permission_denied" => Self::AccessibilityPermissionDenied,
            "accessibility_permission_unknown" => Self::AccessibilityPermissionUnknown,
            "screen_locked" => Self::ScreenLocked,
            "lock_state_unknown" => Self::LockStateUnknown,
            "app_not_running" => Self::AppNotRunning,
            "unsupported_app_version" => Self::UnsupportedAppVersion,
            "version_unknown" => Self::VersionUnknown,
            "accessibility_tree_unavailable" => Self::AccessibilityTreeUnavailable,
            "ui_structure_unrecognized" => Self::UiStructureUnrecognized,
            "desktop_operations_paused" => Self::DesktopOperationsPaused,
            "unsupported_host" => Self::UnsupportedHost,
            "no_active_conversation" => Self::NoActiveConversation,
            "send_target_not_allowed" => Self::SendTargetNotAllowed,
            "unstable_target_identity" => Self::UnstableTargetIdentity,
            "active_target_mismatch" => Self::ActiveTargetMismatch,
            "draft_mismatch" => Self::DraftMismatch,
            "draft_not_empty" => Self::DraftNotEmpty,
            "send_control_unavailable" => Self::SendControlUnavailable,
            "desktop_target_not_found" => Self::DesktopTargetNotFound,
            "desktop_target_ambiguous" => Self::DesktopTargetAmbiguous,
            "explicit_target_label_required" => Self::ExplicitTargetLabelRequired,
            "send_unverified" => Self::SendUnverified,
            "send_confirmation_missing" => Self::SendConfirmationMissing,
            "internal_error" => Self::InternalError,
            _ => return None,
        })
    }
}

/// Which operations the connector advertises. Capabilities are false unless
/// the connector is ready and the owner has configured an explicit send
/// allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopCapabilities {
    pub list_visible_conversations: bool,
    pub read_visible_conversation: bool,
    pub send_text: bool,
}

impl DesktopCapabilities {
    pub fn none() -> Self {
        Self {
            list_visible_conversations: false,
            read_visible_conversation: false,
            send_text: false,
        }
    }

    pub fn ready(send_text: bool) -> Self {
        Self {
            list_visible_conversations: true,
            read_visible_conversation: true,
            send_text,
        }
    }
}

/// Whether a desktop connector completely traversed the accessibility tree.
/// Any result other than `Complete` fails structural readiness closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopTreeTraversalStatus {
    NotAttempted,
    Complete,
    DepthExhausted,
    NodeBudgetExhausted,
    ChildEnumerationFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopGateStatus {
    Pass,
    Blocked,
    Unverified,
}

/// One named, content-free structural diagnostic gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopDiagnosticGate {
    pub name: String,
    pub status: DesktopGateStatus,
}

/// Metadata-only diagnostics produced inside the process that performed the
/// desktop observation. This intentionally has no labels, identifiers, drafts,
/// message bodies, or other accessibility strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopStructuralDiagnostics {
    pub observer_process_id: u32,
    pub traversal: DesktopTreeTraversalStatus,
    pub ax_tree_complete: bool,
    pub node_count: usize,
    pub visible_row_count: usize,
    pub conversation_count: usize,
    pub identity_count: usize,
    pub selected_count: usize,
    pub composer_empty: Option<bool>,
    pub send_control_count: usize,
    pub send_structure_ready: bool,
    pub gates: Vec<DesktopDiagnosticGate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopStatus {
    pub connector: String,
    pub state: DesktopConnectorState,
    pub reason: DesktopReasonCode,
    pub capabilities: DesktopCapabilities,
    /// Bundle version reported by the operating system. No UI text.
    pub app_version: Option<String>,
    /// Optional process-specific structural metadata. Connectors that do not
    /// expose it keep `None`; no UI text is ever carried here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<DesktopStructuralDiagnostics>,
}

impl DesktopStatus {
    pub fn new(
        connector: impl Into<String>,
        state: DesktopConnectorState,
        reason: DesktopReasonCode,
        capabilities: DesktopCapabilities,
        app_version: Option<String>,
    ) -> Self {
        Self {
            connector: connector.into(),
            state,
            reason,
            capabilities,
            app_version,
            diagnostics: None,
        }
    }

    pub fn with_diagnostics(mut self, diagnostics: DesktopStructuralDiagnostics) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }
}

/// A visible, user-identifiable conversation. `target_id` is a stable hash of
/// UI identity and is safe for logs and allowlists. `label` is untrusted,
/// UI-derived text: it must only be returned to an authorized Harness and must
/// never be logged or persisted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopConversation {
    pub target_id: String,
    pub label: Option<String>,
}

impl fmt::Debug for DesktopConversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopConversation")
            .field("target_id", &self.target_id)
            .field(
                "label",
                &self
                    .label
                    .as_ref()
                    .map(|label| RedactedText { len: label.len() }),
            )
            .finish()
    }
}

/// One observation of the currently open conversation. Bodies live only in
/// this value and in `MessageView`; nothing here is written to disk.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopConversationView {
    pub target_id: String,
    pub label: Option<String>,
    pub messages: Vec<MessageView>,
}

impl fmt::Debug for DesktopConversationView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopConversationView")
            .field("target_id", &self.target_id)
            .field(
                "label",
                &self
                    .label
                    .as_ref()
                    .map(|label| RedactedText { len: label.len() }),
            )
            .field("messages", &self.messages)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopFailure {
    pub state: DesktopConnectorState,
    pub reason: DesktopReasonCode,
}

impl DesktopFailure {
    pub fn new(state: DesktopConnectorState, reason: DesktopReasonCode) -> Self {
        Self { state, reason }
    }

    pub fn error(state: DesktopConnectorState, reason: DesktopReasonCode) -> EmoError {
        EmoError::Desktop { state, reason }
    }
}

/// Platform-neutral surface for an opt-in desktop connector. Implementations
/// must fail closed: if state, target, draft, or send control cannot be
/// verified, they return [`DesktopFailure`] instead of sending.
pub trait DesktopConnector: Send + Sync {
    fn id(&self) -> &str;
    fn status(&self) -> DesktopStatus;
    fn list_visible_conversations(&self) -> Result<Vec<DesktopConversation>, DesktopFailure>;
    fn read_visible_conversation(&self) -> Result<DesktopConversationView, DesktopFailure>;
    /// Send only to an explicitly chosen visible conversation. `target_id` is
    /// the opaque conversation identity and `target_label` is the caller's
    /// exact display name; implementations must cross-check both and fail
    /// closed on any ambiguity. The body stays in memory.
    fn send_text_verified(
        &self,
        target_id: &str,
        target_label: &str,
        text: &SecretBytes,
    ) -> Result<SentRef, DesktopFailure>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelInfo {
    pub id: String,
    pub display_name: String,
    pub connected: bool,
    /// True when the channel is usable but has quarantined or skipped work.
    #[serde(default)]
    pub degraded: bool,
    pub can_send_text: bool,
    pub can_send_file: bool,
    pub can_download: bool,
    /// Optional honest readiness marker. `None` means the channel does not
    /// distinguish "implemented" from "verified" and only exposes `connected`.
    pub readiness: Option<ChannelReadiness>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationInfo {
    pub source: String,
    pub conversation_id: String,
    pub last_activity: i64,
    pub message_count: usize,
}

/// Message returned to an authorized harness. It contains plaintext only in the
/// IPC response; it is never persisted or logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageView {
    pub envelope: Envelope,
    pub text: Option<String>,
    /// Metadata-only email view. No body, snippet, MIME bytes, attachment
    /// bytes, token, or secret is allowed here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<serde_json::Value>,
}

impl MessageView {
    pub fn without_email(envelope: Envelope, text: Option<String>) -> Self {
        Self {
            envelope,
            text,
            email: None,
        }
    }
}

impl fmt::Debug for MessageView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageView")
            .field("envelope", &self.envelope)
            .field(
                "text",
                &self
                    .text
                    .as_ref()
                    .map(|text| RedactedText { len: text.len() }),
            )
            .finish()
    }
}

struct RedactedText {
    len: usize,
}

impl fmt::Debug for RedactedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted; {} bytes>", self.len)
    }
}

impl Drop for MessageView {
    fn drop(&mut self) {
        if let Some(text) = self.text.as_mut() {
            use zeroize::Zeroize;
            text.zeroize();
        }
    }
}

impl From<InboundMessage> for MessageView {
    fn from(message: InboundMessage) -> Self {
        let text = match message.envelope.kind {
            MessageKind::Text | MessageKind::Unsupported => {
                Some(String::from_utf8_lossy(message.body.as_bytes()).into_owned())
            }
            MessageKind::File | MessageKind::Image => None,
        };
        Self {
            envelope: message.envelope,
            text,
            email: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateBudget {
    pub per_minute: u32,
    pub per_hour: u32,
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub allow_send: bool,
    pub allowed_channels: Vec<String>,
    pub allowed_conversations: Vec<String>,
    pub max_message_bytes: usize,
    pub rate: RateBudget,
}

impl Default for Policy {
    /// Sending is opt-in. Empty allowlists narrow an already-enabled policy;
    /// they never enable sending by themselves.
    fn default() -> Self {
        Self {
            allow_send: false,
            allowed_channels: Vec::new(),
            allowed_conversations: Vec::new(),
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            rate: RateBudget {
                per_minute: 60,
                per_hour: 1_000,
            },
        }
    }
}

impl Policy {
    pub fn permits_channel(&self, channel: &str) -> bool {
        self.allow_send
            && (self.allowed_channels.is_empty()
                || self
                    .allowed_channels
                    .iter()
                    .any(|candidate| candidate == channel))
    }

    pub fn permits_conversation(&self, conversation_id: &str) -> bool {
        self.allowed_conversations.is_empty()
            || self
                .allowed_conversations
                .iter()
                .any(|candidate| candidate == conversation_id)
    }

    /// Require exact owner-configured channel and conversation grants.
    ///
    /// Unlike the default allowlist behavior, empty lists and wildcard entries
    /// never grant access. The daemon uses this stricter boundary for channels
    /// whose credentials alone must not authorize outbound traffic.
    pub fn permits_explicit_grant(&self, channel: &str, conversation_id: &str) -> bool {
        self.allow_send
            && self
                .allowed_channels
                .iter()
                .any(|candidate| candidate == channel)
            && self
                .allowed_conversations
                .iter()
                .any(|candidate| candidate == conversation_id)
    }

    pub fn check_size(&self, size: usize) -> EmoResult<()> {
        if size > self.max_message_bytes {
            return Err(EmoError::MessageTooLarge {
                size,
                limit: self.max_message_bytes,
            });
        }
        Ok(())
    }
}

/// Sliding-window budget. Keeps timestamps only, never message metadata.
#[derive(Debug, Default)]
pub struct BudgetTracker {
    minute: std::collections::VecDeque<i64>,
    hour: std::collections::VecDeque<i64>,
}

impl BudgetTracker {
    pub fn check_and_record(&mut self, budget: RateBudget, now: i64) -> EmoResult<()> {
        while self.minute.front().is_some_and(|ts| *ts <= now - 60_000) {
            self.minute.pop_front();
        }
        while self.hour.front().is_some_and(|ts| *ts <= now - 3_600_000) {
            self.hour.pop_front();
        }
        if self.minute.len() as u32 >= budget.per_minute
            || self.hour.len() as u32 >= budget.per_hour
        {
            return Err(EmoError::BudgetExceeded { scope: "send" });
        }
        self.minute.push_back(now);
        self.hour.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(size: usize) -> Envelope {
        Envelope::new(
            "fake",
            "conv-1",
            "msg-1",
            "sender-1",
            MessageKind::Text,
            size,
            None,
            Vec::new(),
        )
    }

    #[test]
    fn envelope_has_no_plaintext_field() {
        let encoded = serde_json::to_value(envelope(42)).unwrap();
        let object = encoded.as_object().unwrap();
        for forbidden in ["body", "text", "content", "payload"] {
            assert!(!object.contains_key(forbidden));
        }
    }

    #[test]
    fn secret_bytes_redacts_debug_and_hashes() {
        let secret = SecretBytes::from_text("super-secret");
        assert!(!format!("{secret:?}").contains("super-secret"));
        assert_eq!(secret.hash(), hash_bytes(b"super-secret"));
        assert_eq!(secret.len(), 12);
    }

    #[test]
    fn secret_string_redacts_debug_and_zeroizes_in_place() {
        use zeroize::Zeroize;

        let mut secret = SecretString::from_text("synthetic-confirmation-code");
        let debug = format!("{secret:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("synthetic-confirmation-code"));

        secret.zeroize();
        assert!(secret.is_empty());
    }

    #[test]
    fn secret_string_serde_round_trip_keeps_the_value() {
        let secret = SecretString::from_text("synthetic-confirmation-code");
        let encoded = serde_json::to_string(&secret).unwrap();
        let decoded: SecretString = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, secret);
    }

    fn send_preview() -> SendPreview {
        SendPreview {
            channel: "x".into(),
            conversation_id: "user:private-target".into(),
            target_display: "private target".into(),
            body_size: 12,
            body_hash: "synthetic-hash".into(),
            approval_id: "synthetic-approval".into(),
            confirmation_code: "synthetic-confirmation-code".into(),
            expires_unix_ms: 1,
        }
    }

    fn sent_ref() -> SentRef {
        SentRef {
            channel: "x".into(),
            conversation_id: "user:42".into(),
            message_id: "synthetic-event".into(),
            timestamp: 1,
            size: 5,
        }
    }

    #[test]
    fn send_preview_debug_redacts_content_identifiers_and_approval_state() {
        let debug = format!("{:?}", send_preview());
        assert!(debug.contains("<redacted>"));
        for private in [
            "user:private-target",
            "private target",
            "synthetic-hash",
            "synthetic-approval",
            "synthetic-confirmation-code",
        ] {
            assert!(!debug.contains(private));
        }
    }

    #[test]
    fn approval_pending_is_a_stable_non_success_outcome() {
        let outcome = SendOutcome::approval_pending(send_preview());
        assert!(!outcome.is_success());
        let value = serde_json::to_value(outcome).unwrap();
        assert_eq!(value["status"], "approval_pending");
        assert_eq!(value["sent"], false);
        assert_eq!(value["delivered"], false);
        assert_eq!(
            value["preview"]["confirmation_code"],
            "synthetic-confirmation-code"
        );
    }

    #[test]
    fn confirmed_send_remains_a_distinct_successful_outcome() {
        let sent = sent_ref();
        let outcome = SendOutcome::sent(sent.clone());
        assert!(outcome.is_success());
        let value = serde_json::to_value(outcome).unwrap();
        assert_eq!(value["status"], "sent");
        assert_eq!(value["sent"], serde_json::to_value(sent).unwrap());

        let recording_failed = SendOutcome::sent_but_recording_failed(sent_ref());
        assert!(recording_failed.is_success());
        let value = serde_json::to_value(recording_failed).unwrap();
        assert_eq!(value["status"], "sent_but_recording_failed");
    }

    #[test]
    fn message_view_debug_never_prints_plaintext() {
        let view = MessageView {
            envelope: envelope(7),
            text: Some("body-that-must-not-appear".into()),
            email: None,
        };
        let debug = format!("{view:?}");
        assert!(!debug.contains("body-that-must-not-appear"));
        assert!(debug.contains("msg-1"));
        assert!(debug.contains("redacted"));
    }

    #[test]
    fn inbound_size_must_match_body() {
        let message = InboundMessage::new(envelope(4), SecretBytes::from_text("abc"));
        assert!(message.validate().is_err());
    }

    #[test]
    fn send_confirmation_missing_is_a_distinct_stable_reason() {
        assert_eq!(
            DesktopReasonCode::SendConfirmationMissing.code(),
            "send_confirmation_missing"
        );
        assert_eq!(
            DesktopReasonCode::from_code("send_confirmation_missing"),
            Some(DesktopReasonCode::SendConfirmationMissing)
        );
        assert_ne!(
            DesktopReasonCode::SendConfirmationMissing,
            DesktopReasonCode::SendUnverified
        );
        assert_ne!(
            DesktopReasonCode::SendConfirmationMissing,
            DesktopReasonCode::ActiveTargetMismatch
        );
    }

    #[test]
    fn explicit_desktop_target_reasons_are_stable_and_distinct() {
        for (reason, code) in [
            (
                DesktopReasonCode::DesktopTargetNotFound,
                "desktop_target_not_found",
            ),
            (
                DesktopReasonCode::DesktopTargetAmbiguous,
                "desktop_target_ambiguous",
            ),
            (
                DesktopReasonCode::ExplicitTargetLabelRequired,
                "explicit_target_label_required",
            ),
        ] {
            assert_eq!(reason.code(), code);
            assert_eq!(DesktopReasonCode::from_code(code), Some(reason));
            assert_ne!(reason, DesktopReasonCode::SendTargetNotAllowed);
        }
    }

    #[test]
    fn envelope_rejects_oversized_identifiers() {
        let mut oversized = envelope(1);
        oversized.message_id = "m".repeat(MAX_IDENTIFIER_BYTES + 1);
        assert!(oversized.validate().is_err());

        let mut oversized = envelope(1);
        oversized.conversation_id = "c".repeat(MAX_IDENTIFIER_BYTES + 1);
        assert!(oversized.validate().is_err());

        let mut oversized = envelope(1);
        oversized.source = "s".repeat(MAX_IDENTIFIER_BYTES + 1);
        assert!(oversized.validate().is_err());

        let mut oversized = envelope(1);
        oversized.reply_to = Some("r".repeat(MAX_IDENTIFIER_BYTES + 1));
        assert!(oversized.validate().is_err());

        let mut oversized = envelope(1);
        oversized.mentions = vec!["x".repeat(MAX_IDENTIFIER_BYTES + 1)];
        assert!(oversized.validate().is_err());

        let mut boundary = envelope(1);
        boundary.message_id = "m".repeat(MAX_IDENTIFIER_BYTES);
        assert!(boundary.validate().is_ok());
    }

    #[test]
    fn policy_denies_unknown_channel_and_large_body() {
        let mut policy = Policy {
            allow_send: true,
            allowed_channels: vec!["feishu".into()],
            max_message_bytes: 4,
            ..Policy::default()
        };
        assert!(!policy.permits_channel("other"));
        assert!(policy.check_size(4).is_ok());
        assert!(matches!(
            policy.check_size(5),
            Err(EmoError::MessageTooLarge { .. })
        ));
        policy.allow_send = false;
        assert!(!policy.permits_channel("feishu"));
    }

    #[test]
    fn policy_default_denies_send_until_explicitly_enabled() {
        let policy = Policy::default();
        assert!(!policy.permits_channel("feishu"));
        assert!(policy.permits_conversation("oc_any"));
        let enabled = Policy {
            allow_send: true,
            ..Policy::default()
        };
        assert!(enabled.permits_channel("feishu"));
        let narrowed = Policy {
            allow_send: true,
            allowed_conversations: vec!["oc_favorite".into()],
            ..Policy::default()
        };
        assert!(!narrowed.permits_conversation("oc_any"));
        assert!(narrowed.permits_conversation("oc_favorite"));
        assert!(enabled.permits_channel("feishu"));
    }

    #[test]
    fn explicit_grants_require_exact_channel_and_conversation_entries() {
        let policy = Policy::default();
        assert!(!policy.permits_explicit_grant("line", "user:U123"));

        // Each variant enables sending explicitly, so the assertion below
        // isolates the missing-grant rule instead of the global kill switch.
        let channel_only = Policy {
            allow_send: true,
            allowed_channels: vec!["line".into()],
            ..Policy::default()
        };
        assert!(!channel_only.permits_explicit_grant("line", "user:U123"));

        let conversation_only = Policy {
            allow_send: true,
            allowed_conversations: vec!["user:U123".into()],
            ..Policy::default()
        };
        assert!(!conversation_only.permits_explicit_grant("line", "user:U123"));

        let wildcard = Policy {
            allow_send: true,
            allowed_channels: vec!["*".into()],
            allowed_conversations: vec!["*".into()],
            ..Policy::default()
        };
        assert!(!wildcard.permits_explicit_grant("line", "user:U123"));

        let exact = Policy {
            allow_send: true,
            allowed_channels: vec!["line".into()],
            allowed_conversations: vec!["user:U123".into()],
            ..Policy::default()
        };
        assert!(exact.permits_explicit_grant("line", "user:U123"));
        assert!(!exact.permits_explicit_grant("line", "user:U456"));
        assert!(!exact.permits_explicit_grant("feishu", "user:U123"));

        // The global kill switch still overrides an otherwise exact grant.
        let disabled = Policy {
            allow_send: false,
            ..exact
        };
        assert!(!disabled.permits_explicit_grant("line", "user:U123"));
    }

    #[test]
    fn file_send_root_blocks_paths_outside_and_symlink_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("allowed");
        std::fs::create_dir(&root).unwrap();
        let inside = root.join("ok.txt");
        std::fs::write(&inside, b"ok").unwrap();
        let outside = temp.path().join("secret.txt");
        std::fs::write(&outside, b"secret").unwrap();
        let link = root.join("escape.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert!(OutboundMessage::file_with_root("fake", "c", &inside, Some(&root)).is_ok());
        assert!(matches!(
            OutboundMessage::file_with_root("fake", "c", &outside, Some(&root)),
            Err(EmoError::NotPermitted)
        ));
        #[cfg(unix)]
        assert!(matches!(
            OutboundMessage::file_with_root("fake", "c", &link, Some(&root)),
            Err(EmoError::NotPermitted)
        ));
    }

    #[test]
    fn budget_is_sliding_and_bounded() {
        let budget = RateBudget {
            per_minute: 2,
            per_hour: 3,
        };
        let mut tracker = BudgetTracker::default();
        tracker.check_and_record(budget, 0).unwrap();
        tracker.check_and_record(budget, 1).unwrap();
        assert!(tracker.check_and_record(budget, 2).is_err());
        assert!(tracker.check_and_record(budget, 60_001).is_ok());
    }
}
