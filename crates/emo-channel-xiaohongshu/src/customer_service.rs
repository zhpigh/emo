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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emo_core::SecretBytes;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

/// Officially documented customer-service send URL. No request is issued here.
pub const SEND_ENDPOINT: &str = "https://miniapp.xiaohongshu.com/api/rmp/message/custom";
/// Officially documented reply window after a customer message is received.
///
/// Enforcement here is a **local policy approximation only**. The accessible
/// official pages document `CreateTime` only as seconds, without defining its
/// epoch or timezone, and this crate has no authenticated callback parser. The
/// supplied initiation time is therefore a trusted local Unix-seconds policy
/// input, not platform-authoritative receipt time. Production sending remains
/// blocked until an authoritative timestamp contract exists.
pub const REPLY_WINDOW_SECS: i64 = 48 * 60 * 60;
/// Local operation identifier bound into every text-reply authorization.
pub const TEXT_REPLY_OPERATION: &str = "xiaohongshu.customer_service.text_reply";

/// A trusted local wall-clock and monotonic-clock snapshot.
///
/// External callers can obtain the current trusted snapshot with [`Self::now`].
/// The fields are private so a plan deadline cannot be extended by constructing
/// an arbitrary clock value. Synthetic snapshots are available only to crate
/// tests. This clock is local policy input, not a platform-authoritative timestamp.
#[derive(Clone, Copy)]
pub struct TrustedClock {
    unix_secs: i64,
    monotonic: Instant,
}

impl TrustedClock {
    pub fn now() -> Self {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_secs()).ok())
            .unwrap_or(-1);
        Self {
            unix_secs,
            monotonic: Instant::now(),
        }
    }

    #[cfg(test)]
    fn synthetic(unix_secs: i64, monotonic: Instant) -> Self {
        Self {
            unix_secs,
            monotonic,
        }
    }
}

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

/// Revocable local owner/policy state for text-reply approvals.
///
/// A policy starts disabled. Enabling it, disabling it, revoking current grants,
/// or replacing permissions advances a generation, so every previously captured
/// grant becomes invalid. This is trusted local policy state, never inbound
/// message content and never platform authorization.
#[derive(Clone)]
pub struct ReplyPolicy {
    inner: Arc<ReplyPolicyInner>,
}

struct ReplyPolicyInner {
    enabled: AtomicBool,
    generation: AtomicU64,
}

impl ReplyPolicy {
    /// Create a disabled policy. Sending has no enabled default.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ReplyPolicyInner {
                enabled: AtomicBool::new(false),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// Enable or disable future approvals and invalidate all existing grants.
    /// Re-enabling a disabled policy does not revive an older grant.
    pub fn set_enabled(&self, enabled: bool) {
        if enabled {
            if self.inner.generation.load(Ordering::SeqCst) == u64::MAX {
                self.inner.enabled.store(false, Ordering::SeqCst);
                return;
            }
            self.inner.advance_generation();
            self.inner.enabled.store(true, Ordering::SeqCst);
        } else {
            // Close approval acquisition before invalidating older grants. This
            // ordering prevents a new grant from capturing the next generation
            // while a concurrent disable is still in progress.
            self.inner.enabled.store(false, Ordering::SeqCst);
            self.inner.advance_generation();
        }
    }

    /// Revoke every grant captured from the current policy generation.
    pub fn revoke(&self) {
        self.inner.advance_generation();
    }

    /// Invalidate existing grants after any permission or scope change.
    pub fn replace_permissions(&self) {
        self.inner.advance_generation();
    }

    fn grant(&self) -> Result<ReplyGrant, ContractError> {
        if !self.inner.enabled.load(Ordering::SeqCst) {
            return Err(ContractError::NotAuthorized);
        }
        let generation = self.inner.generation.load(Ordering::SeqCst);
        if !self.inner.enabled.load(Ordering::SeqCst)
            || generation != self.inner.generation.load(Ordering::SeqCst)
        {
            return Err(ContractError::NotAuthorized);
        }
        Ok(ReplyGrant {
            policy: self.clone(),
            generation,
        })
    }
}

