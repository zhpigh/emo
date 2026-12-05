//! Typed, memory-only contracts for the documented mini-program customer-service API.
//!
//! Official evidence: <https://miniapp.xiaohongshu.com/doc/DC897608> for callback
//! message fields and the 48-hour window, <https://miniapp.xiaohongshu.com/doc/DC234367>
//! for the send endpoint/business fields/errors, and
//! <https://miniapp.xiaohongshu.com/doc/DC010382> for the separate token endpoint.
//!
//! This module deliberately has no HTTP client. The official public docs expose
//! the send path and business fields, but do not say where common `app_id` and
//! `access_token` parameters go; callback POST encryption/signature details are
//! also unavailable. Callers must not treat these contracts as production
//! transport or as evidence that a callback was authenticated/decrypted.

use std::fmt;

use emo_core::{Envelope, InboundMessage, MessageKind, SecretBytes};
use emo_webhook::opaque_ref;
use serde::{Deserialize, Deserializer};
use zeroize::Zeroizing;

/// Officially documented customer-service send URL. No request is issued here.
pub const SEND_ENDPOINT: &str = "https://miniapp.xiaohongshu.com/api/rmp/message/custom";
/// Officially documented reply window after a customer message is received.
pub const REPLY_WINDOW_SECS: i64 = 48 * 60 * 60;

/// This is a status report, not an assertion that platform delivery works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomerServiceCapabilities {
    pub callback_contract: CapabilityStatus,
    pub send_contract: CapabilityStatus,
    pub production_ingress: CapabilityStatus,
    pub attachments: CapabilityStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityStatus {
    ImplementedContractOnly,
    BlockedUnverified,
    Disabled,
}

impl CustomerServiceCapabilities {
    pub const fn current() -> Self {
        Self {
            callback_contract: CapabilityStatus::ImplementedContractOnly,
            send_contract: CapabilityStatus::ImplementedContractOnly,
            production_ingress: CapabilityStatus::BlockedUnverified,
            attachments: CapabilityStatus::Disabled,
        }
    }

    /// Reports whether production callback and send transport are both ready.
    /// This remains false: local contracts do not enable platform transport.
    pub const fn production_ready(&self) -> bool {
        false
    }
}

/// Narrow local send decision and the timestamp of the user's initiating
/// message. The caller must supply the approval decision from owner/policy
/// state; this contract value is not a platform authorization.
pub struct ReplyAuthorization {
    explicit_send_enabled: bool,
    recipient_openid: Zeroizing<String>,
    user_message_received_at_unix_secs: i64,
}

impl ReplyAuthorization {
    /// Bind one approval decision to exactly one recipient and that
    /// recipient's initiating-message timestamp. `explicitly_approved` must
    /// come from a local owner/policy decision, never inbound message text.
    pub fn new(
        recipient_openid: &str,
        user_message_received_at_unix_secs: i64,
        explicitly_approved: bool,
    ) -> Self {
        Self {
            explicit_send_enabled: explicitly_approved,
            recipient_openid: Zeroizing::new(recipient_openid.to_owned()),
            user_message_received_at_unix_secs,
        }
    }
}

impl fmt::Debug for ReplyAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyAuthorization")
            .field("explicit_send_enabled", &self.explicit_send_enabled)
            .field("recipient_openid", &"<redacted>")
            .field(
                "user_message_received_at_unix_secs",
                &self.user_message_received_at_unix_secs,
            )
            .finish()
    }
}

/// A documented business-body contract, intentionally not an HTTP request.
/// The platform's common `app_id` and `access_token` parameters are omitted
/// because their placement is not specified by the public send page.
pub struct TextReplyPlan {
    pub endpoint: &'static str,
    pub body: SecretBytes,
}

