//! Typed, memory-only contracts for the documented mini-program customer-service API.
//!
//! Official evidence: <https://miniapp.xiaohongshu.com/doc/DC897608> for the
//! 48-hour window, <https://miniapp.xiaohongshu.com/doc/DC234367> for the send
//! endpoint/business fields/errors, and
//! <https://miniapp.xiaohongshu.com/doc/DC010382> for the separate token endpoint.
//!
//! This module deliberately has no HTTP client or callback parser. The official
//! public docs expose the send path and business fields, but do not say where
//! common `app_id` and `access_token` parameters go; callback POST
//! encryption/signature details are also unavailable. Callers must not treat
//! these contracts as production transport or as evidence that a callback was
//! authenticated/decrypted.

use std::fmt;

use emo_core::SecretBytes;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// Officially documented customer-service send URL. No request is issued here.
pub const SEND_ENDPOINT: &str = "https://miniapp.xiaohongshu.com/api/rmp/message/custom";
/// Officially documented reply window after a customer message is received.
pub const REPLY_WINDOW_SECS: i64 = 48 * 60 * 60;
/// Local operation identifier bound into every text-reply authorization.
pub const TEXT_REPLY_OPERATION: &str = "xiaohongshu.customer_service.text_reply";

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
            callback_contract: CapabilityStatus::BlockedUnverified,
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

/// A single-use, exact-binding local approval for one text reply.
///
/// The caller must supply the approval decision from trusted owner/policy state;
/// this value is not a platform authorization. It binds the exact content bytes,
/// app identity, connection identity, recipient, operation, and the timestamp of
/// the user's initiating message. The approval material is removed before a send
/// plan is built, so replaying the same value fails closed.
pub struct ReplyAuthorization {
    approval: Option<ReplyApproval>,
}

struct ReplyApproval {
    explicit_send_enabled: bool,
    app_id: Zeroizing<String>,
    connection_id: Zeroizing<String>,
    recipient_openid: Zeroizing<String>,
    content_sha256: Zeroizing<[u8; 32]>,
    operation: &'static str,
    user_message_received_at_unix_secs: i64,
}

impl ReplyAuthorization {
    /// Bind one approval decision to the exact bytes and context of a text reply.
    /// `explicitly_approved` must come from a local owner/policy decision, never
    /// inbound message text.
    pub fn new_for_text_reply(
        app_id: &str,
        connection_id: &str,
        recipient_openid: &str,
        content: &SecretBytes,
        user_message_received_at_unix_secs: i64,
        explicitly_approved: bool,
    ) -> Self {
        Self {
            approval: Some(ReplyApproval {
                explicit_send_enabled: explicitly_approved,
                app_id: Zeroizing::new(app_id.to_owned()),
                connection_id: Zeroizing::new(connection_id.to_owned()),
                recipient_openid: Zeroizing::new(recipient_openid.to_owned()),
                content_sha256: Zeroizing::new(Sha256::digest(content.as_bytes()).into()),
                operation: TEXT_REPLY_OPERATION,
                user_message_received_at_unix_secs,
            }),
        }
    }

    fn consume(&mut self) -> Result<ReplyApproval, ContractError> {
        let approval = self
            .approval
            .take()
            .ok_or(ContractError::AuthorizationConsumed)?;
        if !approval.explicit_send_enabled {
            return Err(ContractError::NotAuthorized);
        }
        Ok(approval)
    }
}

impl fmt::Debug for ReplyAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyAuthorization")
            .field("consumed", &self.approval.is_none())
            .field(
                "explicit_send_enabled",
                &self
                    .approval
                    .as_ref()
                    .map(|approval| approval.explicit_send_enabled),
            )
            .field("app_id", &"<redacted>")
            .field("connection_id", &"<redacted>")
            .field("recipient_openid", &"<redacted>")
            .field("content_sha256", &"<redacted>")
            .field("operation", &TEXT_REPLY_OPERATION)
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

/// Build the documented business JSON only when the supplied single-use approval
/// matches the exact content and context and the documented 48-hour
/// user-initiated window is satisfied. A local defensive text-size limit also
/// applies. This does not obtain platform authorization or perform network I/O.
pub fn build_text_reply_plan(
    app_id: &str,
    connection_id: &str,
    openid: &str,
    text: &SecretBytes,
    authorization: &mut ReplyAuthorization,
    now_unix_secs: i64,
) -> Result<TextReplyPlan, ContractError> {
    // Consume the approval before validation or plan construction. Even a failed
    // attempt cannot be retried with the same value.
    let approval = authorization.consume()?;
    if approval.operation != TEXT_REPLY_OPERATION {
        return Err(ContractError::NotAuthorized);
    }
    if !valid_identifier(app_id) || !valid_identifier(connection_id) || !valid_identifier(openid) {
        return Err(ContractError::InvalidIdentifier);
    }
    if app_id != approval.app_id.as_str()
        || connection_id != approval.connection_id.as_str()
        || openid != approval.recipient_openid.as_str()
    {
        return Err(ContractError::NotAuthorized);
    }
    let content_sha256: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let content_matches: bool = approval.content_sha256[..]
        .ct_eq(&content_sha256[..])
        .into();
    if !content_matches {
        return Err(ContractError::NotAuthorized);
    }
    if approval.user_message_received_at_unix_secs < 0 || now_unix_secs < 0 {
        return Err(ContractError::OutsideReplyWindow);
    }
    let elapsed = now_unix_secs
        .checked_sub(approval.user_message_received_at_unix_secs)
        .ok_or(ContractError::OutsideReplyWindow)?;
    if !(0..REPLY_WINDOW_SECS).contains(&elapsed) {
        return Err(ContractError::OutsideReplyWindow);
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
        openid: approval.recipient_openid.as_str(),
        msg_type: "text",
        content: text,
    })
    .map_err(|_| ContractError::InvalidText)?;
    Ok(TextReplyPlan {
        endpoint: SEND_ENDPOINT,
        body: SecretBytes::new(encoded),
    })
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