impl Default for ReplyPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ReplyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplyPolicy")
            .field("state", &"<redacted>")
            .finish()
    }
}

impl ReplyPolicyInner {
    fn advance_generation(&self) {
        let mut current = self.generation.load(Ordering::SeqCst);
        loop {
            if current == u64::MAX {
                self.enabled.store(false, Ordering::SeqCst);
                return;
            }
            match self.generation.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(updated) => current = updated,
            }
        }
    }
}

#[derive(Clone)]
struct ReplyGrant {
    policy: ReplyPolicy,
    generation: u64,
}

impl ReplyGrant {
    fn revalidate(&self) -> Result<(), ContractError> {
        if !self.policy.inner.enabled.load(Ordering::SeqCst)
            || self.generation != self.policy.inner.generation.load(Ordering::SeqCst)
        {
            return Err(ContractError::NotAuthorized);
        }
        Ok(())
    }
}

/// A single-use, exact-binding local approval for one text reply.
///
/// The caller must supply the approval decision and revocable grant from trusted
/// owner/policy state; this value is not a platform authorization. It binds the
/// exact content bytes, app identity, connection identity, recipient, operation,
/// policy generation, and a trusted local Unix-seconds policy timestamp for the
/// user's initiating message. The timestamp is not platform-authoritative; see
/// [`REPLY_WINDOW_SECS`]. The approval material is removed before a send plan is
/// built, so replaying the same value fails closed.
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
    grant: ReplyGrant,
}

impl ReplyAuthorization {
    /// Bind one approval decision to the exact bytes and context of a text reply.
    /// `explicitly_approved` and `policy` must come from trusted local
    /// owner/policy state, never inbound message text. Empty, oversized, or
    /// non-UTF-8 content is rejected before hashing.
    pub fn new_for_text_reply(
        app_id: &str,
        connection_id: &str,
        recipient_openid: &str,
        content: &SecretBytes,
        user_message_received_at_unix_secs: i64,
        policy: &ReplyPolicy,
        explicitly_approved: bool,
    ) -> Result<Self, ContractError> {
        validate_text_content(content)?;
        let grant = policy.grant()?;
        Ok(Self {
            approval: Some(ReplyApproval {
                explicit_send_enabled: explicitly_approved,
                app_id: Zeroizing::new(app_id.to_owned()),
                connection_id: Zeroizing::new(connection_id.to_owned()),
                recipient_openid: Zeroizing::new(recipient_openid.to_owned()),
                content_sha256: Zeroizing::new(Sha256::digest(content.as_bytes()).into()),
                operation: TEXT_REPLY_OPERATION,
                user_message_received_at_unix_secs,
                grant,
            }),
        })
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
            .field("approval", &"<redacted>")
            .finish()
    }
}

/// An opaque, builder-created, single-use capability for one approved text reply.
///
/// The plan privately retains the approved app, connection, recipient, operation,
/// content digest, revocable policy grant, endpoint, and both wall-clock and
/// monotonic expiry metadata. It cannot be cloned, externally constructed, or
/// mutated. The platform's common
/// `app_id` and `access_token` parameters remain omitted because their placement
/// is not specified by the public send page.
///
/// External literal construction is intentionally impossible:
///
/// ```compile_fail
/// use emo_channel_xiaohongshu::customer_service::TextReplyPlan;
/// let _ = TextReplyPlan {
///     endpoint: "https://example.invalid/send",
///     body: emo_core::SecretBytes::from_text("synthetic"),
/// };
/// ```
///
/// External mutation is intentionally impossible:
///
/// ```compile_fail
/// use emo_channel_xiaohongshu::customer_service::TextReplyPlan;
/// fn mutate(plan: &mut TextReplyPlan) {
///     plan.body = emo_core::SecretBytes::from_text("synthetic");
/// }
/// ```
pub struct TextReplyPlan {
    inner: Option<TextReplyPlanInner>,
}