impl fmt::Debug for TextReplyPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextReplyPlan")
            .field("endpoint", &self.endpoint)
            .field("body_len", &self.body.len())
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Build the documented business JSON only when the supplied local approval and
/// the documented 48-hour user-initiated window are satisfied. A local defensive
/// text-size limit also applies. This does not obtain platform authorization or
/// perform network I/O.
pub fn build_text_reply_plan(
    openid: &str,
    text: &SecretBytes,
    authorization: &ReplyAuthorization,
    now_unix_secs: i64,
) -> Result<TextReplyPlan, ContractError> {
    if !authorization.explicit_send_enabled {
        return Err(ContractError::NotAuthorized);
    }
    if openid != authorization.recipient_openid.as_str() {
        return Err(ContractError::NotAuthorized);
    }
    if authorization.user_message_received_at_unix_secs < 0 || now_unix_secs < 0 {
        return Err(ContractError::OutsideReplyWindow);
    }
    let elapsed = now_unix_secs
        .checked_sub(authorization.user_message_received_at_unix_secs)
        .ok_or(ContractError::OutsideReplyWindow)?;
    if !(0..REPLY_WINDOW_SECS).contains(&elapsed) {
        return Err(ContractError::OutsideReplyWindow);
    }
    if openid.is_empty() || openid.len() > 256 || openid.chars().any(char::is_control) {
        return Err(ContractError::InvalidIdentifier);
    }
    let text = std::str::from_utf8(text.as_bytes()).map_err(|_| ContractError::InvalidText)?;
    if text.is_empty() || text.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
        return Err(ContractError::InvalidText);
    }
    #[derive(serde::Serialize)]
    struct BusinessBody<'a> {
        openid: &'a str,
        msg_type: &'static str,
        content: &'a str,
    }
    let encoded = serde_json::to_vec(&BusinessBody {
        openid,
        msg_type: "text",
        content: text,
    })
    .map_err(|_| ContractError::InvalidText)?;
    Ok(TextReplyPlan {
        endpoint: SEND_ENDPOINT,
        body: SecretBytes::new(encoded),
    })
}

/// Narrow error codes intentionally contain no request data or message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractError {
    NotAuthorized,
    OutsideReplyWindow,
    InvalidIdentifier,
    InvalidText,
    InvalidCallback,
    UnsupportedMessageType,
}

#[derive(Default)]
struct SecretString(Zeroizing<String>);

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(|value| Self(Zeroizing::new(value)))
    }
}