/// Narrow error codes intentionally contain no request data or message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractError {
    NotAuthorized,
    AuthorizationConsumed,
    OutsideReplyWindow,
    InvalidIdentifier,
    InvalidText,
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_ID: &str = "synthetic-app";
    const CONNECTION_ID: &str = "synthetic-connection";
    const OPENID: &str = "synthetic-openid";

    fn authorization(content: &SecretBytes) -> ReplyAuthorization {
        ReplyAuthorization::new_for_text_reply(APP_ID, CONNECTION_ID, OPENID, content, 1_000, true)
    }

    #[test]
    fn local_contracts_do_not_enable_production_transport() {
        let capabilities = CustomerServiceCapabilities::current();
        assert_eq!(
            capabilities.callback_contract,
            CapabilityStatus::BlockedUnverified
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
    fn text_request_builder_requires_explicit_authorization_and_48_hour_window() {
        let text = SecretBytes::from_text("synthetic reply");
        let mut approval = authorization(&text);
        let debug = format!("{approval:?}");
        assert!(!debug.contains(APP_ID));
        assert!(!debug.contains(CONNECTION_ID));
        assert!(!debug.contains(OPENID));
        assert!(!debug.contains("synthetic reply"));
        let plan =
            build_text_reply_plan(APP_ID, CONNECTION_ID, OPENID, &text, &mut approval, 1_001)
                .unwrap();
        assert_eq!(plan.endpoint, SEND_ENDPOINT);
        let serialized: serde_json::Value = serde_json::from_slice(plan.body.as_bytes()).unwrap();
        assert_eq!(serialized["msg_type"], "text");
        assert_eq!(serialized["openid"], OPENID);
        if serialized["content"].as_str() != Some("synthetic reply") {
            panic!("synthetic content mismatch");
        }
        assert!(!format!("{plan:?}").contains("synthetic reply"));
        let serialized_text = std::str::from_utf8(plan.body.as_bytes()).unwrap();
        assert!(!serialized_text.contains("app_id"));
        assert!(!serialized_text.contains("access_token"));

        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut ReplyAuthorization::new_for_text_reply(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    &text,
                    1_000,
                    false,
                ),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut authorization(&text),
                999,
            )
            .err(),
            Some(ContractError::OutsideReplyWindow)
        );
        assert!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut authorization(&text),
                1_000 + REPLY_WINDOW_SECS - 1,
            )
            .is_ok()
        );
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut authorization(&text),
                1_000 + REPLY_WINDOW_SECS,
            )
            .err(),
            Some(ContractError::OutsideReplyWindow)
        );
    }

    #[test]
    fn authorization_rejects_changed_content() {
        let approved = SecretBytes::from_text("synthetic approved content");
        let changed = SecretBytes::from_text("synthetic changed content");
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &changed,
                &mut authorization(&approved),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
    }

    #[test]
    fn authorization_rejects_changed_recipient() {
        let text = SecretBytes::from_text("synthetic reply");
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                "different-recipient",
                &text,
                &mut authorization(&text),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
    }

    #[test]
    fn authorization_rejects_changed_app() {
        let text = SecretBytes::from_text("synthetic reply");
        assert_eq!(
            build_text_reply_plan(
                "different-app",
                CONNECTION_ID,
                OPENID,
                &text,
                &mut authorization(&text),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
    }

    #[test]
    fn authorization_rejects_changed_connection() {
        let text = SecretBytes::from_text("synthetic reply");
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                "different-connection",
                OPENID,
                &text,
                &mut authorization(&text),
                1_001,
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
    }

    #[test]
    fn authorization_is_single_use_and_rejects_replay() {
        let text = SecretBytes::from_text("synthetic reply");
        let mut approval = authorization(&text);
        assert!(
            build_text_reply_plan(APP_ID, CONNECTION_ID, OPENID, &text, &mut approval, 1_001,)
                .is_ok()
        );
        assert_eq!(
            build_text_reply_plan(APP_ID, CONNECTION_ID, OPENID, &text, &mut approval, 1_001,)
                .err(),
            Some(ContractError::AuthorizationConsumed)
        );
    }

    #[test]
    fn text_request_builder_rejects_invalid_text_and_identifiers() {
        let invalid_utf8 = SecretBytes::new(vec![0xff]);
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &invalid_utf8,
                &mut authorization(&invalid_utf8),
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );

        let empty = SecretBytes::from_text("");
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &empty,
                &mut authorization(&empty),
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );

        let oversized = SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]);
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &oversized,
                &mut authorization(&oversized),
                1_001,
            )
            .err(),
            Some(ContractError::InvalidText)
        );

        let text = SecretBytes::from_text("synthetic reply");
        for (app_id, connection_id, openid) in [
            ("bad\napp", CONNECTION_ID, OPENID),
            (APP_ID, "bad\nconnection", OPENID),
            (APP_ID, CONNECTION_ID, "bad\nidentifier"),
            ("", CONNECTION_ID, OPENID),
            (APP_ID, "", OPENID),
            (APP_ID, CONNECTION_ID, ""),
        ] {
            let mut approval = ReplyAuthorization::new_for_text_reply(
                app_id,
                connection_id,
                openid,
                &text,
                1_000,
                true,
            );
            assert_eq!(
                build_text_reply_plan(app_id, connection_id, openid, &text, &mut approval, 1_001,)
                    .err(),
                Some(ContractError::InvalidIdentifier)
            );
        }
    }
}