struct TextReplyPlanInner {
    app_id: Zeroizing<String>,
    connection_id: Zeroizing<String>,
    recipient_openid: Zeroizing<String>,
    operation: &'static str,
    content_sha256: Zeroizing<[u8; 32]>,
    grant: ReplyGrant,
    endpoint: &'static str,
    body: SecretBytes,
    reply_window_started_at_unix_secs: i64,
    expires_at_unix_secs: i64,
    created_at_monotonic: Instant,
    expires_at_monotonic: Instant,
}

/// The exact ambient context that must still match when a plan is consumed.
///
/// This value contains identifiers only, never credentials or message content,
/// and intentionally has no `Debug` implementation.
pub struct TextReplyContext<'a> {
    app_id: &'a str,
    connection_id: &'a str,
    recipient_openid: &'a str,
    operation: &'a str,
    endpoint: &'a str,
}

impl<'a> TextReplyContext<'a> {
    pub const fn new(
        app_id: &'a str,
        connection_id: &'a str,
        recipient_openid: &'a str,
        operation: &'a str,
        endpoint: &'a str,
    ) -> Self {
        Self {
            app_id,
            connection_id,
            recipient_openid,
            operation,
            endpoint,
        }
    }
}

/// Non-cloneable read-only body view passed to the single sender invocation.
///
/// The view borrows the plan's memory and cannot outlive the validated request.
/// It does not expose the cloneable [`SecretBytes`] wrapper.
pub struct TextReplyBody<'a> {
    bytes: &'a SecretBytes,
}

impl<'a> TextReplyBody<'a> {
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_bytes()
    }
}

impl fmt::Debug for TextReplyBody<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextReplyBody")
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Read-only inspection view passed to the single sender invocation.
pub struct TextReplyRequest<'a> {
    endpoint: &'static str,
    body: TextReplyBody<'a>,
}

impl<'a> TextReplyRequest<'a> {
    pub fn endpoint(&self) -> &'static str {
        self.endpoint
    }

    pub fn body(&self) -> TextReplyBody<'_> {
        TextReplyBody {
            bytes: self.body.bytes,
        }
    }
}

impl fmt::Debug for TextReplyRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextReplyRequest")
            .field("endpoint", &self.endpoint)
            .field("body", &"<redacted>")
            .finish()
    }
}