/// The parser accepts only the documented plaintext fields *after* an external,
/// separately verified/decrypted step. It is a local contract parser, not a
/// webhook verifier or decrypter. All inbound plaintext remains in SecretBytes.
///
/// The official page documents `CreateTime` only as seconds; it does not define
/// its epoch or timezone. The parser therefore validates but does not reinterpret
/// that value. `received_at_unix_ms` is a trusted local receipt timestamp supplied
/// by the caller and is used for the in-memory envelope.
pub fn parse_documented_plaintext(
    json: &SecretBytes,
    reference_key: &[u8],
    expected_app_id: &str,
    received_at_unix_ms: i64,
) -> Result<InboundMessage, ContractError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase", deny_unknown_fields)]
    struct PlainMessage {
        msg_id: SecretString,
        from_open_id: SecretString,
        to_app_id: SecretString,
        msg_type: SecretString,
        create_time: i64,
        #[serde(default)]
        content: Option<SecretString>,
    }

    if reference_key.is_empty()
        || expected_app_id.is_empty()
        || expected_app_id.len() > 256
        || expected_app_id.chars().any(char::is_control)
        || received_at_unix_ms < 0
        || json.is_empty()
        || json.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES.saturating_add(4_096)
    {
        return Err(ContractError::InvalidCallback);
    }
    let parsed: PlainMessage =
        serde_json::from_slice(json.as_bytes()).map_err(|_| ContractError::InvalidCallback)?;
    let msg_id = parsed.msg_id.0.as_str();
    let from_open_id = parsed.from_open_id.0.as_str();
    if parsed.to_app_id.0.as_str() != expected_app_id
        || msg_id.is_empty()
        || from_open_id.is_empty()
        || msg_id.len() > 256
        || from_open_id.len() > 256
        || msg_id.chars().any(char::is_control)
        || from_open_id.chars().any(char::is_control)
        || parsed.create_time < 0
    {
        return Err(ContractError::InvalidCallback);
    }
    if parsed.msg_type.0.as_str() != "text" {
        return Err(ContractError::UnsupportedMessageType);
    }
    let content = parsed.content.ok_or(ContractError::InvalidCallback)?;
    if content.0.is_empty() || content.0.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
        return Err(ContractError::InvalidCallback);
    }
    // SecretBytes is the only long-lived plaintext owner; Zeroizing clears the
    // parser's original String allocation when it drops.
    let body = SecretBytes::new(content.0.as_bytes().to_vec());
    let message_id = opaque_ref(reference_key, "message", msg_id);
    let conversation_id = opaque_ref(reference_key, "conversation", from_open_id);
    let sender_hash = opaque_ref(reference_key, "sender", from_open_id);
    let envelope = Envelope {
        source: "xiaohongshu".into(),
        conversation_id,
        message_id,
        timestamp: received_at_unix_ms,
        sender_hash,
        kind: MessageKind::Text,
        size: body.len(),
        reply_to: None,
        mentions: Vec::new(),
    };
    let inbound = InboundMessage::new(envelope, body);
    inbound
        .validate()
        .map_err(|_| ContractError::InvalidCallback)?;
    Ok(inbound)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"synthetic-reference-key";

    #[test]
    fn local_contracts_do_not_enable_production_transport() {
        let capabilities = CustomerServiceCapabilities::current();
        assert_eq!(
            capabilities.callback_contract,
            CapabilityStatus::ImplementedContractOnly
        );
        assert_eq!(
            capabilities.send_contract,
            CapabilityStatus::ImplementedContractOnly
        );
        assert_eq!(
            capabilities.production_ingress,
            CapabilityStatus::BlockedUnverified
        );
        assert_eq!(capabilities.attachments, CapabilityStatus::Disabled);
        assert!(!capabilities.production_ready());
    }

    #[test]
    fn documented_parser_normalizes_only_metadata_and_keeps_text_redacted() {
        let synthetic = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg-1","FromOpenId":"synthetic-user-1","ToAppId":"synthetic-app-1","MsgType":"text","CreateTime":1700000000,"Content":"synthetic body never printed"}"#,
        );
        let received_at_unix_ms = 1_700_000_123_456;
        let message =
            parse_documented_plaintext(&synthetic, KEY, "synthetic-app-1", received_at_unix_ms)
                .unwrap();
        assert_eq!(message.envelope.source, "xiaohongshu");
        assert_eq!(message.envelope.timestamp, received_at_unix_ms);
        assert!(message.envelope.conversation_id.starts_with("opaque_"));
        if message.body.as_bytes() != b"synthetic body never printed" {
            panic!("synthetic body mismatch");
        }
        assert!(!format!("{message:?}").contains("synthetic body never printed"));
        let metadata = serde_json::to_string(&message.envelope).unwrap();
        assert!(!metadata.contains("synthetic-user-1"));
        assert!(!metadata.contains("synthetic body never printed"));
    }

    #[test]
    fn parser_fails_closed_on_wrong_app_missing_content_and_non_text() {
        let wrong_app = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"other-app","MsgType":"text","CreateTime":1,"Content":"synthetic"}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&wrong_app, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let missing_content = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"synthetic-app","MsgType":"text","CreateTime":1}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&missing_content, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let unsupported = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"synthetic-app","MsgType":"image","CreateTime":1}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&unsupported, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::UnsupportedMessageType)
        );
    }

    #[test]
    fn parser_rejects_malformed_unknown_and_invalid_metadata() {
        let malformed = SecretBytes::from_text("{");
        assert_eq!(
            parse_documented_plaintext(&malformed, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let unknown_field = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"synthetic-app","MsgType":"text","CreateTime":1,"Content":"synthetic","Unknown":"synthetic"}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&unknown_field, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let negative_create_time = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"synthetic-app","MsgType":"text","CreateTime":-1,"Content":"synthetic"}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&negative_create_time, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let valid = SecretBytes::from_text(
            r#"{"MsgId":"synthetic-msg","FromOpenId":"synthetic-user","ToAppId":"synthetic-app","MsgType":"text","CreateTime":1,"Content":"synthetic"}"#,
        );
        assert_eq!(
            parse_documented_plaintext(&valid, KEY, "synthetic-app", -1).err(),
            Some(ContractError::InvalidCallback)
        );
        assert_eq!(
            parse_documented_plaintext(&valid, b"", "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );

        let oversized = SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 4_097]);
        assert_eq!(
            parse_documented_plaintext(&oversized, KEY, "synthetic-app", 1_000).err(),
            Some(ContractError::InvalidCallback)
        );
    }

    #[test]
    fn text_request_builder_requires_explicit_authorization_and_48_hour_window() {
        let text = SecretBytes::from_text("synthetic reply");
        let authorization = ReplyAuthorization::new("synthetic-openid", 1_000, true);
        assert!(!format!("{authorization:?}").contains("synthetic-openid"));
        let plan = build_text_reply_plan("synthetic-openid", &text, &authorization, 1_001).unwrap();
        assert_eq!(plan.endpoint, SEND_ENDPOINT);
        let serialized: serde_json::Value = serde_json::from_slice(plan.body.as_bytes()).unwrap();
        assert_eq!(serialized["msg_type"], "text");
        assert_eq!(serialized["openid"], "synthetic-openid");
        if serialized["content"].as_str() != Some("synthetic reply") {
            panic!("synthetic content mismatch");
        }
        assert!(!format!("{plan:?}").contains("synthetic reply"));
        let serialized_text = std::str::from_utf8(plan.body.as_bytes()).unwrap();
        assert!(!serialized_text.contains("app_id"));
        assert!(!serialized_text.contains("access_token"));

        assert_eq!(
            build_text_reply_plan(
                "synthetic-openid",
                &text,
                &ReplyAuthorization::new("synthetic-openid", 1_000, false),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
        assert_eq!(
            build_text_reply_plan("different-recipient", &text, &authorization, 1_001).err(),
            Some(ContractError::NotAuthorized)
        );
        assert_eq!(
            build_text_reply_plan("synthetic-openid", &text, &authorization, 999).err(),
            Some(ContractError::OutsideReplyWindow)
        );
        assert!(
            build_text_reply_plan(
                "synthetic-openid",
                &text,
                &authorization,
                1_000 + REPLY_WINDOW_SECS - 1,
            )
            .is_ok()
        );
        assert_eq!(
            build_text_reply_plan(
                "synthetic-openid",
                &text,
                &authorization,
                1_000 + REPLY_WINDOW_SECS
            )
            .err(),
            Some(ContractError::OutsideReplyWindow)
        );
    }

    #[test]
    fn text_request_builder_rejects_invalid_text_and_identifiers() {
        let authorization = ReplyAuthorization::new("synthetic-openid", 1_000, true);
        assert_eq!(
            build_text_reply_plan(
                "synthetic-openid",
                &SecretBytes::new(vec![0xff]),
                &authorization,
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );
        assert_eq!(
            build_text_reply_plan(
                "synthetic-openid",
                &SecretBytes::from_text(""),
                &authorization,
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );
        assert_eq!(
            build_text_reply_plan(
                "synthetic-openid",
                &SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]),
                &authorization,
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );

        let invalid_identifier = ReplyAuthorization::new("bad\nidentifier", 1_000, true);
        assert_eq!(
            build_text_reply_plan(
                "bad\nidentifier",
                &SecretBytes::from_text("synthetic reply"),
                &invalid_identifier,
                1_001,
            )
            .err(),
            Some(ContractError::InvalidIdentifier)
        );
    }
}
