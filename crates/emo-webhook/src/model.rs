use std::collections::HashMap;
use std::fmt;

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use emo_core::{
    AttachmentRef, EmoError, EmoResult, InboundMessage, MAX_INBOUND_ATTACHMENTS, MessageKind,
    SecretBytes,
};

use crate::queue::DedupConfig;

type HmacSha256 = Hmac<sha2::Sha256>;

/// Product channel ids are stable. Subject type, application type, scopes, and
/// ingress are connection details and never become additional channel ids.
pub fn is_known_product_channel(channel: &str) -> bool {
    matches!(channel, "douyin" | "kuaishou" | "xiaohongshu" | "instagram")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    #[default]
    Disabled,
    NeedsIngress,
    NeedsPermission,
    Ready,
    Degraded,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionReasonCode {
    #[default]
    None,
    DisabledByConfig,
    IngressMissing,
    PermissionMissing,
    CapabilityUnverified,
    SigningSecretMissing,
    NoCapabilities,
    AdapterUnavailable,
    InternalError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookCapability {
    Challenge,
    InboundEvent,
    SendInSession,
    Recall,
    LeadNotification,
    AttachmentReceive,
    AttachmentSend,
}

/// Every capability is opt-in and every manifest is unverified by default.
/// There is deliberately no generic broadcast or bulk-send capability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapabilityManifest {
    pub verified: bool,
    pub challenge: bool,
    pub inbound_event: bool,
    pub send_in_session: bool,
    pub recall: bool,
    pub lead_notification: bool,
    pub attachment_receive: bool,
    pub attachment_send: bool,
}

impl CapabilityManifest {
    pub fn requested(&self) -> Vec<WebhookCapability> {
        let mut capabilities = Vec::new();
        if self.challenge {
            capabilities.push(WebhookCapability::Challenge);
        }
        if self.inbound_event {
            capabilities.push(WebhookCapability::InboundEvent);
        }
        if self.send_in_session {
            capabilities.push(WebhookCapability::SendInSession);
        }
        if self.recall {
            capabilities.push(WebhookCapability::Recall);
        }
        if self.lead_notification {
            capabilities.push(WebhookCapability::LeadNotification);
        }
        if self.attachment_receive {
            capabilities.push(WebhookCapability::AttachmentReceive);
        }
        if self.attachment_send {
            capabilities.push(WebhookCapability::AttachmentSend);
        }
        capabilities
    }

    /// Returns only capabilities whose permission, verification, and concrete
    /// implementation gates pass. Requested capabilities remain metadata only.
    pub fn effective(
        &self,
        permissions: &PermissionManifest,
        implemented: &[WebhookCapability],
    ) -> Vec<WebhookCapability> {
        if !self.verified || !permissions.satisfied() {
            return Vec::new();
        }
        let effective: Vec<_> = self
            .requested()
            .into_iter()
            .filter(|capability| implemented.contains(capability))
            .collect();
        effective
            .iter()
            .copied()
            .filter(|capability| match capability {
                WebhookCapability::AttachmentReceive => {
                    effective.contains(&WebhookCapability::InboundEvent)
                }
                WebhookCapability::AttachmentSend => {
                    effective.contains(&WebhookCapability::SendInSession)
                }
                _ => true,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionManifest {
    pub required_scopes: Vec<String>,
    pub granted_scopes: Vec<String>,
}

impl PermissionManifest {
    pub fn missing_scopes(&self) -> Vec<String> {
        self.required_scopes
            .iter()
            .filter(|scope| !self.granted_scopes.iter().any(|granted| granted == *scope))
            .cloned()
            .collect()
    }

    pub fn satisfied(&self) -> bool {
        self.missing_scopes().is_empty()
    }
}

/// The address and credentials of a user-owned gateway are intentionally not
/// stored here. `configured` records that the owner supplied an ingress without
/// putting a URL, query string, token, or cookie into diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IngressConfig {
    pub configured: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    pub connection_id: String,
    pub channel: String,
    #[serde(default)]
    pub enabled: bool,
    pub subject_type: String,
    pub application_type: String,
    #[serde(default)]
    pub ingress: IngressConfig,
    #[serde(default)]
    pub permissions: PermissionManifest,
    #[serde(default)]
    pub capabilities: CapabilityManifest,
    /// Environment-variable name only. The secret value is never serialized.
    #[serde(default)]
    pub signing_secret_env: Option<String>,
}

impl ConnectionProfile {
    pub fn new(
        connection_id: impl Into<String>,
        channel: impl Into<String>,
        subject_type: impl Into<String>,
        application_type: impl Into<String>,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            channel: channel.into(),
            enabled: false,
            subject_type: subject_type.into(),
            application_type: application_type.into(),
            ingress: IngressConfig::default(),
            permissions: PermissionManifest::default(),
            capabilities: CapabilityManifest::default(),
            signing_secret_env: None,
        }
    }

    pub fn validate(&self) -> EmoResult<()> {
        validate_identifier("connection_id", &self.connection_id)?;
        if !is_known_product_channel(&self.channel) {
            return Err(EmoError::InvalidInput("unknown product channel".into()));
        }
        validate_label("subject_type", &self.subject_type)?;
        validate_label("application_type", &self.application_type)?;
        for scope in self
            .permissions
            .required_scopes
            .iter()
            .chain(self.permissions.granted_scopes.iter())
        {
            validate_identifier("scope", scope)?;
        }
        if let Some(name) = &self.signing_secret_env {
            validate_identifier("signing_secret_env", name)?;
        }
        if self.capabilities.attachment_receive && !self.capabilities.inbound_event {
            return Err(EmoError::InvalidInput(
                "attachment_receive requires inbound_event".into(),
            ));
        }
        if self.capabilities.attachment_send && !self.capabilities.send_in_session {
            return Err(EmoError::InvalidInput(
                "attachment_send requires send_in_session".into(),
            ));
        }
        Ok(())
    }

    pub fn configured_status(&self) -> (ConnectionStatus, ConnectionReasonCode) {
        if !self.enabled {
            return (
                ConnectionStatus::Disabled,
                ConnectionReasonCode::DisabledByConfig,
            );
        }
        let requested = self.capabilities.requested();
        if requested.is_empty() {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::NoCapabilities,
            );
        }
        let needs_ingress = self.capabilities.challenge
            || self.capabilities.inbound_event
            || self.capabilities.attachment_receive;
        if needs_ingress && !self.ingress.configured {
            return (
                ConnectionStatus::NeedsIngress,
                ConnectionReasonCode::IngressMissing,
            );
        }
        if !self.permissions.satisfied() {
            return (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::PermissionMissing,
            );
        }
        if needs_ingress && !self.signing_secret_ready() {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::SigningSecretMissing,
            );
        }
        if !self.capabilities.verified {
            return (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::CapabilityUnverified,
            );
        }
        (ConnectionStatus::Ready, ConnectionReasonCode::None)
    }

    /// Returns whether the configured signing-secret environment variable is
    /// present and non-empty. The value is never returned or included in
    /// diagnostics.
    pub fn signing_secret_ready(&self) -> bool {
        self.signing_secret_env
            .as_ref()
            .is_some_and(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    }

    pub fn ingress_capabilities(
        &self,
        implemented: &[WebhookCapability],
    ) -> Vec<WebhookCapability> {
        self.capabilities
            .effective(&self.permissions, implemented)
            .into_iter()
            .filter(|capability| {
                matches!(
                    capability,
                    WebhookCapability::Challenge | WebhookCapability::InboundEvent
                )
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionDiagnostic {
    pub profile: ConnectionProfile,
    pub status: ConnectionStatus,
    pub reason: ConnectionReasonCode,
    pub adapter_available: bool,
    pub effective_capabilities: Vec<WebhookCapability>,
    pub transport: Option<String>,
}

impl ConnectionDiagnostic {
    pub fn new(
        profile: ConnectionProfile,
        adapter_available: bool,
        implemented: &[WebhookCapability],
        transport: Option<&'static str>,
    ) -> Self {
        let (mut status, mut reason) = profile.configured_status();
        if status == ConnectionStatus::Ready && !adapter_available {
            status = ConnectionStatus::Degraded;
            reason = ConnectionReasonCode::AdapterUnavailable;
        }
        let effective_capabilities = if status == ConnectionStatus::Ready {
            profile
                .capabilities
                .effective(&profile.permissions, implemented)
        } else {
            Vec::new()
        };
        Self {
            profile,
            status,
            reason,
            adapter_available,
            effective_capabilities,
            transport: transport.map(str::to_owned),
        }
    }
}

fn validate_identifier(field: &str, value: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
    {
        return Err(EmoError::InvalidInput(format!(
            "{field} must be a bounded identifier"
        )));
    }
    Ok(())
}

fn validate_label(field: &str, value: &str) -> EmoResult<()> {
    if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(EmoError::InvalidInput(format!(
            "{field} must be a bounded label"
        )));
    }
    Ok(())
}

/// HMAC-derived reference. Raw platform ids never enter the event envelope.
pub fn opaque_ref(secret: &[u8], purpose: &str, raw: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts every key length");
    mac.update(b"emo-webhook-opaque-ref-v1");
    mac.update(&[0]);
    mac.update(purpose.as_bytes());
    mac.update(&[0]);
    mac.update(raw.as_bytes());
    format!("opaque_{}", hex::encode(mac.finalize().into_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentScope {
    MemoryOnly,
}

/// Serializable metadata envelope. It has no body, text, content, payload,
/// media, token, or raw platform identity field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEnvelope {
    pub channel: String,
    pub connection_id: String,
    pub event_id: String,
    pub event_type: String,
    pub occurred_at: i64,
    pub received_at: i64,
    pub sender_ref: Option<String>,
    pub conversation_ref: Option<String>,
    pub message_ref: Option<String>,
    pub content_scope: ContentScope,
    pub capabilities: Vec<WebhookCapability>,
}

impl WebhookEnvelope {
    pub fn validate(&self) -> EmoResult<()> {
        validate_identifier("channel", &self.channel)?;
        validate_identifier("connection_id", &self.connection_id)?;
        validate_opaque_ref("event_id", &self.event_id)?;
        validate_identifier("event_type", &self.event_type)?;
        for (field, value) in [
            ("sender_ref", &self.sender_ref),
            ("conversation_ref", &self.conversation_ref),
            ("message_ref", &self.message_ref),
        ] {
            if let Some(value) = value {
                validate_opaque_ref(field, value)?;
            }
        }
        Ok(())
    }
}

fn validate_opaque_ref(field: &str, value: &str) -> EmoResult<()> {
    if !value.starts_with("opaque_")
        || value.len() != 7 + 64
        || !value.as_bytes()[7..].iter().all(u8::is_ascii_hexdigit)
    {
        return Err(EmoError::InvalidInput(format!(
            "{field} must be an HMAC opaque reference"
        )));
    }
    Ok(())
}

/// Plaintext exists only in this in-memory value. It is intentionally not
/// Serialize and its Debug output redacts the body.
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookEvent {
    pub envelope: WebhookEnvelope,
    pub body: SecretBytes,
    pub kind: MessageKind,
    pub reply_to: Option<String>,
    pub attachments: Vec<AttachmentRef>,
}

impl fmt::Debug for WebhookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookEvent")
            .field("envelope", &self.envelope)
            .field("body_len", &self.body.len())
            .field("body", &"<redacted>")
            .finish()
    }
}

impl WebhookEvent {
    pub fn new(envelope: WebhookEnvelope, body: SecretBytes) -> Self {
        Self {
            envelope,
            body,
            kind: MessageKind::Text,
            reply_to: None,
            attachments: Vec::new(),
        }
    }

    pub fn validate(&self) -> EmoResult<()> {
        self.envelope.validate()?;
        if let Some(reply_to) = &self.reply_to {
            validate_opaque_ref("reply_to", reply_to)?;
        }
        if self.attachments.len() > MAX_INBOUND_ATTACHMENTS {
            return Err(EmoError::InvalidInput(
                "webhook event attachment count exceeds the limit".into(),
            ));
        }
        for attachment in &self.attachments {
            attachment.validate()?;
            validate_opaque_ref("attachment.file_key", &attachment.file_key)?;
            validate_opaque_ref("attachment.message_id", &attachment.message_id)?;
            if attachment.file_type.as_deref() == Some("") {
                return Err(EmoError::InvalidInput(
                    "attachment file type must be bounded".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn into_inbound(self) -> InboundMessage {
        let envelope = &self.envelope;
        let message_id = envelope
            .message_ref
            .clone()
            .unwrap_or_else(|| envelope.event_id.clone());
        let conversation_id = envelope
            .conversation_ref
            .clone()
            .unwrap_or_else(|| format!("opaque_event_{}", envelope.event_id));
        let sender_hash = envelope
            .sender_ref
            .clone()
            .unwrap_or_else(|| "opaque_absent".to_owned());
        InboundMessage {
            envelope: emo_core::Envelope {
                source: envelope.channel.clone(),
                conversation_id,
                message_id,
                timestamp: envelope.occurred_at,
                sender_hash,
                kind: self.kind,
                size: self.body.len(),
                reply_to: self.reply_to,
                mentions: Vec::new(),
                event_type: Some(envelope.event_type.clone()),
            },
            body: self.body,
            attachments: self.attachments,
        }
    }
}

/// Raw bytes and headers are kept only for verification. Debug is deliberately
/// not derived because headers may contain tokens, cookies, or signatures.
pub struct RawWebhookRequest {
    pub method: String,
    pub target: Zeroizing<String>,
    pub headers: HashMap<String, SecretBytes>,
    pub body: SecretBytes,
}

impl RawWebhookRequest {
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(SecretBytes::as_bytes)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AckResponse {
    pub status: u16,
    pub body: SecretBytes,
    pub content_type: &'static str,
}

impl fmt::Debug for AckResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AckResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .field("body", &"<redacted>")
            .field("content_type", &self.content_type)
            .finish()
    }
}

impl AckResponse {
    pub fn json(status: u16, body: &'static str) -> Self {
        Self {
            status,
            body: SecretBytes::from_text(body),
            content_type: "application/json",
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: SecretBytes::from_text(body),
            content_type: "text/plain; charset=utf-8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookReject {
    Unauthorized,
    BadPayload,
    Unavailable,
}

impl WebhookReject {
    pub fn status(self) -> u16 {
        match self {
            Self::Unauthorized => 401,
            Self::BadPayload => 400,
            Self::Unavailable => 503,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedRequest {
    Challenge {
        response: AckResponse,
    },
    Event {
        event: Box<WebhookEvent>,
        ack: AckResponse,
    },
    /// A provider batch. The server validates the complete batch before any
    /// queue or dedupe side effect, then accepts each event independently.
    Events {
        events: Vec<WebhookEvent>,
        ack: AckResponse,
    },
    /// A well-formed event that the adapter intentionally suppresses (for
    /// example an echo). No dedupe entry is created or advanced.
    Ignored {
        ack: AckResponse,
    },
}

/// Platform adapters verify the untouched body and original signature headers,
/// then either answer a challenge or produce a normalized in-memory event.
#[async_trait]
pub trait WebhookAdapter: Send + Sync {
    /// Operations this adapter actually implements. Verification-only adapters
    /// must not advertise sending, attachments, recall, or notifications as effective.
    fn implemented_capabilities(&self) -> Vec<WebhookCapability>;

    /// Optional adapter-specific request-body ceiling. The listener always
    /// applies the tighter of this value and its own global ceiling before
    /// reading the body into memory.
    fn request_body_limit(&self) -> Option<usize> {
        None
    }

    /// Optional per-connection replay/dedupe bounds. When absent, the listener
    /// defaults apply. Raw provider event ids are never retained.
    fn dedup_config(&self) -> Option<DedupConfig> {
        None
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_profile() -> ConnectionProfile {
        const SECRET_ENV: &str = "EMO_WEBHOOK_MODEL_TEST_SIGNING_SECRET";
        unsafe { std::env::set_var(SECRET_ENV, "synthetic-signing-secret") };
        let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.capabilities.verified = true;
        profile.capabilities.challenge = true;
        profile.capabilities.inbound_event = true;
        profile.signing_secret_env = Some(SECRET_ENV.into());
        profile.validate().unwrap();
        profile
    }

    #[test]
    fn effective_capabilities_are_intersected_with_adapter_implementation() {
        let mut profile = ready_profile();
        profile.capabilities.send_in_session = true;
        profile.capabilities.recall = true;
        profile.capabilities.attachment_receive = true;
        profile.capabilities.attachment_send = true;
        profile.permissions = PermissionManifest::default();
        let implemented = [
            WebhookCapability::InboundEvent,
            WebhookCapability::AttachmentReceive,
            WebhookCapability::AttachmentSend,
        ];
        assert_eq!(
            profile
                .capabilities
                .effective(&profile.permissions, &implemented),
            vec![
                WebhookCapability::InboundEvent,
                WebhookCapability::AttachmentReceive,
            ]
        );
        assert!(
            profile
                .capabilities
                .requested()
                .contains(&WebhookCapability::Recall)
        );
    }

    #[test]
    fn attachment_send_requires_an_effective_send_parent() {
        let mut profile = ready_profile();
        profile.capabilities.send_in_session = true;
        profile.capabilities.attachment_send = true;

        assert!(
            profile
                .capabilities
                .effective(&profile.permissions, &[WebhookCapability::AttachmentSend])
                .is_empty()
        );
    }

    #[test]
    fn attachment_receive_requires_an_effective_inbound_parent() {
        let mut profile = ready_profile();
        profile.capabilities.attachment_receive = true;

        assert!(
            profile
                .capabilities
                .effective(
                    &profile.permissions,
                    &[WebhookCapability::AttachmentReceive],
                )
                .is_empty()
        );
    }

    #[test]
    fn attachments_survive_when_their_parents_are_effective() {
        let mut profile = ready_profile();
        profile.capabilities.send_in_session = true;
        profile.capabilities.attachment_receive = true;
        profile.capabilities.attachment_send = true;

        assert_eq!(
            profile.capabilities.effective(
                &profile.permissions,
                &[
                    WebhookCapability::InboundEvent,
                    WebhookCapability::AttachmentReceive,
                    WebhookCapability::SendInSession,
                    WebhookCapability::AttachmentSend,
                ],
            ),
            vec![
                WebhookCapability::InboundEvent,
                WebhookCapability::SendInSession,
                WebhookCapability::AttachmentReceive,
                WebhookCapability::AttachmentSend,
            ]
        );
    }

    #[test]
    fn attachments_default_off_and_require_their_parent_capability() {
        let mut profile = ready_profile();
        assert!(!profile.capabilities.attachment_receive);
        assert!(!profile.capabilities.attachment_send);

        profile.capabilities.attachment_receive = true;
        profile.capabilities.inbound_event = false;
        assert!(profile.validate().is_err());

        profile.capabilities.inbound_event = true;
        profile.capabilities.attachment_send = true;
        assert!(profile.validate().is_err());

        profile.capabilities.send_in_session = true;
        profile.validate().unwrap();
    }

    #[test]
    fn profile_serialization_contains_no_diagnostic_state() {
        let value = serde_json::to_value(ConnectionProfile::new(
            "conn-1",
            "douyin",
            "enterprise",
            "mini_app",
        ))
        .unwrap();
        assert!(value.get("status").is_none());
        assert!(value.get("reason").is_none());
    }

    #[test]
    fn default_capabilities_are_closed_and_status_is_disabled() {
        let profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
        assert_eq!(profile.capabilities, CapabilityManifest::default());
        assert!(!profile.capabilities.attachment_receive);
        assert!(!profile.capabilities.attachment_send);
        assert!(
            profile
                .capabilities
                .effective(&profile.permissions, &[])
                .is_empty()
        );
        assert_eq!(profile.configured_status().0, ConnectionStatus::Disabled);
    }

    #[test]
    fn diagnostics_distinguish_ingress_permission_and_unverified_capabilities() {
        let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
        profile.enabled = true;
        profile.capabilities.inbound_event = true;
        assert_eq!(
            profile.configured_status(),
            (
                ConnectionStatus::NeedsIngress,
                ConnectionReasonCode::IngressMissing
            )
        );

        profile.ingress.configured = true;
        profile.permissions.required_scopes = vec!["im.read".into()];
        assert_eq!(
            profile.configured_status(),
            (
                ConnectionStatus::NeedsPermission,
                ConnectionReasonCode::PermissionMissing
            )
        );

        profile.permissions.granted_scopes = vec!["im.read".into()];
        profile.signing_secret_env = Some("EMO_WEBHOOK_MODEL_DIAGNOSTIC_SECRET".into());
        unsafe { std::env::set_var("EMO_WEBHOOK_MODEL_DIAGNOSTIC_SECRET", "synthetic") };
        assert_eq!(
            profile.configured_status(),
            (
                ConnectionStatus::Degraded,
                ConnectionReasonCode::CapabilityUnverified
            )
        );

        profile.capabilities.verified = true;
        assert_eq!(
            profile.configured_status(),
            (ConnectionStatus::Ready, ConnectionReasonCode::None)
        );
        let diagnostic = ConnectionDiagnostic::new(profile, false, &[], None);
        assert_eq!(diagnostic.status, ConnectionStatus::Degraded);
        assert_eq!(diagnostic.reason, ConnectionReasonCode::AdapterUnavailable);
        assert!(diagnostic.effective_capabilities.is_empty());

        let mut needs_ingress = ConnectionProfile::new("conn-1", "douyin", "enterprise", "app");
        needs_ingress.enabled = true;
        needs_ingress.capabilities.verified = true;
        needs_ingress.capabilities.inbound_event = true;
        let diagnostic = ConnectionDiagnostic::new(needs_ingress, true, &[], None);
        assert_eq!(diagnostic.status, ConnectionStatus::NeedsIngress);
        assert!(diagnostic.effective_capabilities.is_empty());
    }

    #[test]
    fn readiness_requires_a_non_empty_signing_secret_without_exposing_it() {
        const UNSET: &str = "EMO_WEBHOOK_MODEL_UNSET_SECRET";
        const EMPTY: &str = "EMO_WEBHOOK_MODEL_EMPTY_SECRET";
        const VALID: &str = "EMO_WEBHOOK_MODEL_VALID_SECRET";
        unsafe {
            std::env::remove_var(UNSET);
            std::env::set_var(EMPTY, "");
            std::env::set_var(VALID, "valid-secret-canary");
        }
        for (name, expected) in [(UNSET, false), (EMPTY, false), (VALID, true)] {
            let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "app");
            profile.enabled = true;
            profile.ingress.configured = true;
            profile.capabilities.verified = true;
            profile.capabilities.inbound_event = true;
            profile.signing_secret_env = Some(name.into());
            let (status, reason) = profile.configured_status();
            if expected {
                assert_eq!(status, ConnectionStatus::Ready);
                assert_eq!(reason, ConnectionReasonCode::None);
            } else {
                assert_eq!(status, ConnectionStatus::Degraded);
                assert_eq!(reason, ConnectionReasonCode::SigningSecretMissing);
            }
            assert!(!format!("{profile:?}").contains("valid-secret-canary"));
        }
    }

    #[test]
    fn ack_debug_redacts_platform_response_body() {
        let ack = AckResponse::text(200, "challenge-canary");
        assert!(!format!("{ack:?}").contains("challenge-canary"));
    }

    #[test]
    fn envelope_serialization_contains_only_opaque_metadata() {
        let secret = b"test-signing-secret";
        let envelope = WebhookEnvelope {
            channel: "douyin".into(),
            connection_id: "conn-1".into(),
            event_id: opaque_ref(secret, "event", "raw-event"),
            event_type: "message.received".into(),
            occurred_at: 1,
            received_at: 2,
            sender_ref: Some(opaque_ref(secret, "sender", "raw-sender")),
            conversation_ref: Some(opaque_ref(secret, "conversation", "raw-conversation")),
            message_ref: Some(opaque_ref(secret, "message", "raw-message")),
            content_scope: ContentScope::MemoryOnly,
            capabilities: vec![WebhookCapability::InboundEvent],
        };
        let encoded = serde_json::to_string(&envelope).unwrap();
        for forbidden in ["raw-", "body", "text", "content\"", "payload", "token"] {
            assert!(
                !encoded.contains(forbidden),
                "forbidden field or raw id: {forbidden}"
            );
        }
        assert!(encoded.contains("memory_only"));
    }

    #[test]
    fn event_debug_redacts_body() {
        let secret = b"test-signing-secret";
        let event = WebhookEvent {
            envelope: WebhookEnvelope {
                channel: "douyin".into(),
                connection_id: "conn-1".into(),
                event_id: opaque_ref(secret, "event", "raw-event"),
                event_type: "message.received".into(),
                occurred_at: 1,
                received_at: 2,
                sender_ref: None,
                conversation_ref: Some(opaque_ref(secret, "conversation", "raw-conversation")),
                message_ref: None,
                content_scope: ContentScope::MemoryOnly,
                capabilities: vec![WebhookCapability::InboundEvent],
            },
            body: SecretBytes::from_text("body-canary"),
            kind: MessageKind::Text,
            reply_to: None,
            attachments: Vec::new(),
        };
        assert!(!format!("{event:?}").contains("body-canary"));
        assert_eq!(event.into_inbound().body.as_bytes(), b"body-canary");
    }

    #[test]
    fn rejects_unknown_product_channel_and_raw_refs() {
        let profile = ConnectionProfile::new("conn-1", "enterprise-douyin", "enterprise", "app");
        assert!(profile.validate().is_err());
        assert!(ready_profile().configured_status().0 == ConnectionStatus::Ready);
    }

    #[test]
    fn existing_outbound_and_desktop_channels_cannot_become_webhook_profiles() {
        for channel in ["feishu", "dingtalk", "qq", "wecom", "wechat"] {
            let profile = ConnectionProfile::new("conn-1", channel, "enterprise", "app");
            assert!(profile.validate().is_err());
        }
    }
}