impl TextReplyPlan {
    /// Inspect the official endpoint before consumption.
    pub fn endpoint(&self) -> Option<&'static str> {
        self.inner.as_ref().map(|inner| inner.endpoint)
    }

    /// Consume the plan and invoke `send` exactly once after revalidating every
    /// approved binding, the current policy grant, and the trusted-clock deadline.
    ///
    /// The plan is consumed before validation. A failed or successful attempt
    /// therefore cannot be retried, and `send` is unreachable for a forged,
    /// mutated, expired, wrong-context, revoked, disabled, or reused plan.
    pub fn consume<T>(
        &mut self,
        context: TextReplyContext<'_>,
        content: &SecretBytes,
        send: impl FnOnce(TextReplyRequest<'_>) -> T,
    ) -> Result<T, ContractError> {
        self.consume_with_clock(context, content, TrustedClock::now, send)
    }

    fn consume_with_clock<T>(
        &mut self,
        context: TextReplyContext<'_>,
        content: &SecretBytes,
        now: impl FnOnce() -> TrustedClock,
        send: impl FnOnce(TextReplyRequest<'_>) -> T,
    ) -> Result<T, ContractError> {
        let inner = self.inner.take().ok_or(ContractError::PlanConsumed)?;
        validate_text_content(content)?;
        if !valid_identifier(context.app_id)
            || !valid_identifier(context.connection_id)
            || !valid_identifier(context.recipient_openid)
        {
            return Err(ContractError::InvalidIdentifier);
        }
        if context.app_id != inner.app_id.as_str()
            || context.connection_id != inner.connection_id.as_str()
            || context.recipient_openid != inner.recipient_openid.as_str()
            || context.operation != inner.operation
            || context.endpoint != inner.endpoint
        {
            return Err(ContractError::NotAuthorized);
        }
        let content_sha256: [u8; 32] = Sha256::digest(content.as_bytes()).into();
        let content_matches: bool = inner.content_sha256[..].ct_eq(&content_sha256[..]).into();
        if !content_matches {
            return Err(ContractError::NotAuthorized);
        }
        inner.grant.revalidate()?;
        let now = now();
        if now.unix_secs < inner.reply_window_started_at_unix_secs
            || now.unix_secs >= inner.expires_at_unix_secs
            || now.monotonic < inner.created_at_monotonic
            || now.monotonic >= inner.expires_at_monotonic
        {
            return Err(ContractError::OutsideReplyWindow);
        }
        Ok(send(TextReplyRequest {
            endpoint: inner.endpoint,
            body: TextReplyBody { bytes: &inner.body },
        }))
    }

    #[cfg(test)]
    fn consume_at<T>(
        &mut self,
        context: TextReplyContext<'_>,
        content: &SecretBytes,
        now: TrustedClock,
        send: impl FnOnce(TextReplyRequest<'_>) -> T,
    ) -> Result<T, ContractError> {
        self.consume_with_clock(context, content, || now, send)
    }
}

impl fmt::Debug for TextReplyPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextReplyPlan")
            .field("endpoint", &self.endpoint())
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Build the documented business JSON only when the supplied single-use approval
/// matches the exact content and context, its policy grant remains valid, and the
/// local 48-hour reply-policy window is satisfied. The initiation timestamp is a
/// trusted local Unix-seconds policy input, not platform-authoritative time; see
/// [`REPLY_WINDOW_SECS`]. A local defensive text-size limit also applies. This
/// does not obtain platform authorization or perform network I/O.
pub fn build_text_reply_plan(
    app_id: &str,
    connection_id: &str,
    openid: &str,
    text: &SecretBytes,
    authorization: &mut ReplyAuthorization,
    now: TrustedClock,
) -> Result<TextReplyPlan, ContractError> {
    // Consume the approval before validation or plan construction. Even a failed
    // attempt cannot be retried with the same value.
    let approval = authorization.consume()?;
    approval.grant.revalidate()?;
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
    let text = validate_text_content(text)?;
    let content_sha256: [u8; 32] = Sha256::digest(text.as_bytes()).into();
    let content_matches: bool = approval.content_sha256[..]
        .ct_eq(&content_sha256[..])
        .into();
    if !content_matches {
        return Err(ContractError::NotAuthorized);
    }
    if approval.user_message_received_at_unix_secs < 0 || now.unix_secs < 0 {
        return Err(ContractError::OutsideReplyWindow);
    }
    let elapsed = now
        .unix_secs
        .checked_sub(approval.user_message_received_at_unix_secs)
        .ok_or(ContractError::OutsideReplyWindow)?;
    if !(0..REPLY_WINDOW_SECS).contains(&elapsed) {
        return Err(ContractError::OutsideReplyWindow);
    }
    let expires_at_unix_secs = approval
        .user_message_received_at_unix_secs
        .checked_add(REPLY_WINDOW_SECS)
        .ok_or(ContractError::OutsideReplyWindow)?;
    let remaining_secs = REPLY_WINDOW_SECS - elapsed;
    let expires_at_monotonic = now
        .monotonic
        .checked_add(Duration::from_secs(remaining_secs as u64))
        .ok_or(ContractError::OutsideReplyWindow)?;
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
        inner: Some(TextReplyPlanInner {
            app_id: approval.app_id,
            connection_id: approval.connection_id,
            recipient_openid: approval.recipient_openid,
            operation: approval.operation,
            content_sha256: approval.content_sha256,
            grant: approval.grant,
            endpoint: SEND_ENDPOINT,
            body: SecretBytes::new(encoded),
            reply_window_started_at_unix_secs: approval.user_message_received_at_unix_secs,
            expires_at_unix_secs,
            created_at_monotonic: now.monotonic,
            expires_at_monotonic,
        }),
    })
}

fn validate_text_content(content: &SecretBytes) -> Result<&str, ContractError> {
    if content.is_empty() || content.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
        return Err(ContractError::InvalidText);
    }
    std::str::from_utf8(content.as_bytes()).map_err(|_| ContractError::InvalidText)
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

/// Narrow error codes intentionally contain no request data or message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractError {
    NotAuthorized,
    AuthorizationConsumed,
    PlanConsumed,
    OutsideReplyWindow,
    InvalidIdentifier,
    InvalidText,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const APP_ID: &str = "synthetic-app";
    const CONNECTION_ID: &str = "synthetic-connection";
    const OPENID: &str = "synthetic-openid";

    fn enabled_policy() -> ReplyPolicy {
        let policy = ReplyPolicy::new();
        policy.set_enabled(true);
        policy
    }

    fn authorization(content: &SecretBytes) -> ReplyAuthorization {
        ReplyAuthorization::new_for_text_reply(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            content,
            1_000,
            &enabled_policy(),
            true,
        )
        .unwrap()
    }

    fn clock(unix_secs: i64) -> TrustedClock {
        TrustedClock::synthetic(unix_secs, Instant::now())
    }

    fn clock_at(base: Instant, unix_secs: i64, elapsed_secs: u64) -> TrustedClock {
        TrustedClock::synthetic(unix_secs, base + Duration::from_secs(elapsed_secs))
    }

    fn valid_context() -> TextReplyContext<'static> {
        TextReplyContext::new(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            TEXT_REPLY_OPERATION,
            SEND_ENDPOINT,
        )
    }

    fn build_plan(text: &SecretBytes, received_at: i64, now: TrustedClock) -> TextReplyPlan {
        let mut approval = ReplyAuthorization::new_for_text_reply(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            text,
            received_at,
            &enabled_policy(),
            true,
        )
        .unwrap();
        build_text_reply_plan(APP_ID, CONNECTION_ID, OPENID, text, &mut approval, now).unwrap()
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
        assert!(!debug.contains("consumed"));
        assert!(!debug.contains("explicit_send_enabled"));
        let mut plan = build_text_reply_plan(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            &text,
            &mut approval,
            clock(1_001),
        )
        .unwrap();
        assert_eq!(plan.endpoint(), Some(SEND_ENDPOINT));
        assert!(!format!("{plan:?}").contains("synthetic reply"));
        plan.consume_at(valid_context(), &text, clock(1_002), |request| {
            let serialized: serde_json::Value =
                serde_json::from_slice(request.body().as_bytes()).unwrap();
            assert_eq!(serialized["msg_type"], "text");
            assert_eq!(serialized["openid"], OPENID);
            if serialized["content"].as_str() != Some("synthetic reply") {
                panic!("synthetic content mismatch");
            }
            let body = request.body();
            let serialized_text = std::str::from_utf8(body.as_bytes()).unwrap();
            assert!(!serialized_text.contains("app_id"));
            assert!(!serialized_text.contains("access_token"));
        })
        .unwrap();
        let consumed_debug = format!("{plan:?}");
        assert!(consumed_debug.contains("endpoint: None"));
        assert!(!consumed_debug.contains(SEND_ENDPOINT));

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
                    &enabled_policy(),
                    false,
                )
                .unwrap(),
                clock(1_001),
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
                clock(999),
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
                clock(1_000 + REPLY_WINDOW_SECS - 1),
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
                clock(1_000 + REPLY_WINDOW_SECS),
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
                clock(1_001),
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
                clock(1_001),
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
                clock(1_001),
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
                clock(1_001),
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
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut approval,
                clock(1_001),
            )
            .is_ok()
        );
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut approval,
                clock(1_001),
            )
            .err(),
            Some(ContractError::AuthorizationConsumed)
        );
    }

    #[test]
    fn text_request_builder_rejects_invalid_text_and_identifiers() {
        let text = SecretBytes::from_text("synthetic reply");
        for invalid in [
            SecretBytes::new(vec![0xff]),
            SecretBytes::from_text(""),
            SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]),
        ] {
            assert_eq!(
                build_text_reply_plan(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    &invalid,
                    &mut authorization(&text),
                    clock(1_001),
                )
                .err(),
                Some(ContractError::InvalidText)
            );
        }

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
                &enabled_policy(),
                true,
            )
            .unwrap();
            assert_eq!(
                build_text_reply_plan(
                    app_id,
                    connection_id,
                    openid,
                    &text,
                    &mut approval,
                    clock(1_001),
                )
                .err(),
                Some(ContractError::InvalidIdentifier)
            );
        }
    }

    #[test]
    fn builder_rejects_untrusted_negative_future_and_overflowing_receipt_time() {
        let text = SecretBytes::from_text("synthetic reply");
        for received_at in [-1, 1_002, i64::MAX] {
            let mut approval = ReplyAuthorization::new_for_text_reply(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                received_at,
                &enabled_policy(),
                true,
            )
            .unwrap();
            assert_eq!(
                build_text_reply_plan(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    &text,
                    &mut approval,
                    clock(1_001),
                )
                .err(),
                Some(ContractError::OutsideReplyWindow)
            );
        }
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut authorization(&text),
                clock(-1),
            )
            .err(),
            Some(ContractError::OutsideReplyWindow)
        );
    }

    #[test]
    fn authorization_rejects_invalid_content_before_planning() {
        for content in [
            SecretBytes::new(vec![0xff]),
            SecretBytes::from_text(""),
            SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]),
        ] {
            assert_eq!(
                ReplyAuthorization::new_for_text_reply(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    &content,
                    1_000,
                    &enabled_policy(),
                    true,
                )
                .err(),
                Some(ContractError::InvalidText)
            );
        }
    }

    #[test]
    fn builder_revalidates_policy_generation_before_planning() {
        let text = SecretBytes::from_text("synthetic reply");
        let policy = enabled_policy();
        let mut approval = ReplyAuthorization::new_for_text_reply(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            &text,
            1_000,
            &policy,
            true,
        )
        .unwrap();
        policy.revoke();
        assert_eq!(
            build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut approval,
                clock(1_001),
            )
            .err(),
            Some(ContractError::NotAuthorized)
        );
    }

    #[test]
    fn plan_consumption_rejects_revoked_disabled_or_changed_policy_without_sending() {
        let text = SecretBytes::from_text("synthetic reply");
        let changes: [fn(&ReplyPolicy); 4] = [
            |policy| policy.revoke(),
            |policy| policy.set_enabled(false),
            |policy| policy.replace_permissions(),
            |policy| {
                policy.set_enabled(false);
                policy.set_enabled(true);
            },
        ];
        for change in changes {
            let policy = enabled_policy();
            let mut approval = ReplyAuthorization::new_for_text_reply(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                1_000,
                &policy,
                true,
            )
            .unwrap();
            let base = Instant::now();
            let mut plan = build_text_reply_plan(
                APP_ID,
                CONNECTION_ID,
                OPENID,
                &text,
                &mut approval,
                clock_at(base, 1_001, 1),
            )
            .unwrap();
            change(&policy);
            let calls = Cell::new(0);
            let result = plan.consume_with_clock(
                valid_context(),
                &text,
                || -> TrustedClock { panic!("trusted clock sampled before policy revalidation") },
                |_| calls.set(calls.get() + 1),
            );
            assert_eq!(result.err(), Some(ContractError::NotAuthorized));
            assert_eq!(calls.get(), 0);
        }
    }

    #[test]
    fn plan_consumption_is_single_use_and_invokes_sender_once() {
        let text = SecretBytes::from_text("synthetic reply");
        let base = Instant::now();
        let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
        let calls = Cell::new(0);

        let result = plan.consume_at(
            valid_context(),
            &text,
            clock_at(base, 1_002, 2),
            |request| {
                calls.set(calls.get() + 1);
                assert_eq!(request.endpoint(), SEND_ENDPOINT);
                let serialized: serde_json::Value =
                    serde_json::from_slice(request.body().as_bytes()).unwrap();
                assert_eq!(serialized["content"], "synthetic reply");
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(calls.get(), 1);
        assert!(plan.endpoint().is_none());

        let result = plan.consume_at(valid_context(), &text, clock_at(base, 1_002, 2), |_| {
            calls.set(calls.get() + 1)
        });
        assert_eq!(result.err(), Some(ContractError::PlanConsumed));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn plan_consumption_rejects_wrong_context_without_sending() {
        let text = SecretBytes::from_text("synthetic reply");
        let base = Instant::now();
        let cases = [
            (
                TextReplyContext::new(
                    "different-app",
                    CONNECTION_ID,
                    OPENID,
                    TEXT_REPLY_OPERATION,
                    SEND_ENDPOINT,
                ),
                ContractError::NotAuthorized,
            ),
            (
                TextReplyContext::new(
                    APP_ID,
                    "different-connection",
                    OPENID,
                    TEXT_REPLY_OPERATION,
                    SEND_ENDPOINT,
                ),
                ContractError::NotAuthorized,
            ),
            (
                TextReplyContext::new(
                    APP_ID,
                    CONNECTION_ID,
                    "different-recipient",
                    TEXT_REPLY_OPERATION,
                    SEND_ENDPOINT,
                ),
                ContractError::NotAuthorized,
            ),
            (
                TextReplyContext::new(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    "different.operation",
                    SEND_ENDPOINT,
                ),
                ContractError::NotAuthorized,
            ),
            (
                TextReplyContext::new(
                    APP_ID,
                    CONNECTION_ID,
                    OPENID,
                    TEXT_REPLY_OPERATION,
                    "https://example.invalid/send",
                ),
                ContractError::NotAuthorized,
            ),
            (
                TextReplyContext::new(
                    "",
                    CONNECTION_ID,
                    OPENID,
                    TEXT_REPLY_OPERATION,
                    SEND_ENDPOINT,
                ),
                ContractError::InvalidIdentifier,
            ),
        ];

        for (context, expected) in cases {
            let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
            let calls = Cell::new(0);
            let result = plan.consume_at(context, &text, clock_at(base, 1_002, 2), |_| {
                calls.set(calls.get() + 1)
            });
            assert_eq!(result.err(), Some(expected));
            assert_eq!(calls.get(), 0);
        }
    }

    #[test]
    fn plan_consumption_rejects_changed_content_without_sending() {
        let text = SecretBytes::from_text("synthetic reply");
        let changed = SecretBytes::from_text("synthetic changed reply");
        let base = Instant::now();
        let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
        let calls = Cell::new(0);
        let result = plan.consume_at(valid_context(), &changed, clock_at(base, 1_002, 2), |_| {
            calls.set(calls.get() + 1)
        });
        assert_eq!(result.err(), Some(ContractError::NotAuthorized));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn plan_consumption_rejects_invalid_content_before_sampling_clock() {
        let text = SecretBytes::from_text("synthetic reply");
        for invalid in [
            SecretBytes::new(vec![0xff]),
            SecretBytes::from_text(""),
            SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]),
        ] {
            let base = Instant::now();
            let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
            let calls = Cell::new(0);
            let result = plan.consume_with_clock(
                valid_context(),
                &invalid,
                || -> TrustedClock { panic!("trusted clock sampled before content validation") },
                |_| calls.set(calls.get() + 1),
            );
            assert_eq!(result.err(), Some(ContractError::InvalidText));
            assert_eq!(calls.get(), 0);
            assert!(plan.endpoint().is_none());
        }
    }

    #[test]
    fn plan_consumption_enforces_exact_expiry_boundaries() {
        let text = SecretBytes::from_text("synthetic reply");
        let base = Instant::now();
        let monotonic_expiry = base + Duration::from_secs(REPLY_WINDOW_SECS as u64);
        let cases = [
            (clock_at(base, 1_001, 1), true),
            (clock_at(base, 1_000, 1), true),
            (
                TrustedClock::synthetic(
                    1_000 + REPLY_WINDOW_SECS - 1,
                    monotonic_expiry - Duration::from_nanos(1),
                ),
                true,
            ),
            (clock_at(base, 1_000 + REPLY_WINDOW_SECS, 2), false),
            (TrustedClock::synthetic(1_002, monotonic_expiry), false),
            (clock_at(base, 999, 1), false),
            (
                TrustedClock::synthetic(
                    1_001,
                    base + Duration::from_secs(1) - Duration::from_nanos(1),
                ),
                false,
            ),
        ];
        for (now, should_send) in cases {
            let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
            let calls = Cell::new(0);
            let result =
                plan.consume_at(valid_context(), &text, now, |_| calls.set(calls.get() + 1));
            if should_send {
                assert_eq!(result, Ok(()));
                assert_eq!(calls.get(), 1);
            } else {
                assert_eq!(result.err(), Some(ContractError::OutsideReplyWindow));
                assert_eq!(calls.get(), 0);
            }
        }
    }

    #[test]
    fn plan_consumption_rejects_expired_or_rolled_back_clock_without_sending() {
        let text = SecretBytes::from_text("synthetic reply");
        let base = Instant::now();
        let clocks = [
            clock_at(base, 1_000 + REPLY_WINDOW_SECS, 2),
            clock_at(base, 1_002, REPLY_WINDOW_SECS as u64),
            clock_at(base, 999, 0),
            clock_at(base, 1_002, 0),
        ];

        for now in clocks {
            let mut plan = build_plan(&text, 1_000, clock_at(base, 1_001, 1));
            let calls = Cell::new(0);
            let result =
                plan.consume_at(valid_context(), &text, now, |_| calls.set(calls.get() + 1));
            assert_eq!(result.err(), Some(ContractError::OutsideReplyWindow));
            assert_eq!(calls.get(), 0);
        }
    }

    #[test]
    fn diagnostics_do_not_expose_content_identifiers_or_approval_state() {
        let text = SecretBytes::from_text("synthetic reply");
        let mut approval = authorization(&text);
        let base = Instant::now();
        let mut plan = build_text_reply_plan(
            APP_ID,
            CONNECTION_ID,
            OPENID,
            &text,
            &mut approval,
            clock_at(base, 1_001, 1),
        )
        .unwrap();

        for debug in [
            format!("{:?}", enabled_policy()),
            format!("{approval:?}"),
            format!("{plan:?}"),
        ] {
            for forbidden in [
                APP_ID,
                CONNECTION_ID,
                OPENID,
                "synthetic reply",
                "consumed",
                "explicit_send_enabled",
                "enabled",
                "generation",
                "true",
                "false",
            ] {
                assert!(!debug.contains(forbidden), "diagnostic leaked {forbidden}");
            }
        }

        plan.consume_at(
            valid_context(),
            &text,
            clock_at(base, 1_002, 2),
            |request| {
                let body_debug = format!("{:?}", request.body());
                assert!(!body_debug.contains("synthetic reply"));
                let debug = format!("{request:?}");
                for forbidden in [APP_ID, CONNECTION_ID, OPENID, "synthetic reply", "consumed"] {
                    assert!(!debug.contains(forbidden), "diagnostic leaked {forbidden}");
                }
            },
        )
        .unwrap();
        let consumed_debug = format!("{plan:?}");
        assert!(consumed_debug.contains("endpoint: None"));
        assert!(!consumed_debug.contains(SEND_ENDPOINT));
    }
}
