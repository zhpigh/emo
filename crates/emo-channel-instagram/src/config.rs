use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use emo_core::{EmoError, EmoResult};
use zeroize::{Zeroize, Zeroizing};

pub const ENV_PAGE_ID: &str = "EMO_INSTAGRAM_PAGE_ID";
pub const ENV_ACCESS_TOKEN: &str = "EMO_INSTAGRAM_ACCESS_TOKEN";
pub const ENV_ALLOWED_RECIPIENTS: &str = "EMO_INSTAGRAM_ALLOWED_RECIPIENTS";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_INSTAGRAM_SEND_AUTHORIZED";
pub const ENV_INBOUND_ENABLED: &str = "EMO_INSTAGRAM_INBOUND_ENABLED";
pub const ENV_INGRESS_CONFIGURED: &str = "EMO_INSTAGRAM_INGRESS_CONFIGURED";
pub const ENV_APP_SECRET: &str = "EMO_INSTAGRAM_APP_SECRET";
pub const ENV_VERIFY_TOKEN: &str = "EMO_INSTAGRAM_VERIFY_TOKEN";
pub const ENV_INBOUND_ACCOUNT_IDS: &str = "EMO_INSTAGRAM_INBOUND_ACCOUNT_IDS";
pub const ENV_QUEUE_CAPACITY: &str = "EMO_INSTAGRAM_QUEUE_CAPACITY";
pub const ENV_DEDUP_CAPACITY: &str = "EMO_INSTAGRAM_DEDUP_CAPACITY";
pub const ENV_DEDUP_TTL_SECONDS: &str = "EMO_INSTAGRAM_DEDUP_TTL_SECONDS";
pub const ENV_MAX_BODY_BYTES: &str = "EMO_INSTAGRAM_MAX_BODY_BYTES";
pub const ENV_MAX_TIMESTAMP_SKEW_SECONDS: &str = "EMO_INSTAGRAM_MAX_TIMESTAMP_SKEW_SECONDS";
pub const ENV_ATTACHMENT_SEND_AUTHORIZED: &str = "EMO_INSTAGRAM_ATTACHMENT_SEND_AUTHORIZED";
pub const ENV_ATTACHMENT_RECEIVE_AUTHORIZED: &str = "EMO_INSTAGRAM_ATTACHMENT_RECEIVE_AUTHORIZED";
pub const ENV_MAX_ATTACHMENT_BYTES: &str = "EMO_INSTAGRAM_MAX_ATTACHMENT_BYTES";

pub const MAX_PAGE_ID_BYTES: usize = crate::identifier::MAX_IDENTIFIER_BYTES;
pub const MAX_RECIPIENT_ID_BYTES: usize = crate::identifier::MAX_IDENTIFIER_BYTES;
pub const MAX_ALLOWED_RECIPIENTS: usize = 64;
pub const MAX_ACCESS_TOKEN_BYTES: usize = 4_096;
pub const MAX_INBOUND_ACCOUNTS: usize = 64;
pub const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_QUEUE_CAPACITY: usize = 1_024;
pub const DEFAULT_DEDUP_CAPACITY: usize = 4_096;
/// The dedupe TTL must outlive the timestamp replay window. A future-dated
/// event stays acceptable for the whole skew window, so the default TTL is
/// deliberately larger than twice the default skew.
pub const DEFAULT_DEDUP_TTL: Duration = Duration::from_secs(900);
pub const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_TIMESTAMP_SKEW: Duration = Duration::from_secs(300);
/// The largest number of normalized events one signed webhook request may
/// carry. The reply cache must be able to hold every mapping such a batch
/// stages at once.
pub const MAX_EVENTS_PER_REQUEST: usize = 256;

/// Explicit, default-disabled private-ingress configuration. Secrets are held
/// in zeroizing strings and raw account ids never appear in diagnostics.
#[derive(Clone)]
pub struct InstagramInboundConfig {
    app_secret: Zeroizing<String>,
    verify_token: Zeroizing<String>,
    account_ids: BTreeSet<String>,
    queue_capacity: usize,
    dedup_capacity: usize,
    dedup_ttl: Duration,
    max_body_bytes: usize,
    max_timestamp_skew: Duration,
    ingress_configured: bool,
    attachment_receive_authorized: bool,
}

impl InstagramInboundConfig {
    pub fn new(
        app_secret: impl Into<String>,
        verify_token: impl Into<String>,
        account_ids: Vec<String>,
    ) -> EmoResult<Self> {
        let app_secret = Zeroizing::new(app_secret.into());
        let verify_token = Zeroizing::new(verify_token.into());
        Self::from_parts(
            app_secret,
            verify_token,
            account_ids,
            DEFAULT_QUEUE_CAPACITY,
            DEFAULT_DEDUP_CAPACITY,
            DEFAULT_DEDUP_TTL,
            DEFAULT_MAX_BODY_BYTES,
            DEFAULT_MAX_TIMESTAMP_SKEW,
            false,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        app_secret: Zeroizing<String>,
        verify_token: Zeroizing<String>,
        account_ids: Vec<String>,
        queue_capacity: usize,
        dedup_capacity: usize,
        dedup_ttl: Duration,
        max_body_bytes: usize,
        max_timestamp_skew: Duration,
        ingress_configured: bool,
        attachment_receive_authorized: bool,
    ) -> EmoResult<Self> {
        validate_secret(ENV_APP_SECRET, &app_secret)?;
        validate_secret(ENV_VERIFY_TOKEN, &verify_token)?;
        let account_ids = validate_account_ids(account_ids)?;
        validate_bounds(
            queue_capacity,
            dedup_capacity,
            dedup_ttl,
            max_body_bytes,
            max_timestamp_skew,
        )?;
        Ok(Self {
            app_secret,
            verify_token,
            account_ids,
            queue_capacity,
            dedup_capacity,
            dedup_ttl,
            max_body_bytes,
            max_timestamp_skew,
            ingress_configured,
            attachment_receive_authorized,
        })
    }

    pub fn with_bounds(
        mut self,
        queue_capacity: usize,
        dedup_capacity: usize,
        dedup_ttl: Duration,
        max_body_bytes: usize,
        max_timestamp_skew: Duration,
    ) -> EmoResult<Self> {
        validate_bounds(
            queue_capacity,
            dedup_capacity,
            dedup_ttl,
            max_body_bytes,
            max_timestamp_skew,
        )?;
        self.queue_capacity = queue_capacity;
        self.dedup_capacity = dedup_capacity;
        self.dedup_ttl = dedup_ttl;
        self.max_body_bytes = max_body_bytes;
        self.max_timestamp_skew = max_timestamp_skew;
        Ok(self)
    }

    /// Record the owner's explicit assertion that an owner-controlled gateway
    /// forwards verified Meta requests to emo's private Unix socket. No gateway
    /// URL, token, cookie, or public listener is stored.
    pub fn with_ingress_configured(mut self, configured: bool) -> Self {
        self.ingress_configured = configured;
        self
    }

    pub fn with_attachment_receive_authorized(mut self, authorized: bool) -> Self {
        self.attachment_receive_authorized = authorized;
        self
    }

    pub fn app_secret(&self) -> &str {
        &self.app_secret
    }

    pub fn verify_token(&self) -> &str {
        &self.verify_token
    }

    pub fn account_ids(&self) -> &BTreeSet<String> {
        &self.account_ids
    }

    pub fn allows_account(&self, account_id: &str) -> bool {
        self.account_ids.contains(account_id)
    }

    pub fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    pub fn dedup_capacity(&self) -> usize {
        self.dedup_capacity
    }

    pub fn dedup_ttl(&self) -> Duration {
        self.dedup_ttl
    }

    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    pub fn max_timestamp_skew(&self) -> Duration {
        self.max_timestamp_skew
    }

    pub fn ingress_configured(&self) -> bool {
        self.ingress_configured
    }

    pub fn attachment_receive_authorized(&self) -> bool {
        self.attachment_receive_authorized
    }
}

impl fmt::Debug for InstagramInboundConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstagramInboundConfig")
            .field("app_secret", &"<redacted>")
            .field("verify_token", &"<redacted>")
            .field("inbound_account_count", &self.account_ids.len())
            .field("queue_capacity", &self.queue_capacity)
            .field("dedup_capacity", &self.dedup_capacity)
            .field("dedup_ttl", &self.dedup_ttl)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_timestamp_skew", &self.max_timestamp_skew)
            .field("ingress_configured", &self.ingress_configured)
            .field(
                "attachment_receive_authorized",
                &self.attachment_receive_authorized,
            )
            .finish()
    }
}

/// Environment-only configuration for the Page-linked Instagram Messaging API.
///
/// The recipient allowlist and explicit owner send authorization are mandatory
/// adapter-level send boundaries. Inbound and attachment features are separate,
/// default-off owner decisions. Construction performs no network I/O.
#[derive(Clone)]
pub struct InstagramConfig {
    page_id: String,
    access_token: Zeroizing<String>,
    allowed_recipients: BTreeSet<String>,
    send_authorized: bool,
    outbound_configured: bool,
    inbound: Option<InstagramInboundConfig>,
    attachment_send_authorized: bool,
    max_attachment_bytes: usize,
}

impl InstagramConfig {
    pub fn new(
        page_id: impl Into<String>,
        access_token: impl Into<String>,
        allowed_recipients: Vec<String>,
        send_authorized: bool,
    ) -> EmoResult<Self> {
        let access_token = Zeroizing::new(access_token.into());
        Self::from_parts(
            page_id.into(),
            access_token,
            allowed_recipients,
            send_authorized,
        )
    }

    fn from_parts(
        page_id: String,
        access_token: Zeroizing<String>,
        allowed_recipients: Vec<String>,
        send_authorized: bool,
    ) -> EmoResult<Self> {
        normalize_page_id(&page_id)?;
        if access_token.is_empty()
            || access_token.len() > MAX_ACCESS_TOKEN_BYTES
            || access_token
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        {
            return Err(EmoError::Channel(format!(
                "{ENV_ACCESS_TOKEN} must be a non-empty bounded token without whitespace"
            )));
        }
        let allowed_recipients = validate_recipients(allowed_recipients)?;
        Ok(Self {
            page_id,
            access_token,
            allowed_recipients,
            send_authorized,
            outbound_configured: true,
            inbound: None,
            attachment_send_authorized: false,
            max_attachment_bytes: MAX_ATTACHMENT_BYTES,
        })
    }

    /// Construct an inbound-only configuration. Outbound fields stay empty and
    /// send authorization stays false; no network request is made.
    pub fn from_parts_with_inbound(inbound: InstagramInboundConfig) -> EmoResult<Self> {
        Ok(Self {
            page_id: String::new(),
            access_token: Zeroizing::new(String::new()),
            allowed_recipients: BTreeSet::new(),
            send_authorized: false,
            outbound_configured: false,
            inbound: Some(inbound),
            attachment_send_authorized: false,
            max_attachment_bytes: MAX_ATTACHMENT_BYTES,
        })
    }

    /// Enable the private-ingress adapter only after all inbound settings have
    /// been explicitly validated. This method performs no network I/O.
    pub fn with_inbound(mut self, inbound: InstagramInboundConfig) -> Self {
        self.inbound = Some(inbound);
        self
    }

    pub fn with_attachment_send_authorized(mut self, authorized: bool) -> Self {
        self.attachment_send_authorized = authorized;
        self
    }

    pub fn with_max_attachment_bytes(mut self, max_bytes: usize) -> EmoResult<Self> {
        if max_bytes == 0 || max_bytes > MAX_ATTACHMENT_BYTES {
            return Err(EmoError::Channel(format!(
                "{ENV_MAX_ATTACHMENT_BYTES} must be in 1..={MAX_ATTACHMENT_BYTES}"
            )));
        }
        self.max_attachment_bytes = max_bytes;
        Ok(self)
    }

    /// Read configuration from environment-variable names only. No credential
    /// value is included in diagnostics and no network request is made.
    pub fn from_env() -> EmoResult<Option<Self>> {
        Self::from_env_complete(
            std::env::var_os(ENV_PAGE_ID),
            std::env::var_os(ENV_ACCESS_TOKEN),
            std::env::var_os(ENV_ALLOWED_RECIPIENTS),
            std::env::var_os(ENV_SEND_AUTHORIZED),
            std::env::var_os(ENV_INBOUND_ENABLED),
            std::env::var_os(ENV_INGRESS_CONFIGURED),
            std::env::var_os(ENV_APP_SECRET),
            std::env::var_os(ENV_VERIFY_TOKEN),
            std::env::var_os(ENV_INBOUND_ACCOUNT_IDS),
            std::env::var_os(ENV_QUEUE_CAPACITY),
            std::env::var_os(ENV_DEDUP_CAPACITY),
            std::env::var_os(ENV_DEDUP_TTL_SECONDS),
            std::env::var_os(ENV_MAX_BODY_BYTES),
            std::env::var_os(ENV_MAX_TIMESTAMP_SKEW_SECONDS),
            std::env::var_os(ENV_ATTACHMENT_SEND_AUTHORIZED),
            std::env::var_os(ENV_ATTACHMENT_RECEIVE_AUTHORIZED),
            std::env::var_os(ENV_MAX_ATTACHMENT_BYTES),
        )
    }

    #[cfg(test)]
    fn from_env_values(
        page_id: Option<std::ffi::OsString>,
        access_token: Option<std::ffi::OsString>,
        allowed_recipients: Option<std::ffi::OsString>,
        send_authorized: Option<std::ffi::OsString>,
    ) -> EmoResult<Option<Self>> {
        if page_id.is_none()
            && access_token.is_none()
            && allowed_recipients.is_none()
            && send_authorized.is_none()
        {
            return Ok(None);
        }

        // Guard the raw token before UTF-8 decoding and before any fallible Page
        // or recipient validation, so every error path wipes secret bytes.
        let access_token = required_token(ENV_ACCESS_TOKEN, access_token)?;
        let page_id = required_utf8(ENV_PAGE_ID, page_id)?;
        let allowed_recipients = required_utf8(ENV_ALLOWED_RECIPIENTS, allowed_recipients)?;
        let send_authorized = parse_send_authorized(send_authorized);
        let recipients = parse_allowed_recipients(&allowed_recipients)?
            .into_iter()
            .collect();
        Ok(Some(Self::from_parts(
            page_id,
            access_token,
            recipients,
            send_authorized,
        )?))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_env_complete(
        page_id: Option<std::ffi::OsString>,
        access_token: Option<std::ffi::OsString>,
        allowed_recipients: Option<std::ffi::OsString>,
        send_authorized: Option<std::ffi::OsString>,
        inbound_enabled: Option<std::ffi::OsString>,
        ingress_configured: Option<std::ffi::OsString>,
        app_secret: Option<std::ffi::OsString>,
        verify_token: Option<std::ffi::OsString>,
        inbound_account_ids: Option<std::ffi::OsString>,
        queue_capacity: Option<std::ffi::OsString>,
        dedup_capacity: Option<std::ffi::OsString>,
        dedup_ttl_seconds: Option<std::ffi::OsString>,
        max_body_bytes: Option<std::ffi::OsString>,
        max_timestamp_skew_seconds: Option<std::ffi::OsString>,
        attachment_send_authorized: Option<std::ffi::OsString>,
        attachment_receive_authorized: Option<std::ffi::OsString>,
        max_attachment_bytes: Option<std::ffi::OsString>,
    ) -> EmoResult<Option<Self>> {
        if page_id.is_none()
            && access_token.is_none()
            && allowed_recipients.is_none()
            && send_authorized.is_none()
            && inbound_enabled.is_none()
            && ingress_configured.is_none()
            && app_secret.is_none()
            && verify_token.is_none()
            && inbound_account_ids.is_none()
            && queue_capacity.is_none()
            && dedup_capacity.is_none()
            && dedup_ttl_seconds.is_none()
            && max_body_bytes.is_none()
            && max_timestamp_skew_seconds.is_none()
            && attachment_send_authorized.is_none()
            && attachment_receive_authorized.is_none()
            && max_attachment_bytes.is_none()
        {
            return Ok(None);
        }

        let outbound_configured = page_id.is_some()
            || access_token.is_some()
            || allowed_recipients.is_some()
            || send_authorized.is_some();

        // Guard every secret value into zeroizing storage the moment it is
        // collected. Any later error (a malformed boolean, an inbound-disabled
        // configuration that still carries inbound secrets, an invalid Page id)
        // must not leave raw secret bytes behind in freed memory.
        let access_token = guard_token(ENV_ACCESS_TOKEN, access_token)?;
        let app_secret = guard_token(ENV_APP_SECRET, app_secret)?;
        let verify_token = guard_token(ENV_VERIFY_TOKEN, verify_token)?;

        let enabled = parse_strict_bool(ENV_INBOUND_ENABLED, inbound_enabled, false)?;
        let ingress_configured_present = ingress_configured.is_some();
        let ingress_configured =
            parse_strict_bool(ENV_INGRESS_CONFIGURED, ingress_configured, false)?;
        let attachment_receive_authorized_present = attachment_receive_authorized.is_some();
        let receive_authorized = parse_strict_bool(
            ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
            attachment_receive_authorized,
            false,
        )?;
        let has_inbound_values = ingress_configured_present
            || app_secret.is_some()
            || verify_token.is_some()
            || inbound_account_ids.is_some()
            || queue_capacity.is_some()
            || dedup_capacity.is_some()
            || dedup_ttl_seconds.is_some()
            || max_body_bytes.is_some()
            || max_timestamp_skew_seconds.is_some()
            || attachment_receive_authorized_present;

        let inbound = if enabled {
            let app_secret = require_guarded(ENV_APP_SECRET, app_secret)?;
            let verify_token = require_guarded(ENV_VERIFY_TOKEN, verify_token)?;
            let account_ids = required_utf8(ENV_INBOUND_ACCOUNT_IDS, inbound_account_ids)?;
            Some(InstagramInboundConfig::from_parts(
                app_secret,
                verify_token,
                parse_account_ids(&account_ids)?,
                parse_bounded_usize(
                    ENV_QUEUE_CAPACITY,
                    queue_capacity,
                    DEFAULT_QUEUE_CAPACITY,
                    65_536,
                )?,
                parse_bounded_usize(
                    ENV_DEDUP_CAPACITY,
                    dedup_capacity,
                    DEFAULT_DEDUP_CAPACITY,
                    1_000_000,
                )?,
                parse_duration(
                    ENV_DEDUP_TTL_SECONDS,
                    dedup_ttl_seconds,
                    DEFAULT_DEDUP_TTL,
                    Duration::from_secs(24 * 60 * 60),
                )?,
                parse_bounded_usize(
                    ENV_MAX_BODY_BYTES,
                    max_body_bytes,
                    DEFAULT_MAX_BODY_BYTES,
                    16 * 1024 * 1024,
                )?,
                parse_duration(
                    ENV_MAX_TIMESTAMP_SKEW_SECONDS,
                    max_timestamp_skew_seconds,
                    DEFAULT_MAX_TIMESTAMP_SKEW,
                    Duration::from_secs(60 * 60),
                )?,
                ingress_configured,
                receive_authorized,
            )?)
        } else {
            if has_inbound_values || receive_authorized {
                return Err(EmoError::Channel(
                    "Instagram inbound settings require EMO_INSTAGRAM_INBOUND_ENABLED=true".into(),
                ));
            }
            None
        };

        let (mut config, outbound_inbound) = if outbound_configured {
            let access_token = require_guarded(ENV_ACCESS_TOKEN, access_token)?;
            let page_id = required_utf8(ENV_PAGE_ID, page_id)?;
            let allowed_recipients = required_utf8(ENV_ALLOWED_RECIPIENTS, allowed_recipients)?;
            let recipients = parse_allowed_recipients(&allowed_recipients)?
                .into_iter()
                .collect();
            (
                Self::from_parts(
                    page_id,
                    access_token,
                    recipients,
                    parse_strict_bool(ENV_SEND_AUTHORIZED, send_authorized, false)?,
                )?,
                inbound,
            )
        } else if let Some(inbound) = inbound {
            (Self::from_parts_with_inbound(inbound)?, None)
        } else {
            return Err(EmoError::Channel(
                "Instagram configuration requires outbound settings or enabled inbound settings"
                    .into(),
            ));
        };

        if let Some(inbound) = outbound_inbound {
            config.inbound = Some(inbound);
        }
        config.attachment_send_authorized = parse_strict_bool(
            ENV_ATTACHMENT_SEND_AUTHORIZED,
            attachment_send_authorized,
            false,
        )?;
        config.max_attachment_bytes = parse_bounded_usize(
            ENV_MAX_ATTACHMENT_BYTES,
            max_attachment_bytes,
            MAX_ATTACHMENT_BYTES,
            MAX_ATTACHMENT_BYTES,
        )?;
        config.validate()?;
        Ok(Some(config))
    }

    pub fn page_id(&self) -> &str {
        &self.page_id
    }

    pub fn allowed_recipients(&self) -> &BTreeSet<String> {
        &self.allowed_recipients
    }

    pub fn send_authorized(&self) -> bool {
        self.send_authorized
    }

    pub fn outbound_configured(&self) -> bool {
        self.outbound_configured
    }

    pub fn inbound(&self) -> Option<&InstagramInboundConfig> {
        self.inbound.as_ref()
    }

    pub fn attachment_send_authorized(&self) -> bool {
        self.attachment_send_authorized
    }

    pub fn max_attachment_bytes(&self) -> usize {
        self.max_attachment_bytes
    }

    pub fn allows_recipient(&self, recipient_id: &str) -> bool {
        self.allowed_recipients.contains(recipient_id)
    }

    pub(crate) fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.outbound_configured {
            normalize_page_id(&self.page_id)?;
            validate_recipients(self.allowed_recipients.iter().cloned().collect())?;
            validate_secret(ENV_ACCESS_TOKEN, &self.access_token)?;
        } else if self.send_authorized
            || !self.allowed_recipients.is_empty()
            || self.inbound.is_none()
        {
            return Err(EmoError::Channel(
                "Instagram outbound settings require Page id, access token, and recipient allowlist".into(),
            ));
        }
        if self.attachment_send_authorized && !self.send_authorized {
            return Err(EmoError::Channel(
                "Instagram attachment send authorization requires send authorization".into(),
            ));
        }
        if self.max_attachment_bytes == 0 || self.max_attachment_bytes > MAX_ATTACHMENT_BYTES {
            return Err(EmoError::Channel(format!(
                "{ENV_MAX_ATTACHMENT_BYTES} must be in 1..={MAX_ATTACHMENT_BYTES}"
            )));
        }
        if let Some(inbound) = &self.inbound {
            validate_secret(ENV_APP_SECRET, &inbound.app_secret)?;
            validate_secret(ENV_VERIFY_TOKEN, &inbound.verify_token)?;
            validate_account_ids(inbound.account_ids.iter().cloned().collect())?;
            validate_bounds(
                inbound.queue_capacity,
                inbound.dedup_capacity,
                inbound.dedup_ttl,
                inbound.max_body_bytes,
                inbound.max_timestamp_skew,
            )?;
        }
        Ok(())
    }
}

impl fmt::Debug for InstagramConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstagramConfig")
            .field("page_id", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("allowed_recipient_count", &self.allowed_recipients.len())
            .field("send_authorized", &self.send_authorized)
            .field("outbound_configured", &self.outbound_configured)
            .field("inbound_enabled", &self.inbound.is_some())
            .field("inbound", &self.inbound)
            .field(
                "attachment_send_authorized",
                &self.attachment_send_authorized,
            )
            .field("max_attachment_bytes", &self.max_attachment_bytes)
            .finish()
    }
}

#[cfg(test)]
fn parse_send_authorized(value: Option<std::ffi::OsString>) -> bool {
    value
        .and_then(|value| value.into_string().ok())
        .as_deref()
        .and_then(emo_core::config::parse_config_bool)
        .unwrap_or(false)
}

fn parse_strict_bool(
    name: &str,
    value: Option<std::ffi::OsString>,
    default: bool,
) -> EmoResult<bool> {
    let Some(value) = value else {
        return Ok(default);
    };
    let value = value
        .into_string()
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")))?;
    emo_core::config::parse_config_bool(&value)
        .ok_or_else(|| EmoError::Channel(format!("{name} must be true or false")))
}

fn parse_bounded_usize(
    name: &str,
    value: Option<std::ffi::OsString>,
    default: usize,
    max: usize,
) -> EmoResult<usize> {
    let Some(value) = value else {
        return Ok(default);
    };
    let value = value
        .into_string()
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")))?;
    let parsed = value
        .parse::<usize>()
        .map_err(|_| EmoError::Channel(format!("{name} must be an integer")))?;
    if parsed == 0 || parsed > max {
        return Err(EmoError::Channel(format!("{name} must be in 1..={max}")));
    }
    Ok(parsed)
}

fn parse_duration(
    name: &str,
    value: Option<std::ffi::OsString>,
    default: Duration,
    max: Duration,
) -> EmoResult<Duration> {
    parse_bounded_usize(
        name,
        value,
        default.as_secs() as usize,
        max.as_secs() as usize,
    )
    .map(|seconds| Duration::from_secs(seconds as u64))
}

fn validate_secret(name: &str, value: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > MAX_ACCESS_TOKEN_BYTES
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(EmoError::Channel(format!(
            "{name} must be a non-empty bounded secret without whitespace"
        )));
    }
    Ok(())
}

fn validate_bounds(
    queue_capacity: usize,
    dedup_capacity: usize,
    dedup_ttl: Duration,
    max_body_bytes: usize,
    max_timestamp_skew: Duration,
) -> EmoResult<()> {
    if queue_capacity == 0
        || queue_capacity > 65_536
        || dedup_capacity == 0
        || dedup_capacity > 1_000_000
        || dedup_ttl.is_zero()
        || dedup_ttl > Duration::from_secs(24 * 60 * 60)
        || max_body_bytes == 0
        || max_body_bytes > 16 * 1024 * 1024
        || max_timestamp_skew.is_zero()
        || max_timestamp_skew > Duration::from_secs(60 * 60)
    {
        return Err(EmoError::Channel(
            "Instagram inbound bounds are outside their allowed range".into(),
        ));
    }
    // The dedupe TTL has to cover the timestamp replay window. An event whose
    // timestamp is still inside the accepted skew window can be replayed at
    // any point until that window closes, so a TTL that expires first would
    // let an identical retry through. Require the TTL to exceed twice the
    // skew so the retained mapping always outlives the replay window.
    let replay_window = max_timestamp_skew.checked_mul(2).unwrap_or(Duration::MAX);
    if dedup_ttl <= replay_window {
        return Err(EmoError::Channel(format!(
            "{ENV_DEDUP_TTL_SECONDS} must exceed twice {ENV_MAX_TIMESTAMP_SKEW_SECONDS} so the dedupe TTL covers the timestamp replay window"
        )));
    }
    Ok(())
}

fn required_os_value(
    name: &str,
    value: Option<std::ffi::OsString>,
) -> EmoResult<std::ffi::OsString> {
    value.ok_or_else(|| {
        EmoError::Channel(format!("{name} is required when Instagram is configured"))
    })
}

fn required_utf8(name: &str, value: Option<std::ffi::OsString>) -> EmoResult<String> {
    required_os_value(name, value)?
        .into_string()
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")))
}

/// Move a secret environment value into zeroizing storage without requiring
/// it to be present. A missing value is not an error here: the caller decides
/// later whether this secret is needed for the selected mode.
fn guard_token(
    name: &str,
    value: Option<std::ffi::OsString>,
) -> EmoResult<Option<Zeroizing<String>>> {
    match value {
        None => Ok(None),
        Some(value) => required_token(name, Some(value)).map(Some),
    }
}

/// Require an already guarded secret value.
fn require_guarded(name: &str, value: Option<Zeroizing<String>>) -> EmoResult<Zeroizing<String>> {
    value.ok_or_else(|| {
        EmoError::Channel(format!("{name} is required when Instagram is configured"))
    })
}

#[cfg(unix)]
fn required_token(name: &str, value: Option<std::ffi::OsString>) -> EmoResult<Zeroizing<String>> {
    use std::os::unix::ffi::OsStringExt;

    let mut bytes = Zeroizing::new(required_os_value(name, value)?.into_vec());
    token_from_guarded_bytes(&mut bytes, name)
}

#[cfg(unix)]
fn token_from_guarded_bytes(bytes: &mut [u8], name: &str) -> EmoResult<Zeroizing<String>> {
    let result = std::str::from_utf8(bytes)
        .map(|value| Zeroizing::new(value.to_owned()))
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")));
    bytes.zeroize();
    result
}

#[cfg(windows)]
fn required_token(name: &str, value: Option<std::ffi::OsString>) -> EmoResult<Zeroizing<String>> {
    use std::os::windows::ffi::OsStringExt;

    let mut units = Zeroizing::new(required_os_value(name, value)?.encode_wide());
    token_from_guarded_wide(&mut units, name)
}

#[cfg(windows)]
fn token_from_guarded_wide(units: &mut [u16], name: &str) -> EmoResult<Zeroizing<String>> {
    let result = String::from_utf16(units)
        .map(Zeroizing::new)
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")));
    units.zeroize();
    result
}

#[cfg(not(any(unix, windows)))]
fn required_token(name: &str, value: Option<std::ffi::OsString>) -> EmoResult<Zeroizing<String>> {
    required_os_value(name, value)?
        .into_string()
        .map(Zeroizing::new)
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")))
}

/// Validate an opaque Meta identifier without assuming that it is numeric.
/// This deliberately conservative lexical boundary prevents path/query
/// injection; it is an emo safety rule, not a claim about Meta's ID grammar.
/// The Graph API's `me` alias is rejected because token rotation could otherwise
/// redirect a send to a different Page than the configured explicit Page id.
pub fn normalize_page_id(value: &str) -> EmoResult<()> {
    if value == "me" {
        return Err(EmoError::InvalidInput(
            "Facebook Page id must be explicit; the Graph API 'me' alias is unsupported".into(),
        ));
    }
    validate_identifier(value, MAX_PAGE_ID_BYTES, "Facebook Page id")
}

pub fn normalize_recipient_id(value: &str) -> EmoResult<String> {
    validate_identifier(value, MAX_RECIPIENT_ID_BYTES, "Instagram-scoped id")?;
    Ok(value.to_owned())
}

pub fn normalize_account_id(value: &str) -> EmoResult<String> {
    if value == "me" {
        return Err(EmoError::InvalidInput(
            "Instagram inbound account id must be explicit".into(),
        ));
    }
    validate_identifier(value, MAX_PAGE_ID_BYTES, "Instagram inbound account id")?;
    Ok(value.to_owned())
}

fn parse_account_ids(value: &str) -> EmoResult<Vec<String>> {
    if value.trim().is_empty() {
        return Err(EmoError::Channel(format!(
            "{ENV_INBOUND_ACCOUNT_IDS} must contain at least one Instagram account id"
        )));
    }
    value
        .split(',')
        .map(str::trim)
        .map(|entry| {
            if entry.is_empty() {
                return Err(EmoError::Channel(format!(
                    "{ENV_INBOUND_ACCOUNT_IDS} contains an empty entry"
                )));
            }
            normalize_account_id(entry)
        })
        .collect()
}

fn validate_account_ids(account_ids: Vec<String>) -> EmoResult<BTreeSet<String>> {
    if account_ids.is_empty() {
        return Err(EmoError::Channel(format!(
            "{ENV_INBOUND_ACCOUNT_IDS} must contain at least one Instagram account id"
        )));
    }
    if account_ids.len() > MAX_INBOUND_ACCOUNTS {
        return Err(EmoError::Channel(format!(
            "{ENV_INBOUND_ACCOUNT_IDS} supports at most {MAX_INBOUND_ACCOUNTS} accounts"
        )));
    }
    account_ids
        .into_iter()
        .map(|account_id| normalize_account_id(&account_id))
        .collect()
}

fn validate_identifier(value: &str, max_bytes: usize, label: &str) -> EmoResult<()> {
    if crate::identifier::is_valid_identifier(value, max_bytes) {
        Ok(())
    } else {
        Err(EmoError::InvalidInput(crate::identifier::identifier_error(
            label,
        )))
    }
}

pub fn parse_allowed_recipients(value: &str) -> EmoResult<BTreeSet<String>> {
    if value.trim().is_empty() {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECIPIENTS} must contain at least one Instagram-scoped id"
        )));
    }
    let recipients = value
        .split(',')
        .map(str::trim)
        .map(|entry| {
            if entry.is_empty() {
                return Err(EmoError::Channel(format!(
                    "{ENV_ALLOWED_RECIPIENTS} contains an empty entry"
                )));
            }
            normalize_recipient_id(entry)
        })
        .collect::<EmoResult<Vec<_>>>()?;
    validate_recipients(recipients)
}

fn validate_recipients(recipients: Vec<String>) -> EmoResult<BTreeSet<String>> {
    if recipients.is_empty() {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECIPIENTS} must contain at least one Instagram-scoped id"
        )));
    }
    let recipient_count = recipients.len();
    if recipient_count > MAX_ALLOWED_RECIPIENTS {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECIPIENTS} supports at most {MAX_ALLOWED_RECIPIENTS} recipients"
        )));
    }
    let mut validated = BTreeSet::new();
    for recipient in recipients {
        validated.insert(normalize_recipient_id(&recipient)?);
    }
    Ok(validated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_bounded_without_assuming_numeric_ids() {
        assert!(normalize_page_id("page-123_A").is_ok());
        assert_eq!(normalize_recipient_id("igsid-A_9").unwrap(), "igsid-A_9");
        // A dotted identifier is accepted by the shared grammar, so an id that
        // arrives inbound can also be configured.
        assert!(normalize_page_id("page.123_A").is_ok());
        assert_eq!(
            normalize_recipient_id("igsid.with.dots").unwrap(),
            "igsid.with.dots"
        );
        for invalid in [
            "", "me", ".", "..", "../page", "page?x=1", "page/id", "page id", "页面",
        ] {
            assert!(normalize_page_id(invalid).is_err(), "{invalid:?}");
        }
        assert!(normalize_recipient_id(&"a".repeat(129)).is_err());
    }

    #[test]
    fn graph_me_page_alias_is_rejected_but_explicit_opaque_ids_are_accepted() {
        assert!(normalize_page_id("me").is_err());
        assert!(InstagramConfig::new("me", "fixture-token", vec!["igsid-1".into()], true).is_err());
        for page_id in ["page-1", "page-123_A", "opaque-Page_9"] {
            let config =
                InstagramConfig::new(page_id, "fixture-token", vec!["igsid-1".into()], true)
                    .unwrap();
            assert_eq!(config.page_id(), page_id);
        }
    }

    #[test]
    fn runtime_config_rejects_graph_me_page_alias() {
        let error = InstagramConfig::from_env_values(
            Some("me".into()),
            Some("fixture-token".into()),
            Some("igsid-1".into()),
            Some("true".into()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("explicit"));
        assert!(error.contains("'me'"));
        assert!(!error.contains("fixture-token"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_token_fails_closed_without_echo() {
        use std::os::unix::ffi::OsStringExt;

        let error = InstagramConfig::from_env_values(
            Some("page-1".into()),
            Some(std::ffi::OsString::from_vec(
                b"fixture-secret-token-\xff".to_vec(),
            )),
            Some("igsid-1".into()),
            Some("true".into()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(ENV_ACCESS_TOKEN));
        assert!(error.contains("UTF-8"));
        assert!(!error.contains("fixture-secret-token"));
    }

    #[cfg(unix)]
    #[test]
    fn token_decoding_zeroizes_raw_bytes_on_success_and_failure() {
        let mut valid = *b"fixture-token";
        let token = token_from_guarded_bytes(&mut valid, ENV_ACCESS_TOKEN).unwrap();
        assert_eq!(&*token, "fixture-token");
        assert_eq!(valid, [0; 13]);

        let mut invalid = *b"fixture-secret-token-\xff";
        let error = token_from_guarded_bytes(&mut invalid, ENV_ACCESS_TOKEN)
            .unwrap_err()
            .to_string();
        assert!(invalid.iter().all(|byte| *byte == 0));
        assert!(error.contains(ENV_ACCESS_TOKEN));
        assert!(!error.contains("fixture-secret-token"));
    }

    #[cfg(windows)]
    #[test]
    fn non_utf8_token_fails_closed_without_echo_and_zeroizes_wide_units() {
        use std::os::windows::ffi::OsStringExt;

        let mut units = [b'f' as u16, b'i' as u16, 0xd800];
        let error = token_from_guarded_wide(&mut units, ENV_ACCESS_TOKEN)
            .unwrap_err()
            .to_string();
        assert_eq!(units, [0; 3]);
        assert!(error.contains(ENV_ACCESS_TOKEN));
        assert!(!error.contains("fi"));

        let error = InstagramConfig::from_env_values(
            Some("page-1".into()),
            Some(std::ffi::OsString::from_wide(&[b'f' as u16, 0xd800])),
            Some("igsid-1".into()),
            Some("true".into()),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(ENV_ACCESS_TOKEN));
        assert!(!error.contains("fi"));
    }

    fn outbound_config(send_authorized: Option<&str>) -> EmoResult<Option<InstagramConfig>> {
        InstagramConfig::from_env_complete(
            Some("page-1".into()),
            Some("fixture-token".into()),
            Some("igsid-1".into()),
            send_authorized.map(Into::into),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    fn inbound_only_config(
        ingress_configured: Option<&str>,
        attachment_send_authorized: Option<&str>,
    ) -> EmoResult<Option<InstagramConfig>> {
        InstagramConfig::from_env_complete(
            None,
            None,
            None,
            None,
            Some("true".into()),
            ingress_configured.map(Into::into),
            Some("fixture-app-secret".into()),
            Some("fixture-verify-token".into()),
            Some("ig-account-1".into()),
            None,
            None,
            None,
            None,
            None,
            attachment_send_authorized.map(Into::into),
            None,
            None,
        )
    }

    #[test]
    fn inbound_only_configuration_does_not_require_unused_outbound_credentials() {
        let config = inbound_only_config(None, None).unwrap().unwrap();
        assert!(!config.outbound_configured());
        assert!(!config.send_authorized());
        assert!(config.allowed_recipients().is_empty());
        let inbound = config.inbound().unwrap();
        assert!(!inbound.ingress_configured());
        assert!(inbound.allows_account("ig-account-1"));
        assert!(!inbound.allows_account("ig-account-2"));
        let debug = format!("{config:?}");
        assert!(!debug.contains("page-1"));
        assert!(!debug.contains("ig-account-1"));
        assert!(!debug.contains("igsid-1"));
        assert!(!debug.contains("fixture-app-secret"));
        assert!(!debug.contains("fixture-verify-token"));
    }

    #[test]
    fn inbound_ingress_and_outbound_authorization_remain_explicit() {
        let ready = inbound_only_config(Some("true"), None).unwrap().unwrap();
        assert!(ready.inbound().unwrap().ingress_configured());

        let disabled = inbound_only_config(Some("false"), None).unwrap().unwrap();
        assert!(!disabled.inbound().unwrap().ingress_configured());

        assert!(
            inbound_only_config(None, Some("true"))
                .unwrap_err()
                .to_string()
                .contains("requires send authorization")
        );

        let inbound = inbound_only_config(Some("true"), None)
            .unwrap()
            .unwrap()
            .inbound()
            .unwrap()
            .clone();
        let unauthorized_complete = outbound_config(Some("false"))
            .unwrap()
            .unwrap()
            .with_inbound(inbound.clone())
            .with_attachment_send_authorized(true);
        assert!(
            unauthorized_complete
                .validate()
                .unwrap_err()
                .to_string()
                .contains("requires send authorization")
        );

        let authorized_complete = outbound_config(Some("true"))
            .unwrap()
            .unwrap()
            .with_inbound(inbound)
            .with_attachment_send_authorized(true);
        authorized_complete.validate().unwrap();
        assert!(authorized_complete.send_authorized());
        assert!(authorized_complete.attachment_send_authorized());
        assert!(authorized_complete.inbound().unwrap().ingress_configured());

        assert!(
            InstagramConfig::from_env_complete(
                None,
                None,
                None,
                None,
                None,
                Some("true".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap_err()
            .to_string()
            .contains("INBOUND_ENABLED=true")
        );
    }

    #[test]
    fn allowlist_is_required_bounded_and_deduplicated() {
        let recipients = parse_allowed_recipients("igsid-2, igsid-1, igsid-2").unwrap();
        assert_eq!(recipients.len(), 2);
        assert!(recipients.contains("igsid-1"));
        assert!(parse_allowed_recipients("").is_err());
        assert!(parse_allowed_recipients("igsid-1,").is_err());
        assert!(parse_allowed_recipients("igsid:igsid-1").is_err());
    }

    #[test]
    fn send_authorization_parsing_fails_closed() {
        assert!(!parse_send_authorized(None));
        for value in ["0", "false", "FALSE", "", "yes", " true"] {
            assert!(!parse_send_authorized(Some(value.into())), "{value:?}");
        }
        for value in ["1", "true", "TRUE"] {
            assert!(parse_send_authorized(Some(value.into())), "{value:?}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            assert!(!parse_send_authorized(Some(std::ffi::OsString::from_vec(
                vec![0xff],
            ))));
        }
    }

    #[test]
    fn runtime_send_authorization_matches_doctor_validation() {
        assert!(
            outbound_config(Some("yes"))
                .unwrap_err()
                .to_string()
                .contains(ENV_SEND_AUTHORIZED)
        );
        assert!(
            !outbound_config(Some("false"))
                .unwrap()
                .unwrap()
                .send_authorized()
        );
        assert!(
            outbound_config(Some("true"))
                .unwrap()
                .unwrap()
                .send_authorized()
        );
    }

    #[test]
    fn send_authorization_is_explicit_and_preserved() {
        let authorized = InstagramConfig::new(
            "page-1",
            "fixture-secret-token",
            vec!["igsid-1".into()],
            true,
        )
        .unwrap();
        assert!(authorized.send_authorized());
        let disabled = InstagramConfig::new(
            "page-1",
            "fixture-secret-token",
            vec!["igsid-1".into()],
            false,
        )
        .unwrap();
        assert!(!disabled.send_authorized());
        let debug = format!("{authorized:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("fixture-secret-token"));
    }

    #[test]
    fn token_validation_never_echoes_the_value() {
        let error = InstagramConfig::new("page-1", "bad token", vec!["igsid-1".into()], true)
            .unwrap_err()
            .to_string();
        assert!(error.contains(ENV_ACCESS_TOKEN));
        assert!(!error.contains("bad token"));
    }

    #[test]
    fn page_and_recipient_errors_never_echo_the_token() {
        let token = "fixture-secret-token";
        let errors = [
            InstagramConfig::new("bad/page", token, vec!["igsid-1".into()], true)
                .unwrap_err()
                .to_string(),
            InstagramConfig::new("page-1", token, vec!["igsid:bad".into()], true)
                .unwrap_err()
                .to_string(),
        ];
        for error in errors {
            assert!(!error.contains(token), "{error}");
        }
    }

    #[test]
    fn dedupe_ttl_must_outlive_the_timestamp_replay_window() {
        let skew = Duration::from_secs(300);
        let inbound = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap();
        // A TTL that only equals the doubled skew leaves a future-dated event
        // replayable once the dedupe entry expires.
        let error = inbound
            .clone()
            .with_bounds(8, 16, skew * 2, 64 * 1024, skew)
            .unwrap_err()
            .to_string();
        assert!(error.contains(ENV_DEDUP_TTL_SECONDS), "{error}");
        assert!(error.contains(ENV_MAX_TIMESTAMP_SKEW_SECONDS), "{error}");
        assert!(
            inbound
                .clone()
                .with_bounds(8, 16, skew * 2 + Duration::from_secs(1), 64 * 1024, skew)
                .is_ok()
        );
        // The shipped defaults are safe.
        let defaults = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap();
        assert!(defaults.dedup_ttl() > defaults.max_timestamp_skew() * 2);
    }

    #[test]
    fn early_configuration_errors_never_echo_secret_values() {
        let app_secret = "fixture-app-secret-canary";
        let verify_token = "fixture-verify-token-canary";
        let access_token = "fixture-access-token-canary";

        // A malformed inbound boolean fails before any inbound secret is used.
        let malformed = InstagramConfig::from_env_complete(
            None,
            None,
            None,
            None,
            Some("yes".into()),
            None,
            Some(app_secret.into()),
            Some(verify_token.into()),
            Some("ig-account-1".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(malformed.contains(ENV_INBOUND_ENABLED), "{malformed}");
        assert!(!malformed.contains(app_secret), "{malformed}");
        assert!(!malformed.contains(verify_token), "{malformed}");

        // Inbound settings without explicit enablement are rejected, and the
        // rejection names the setting instead of the secret.
        let disabled = InstagramConfig::from_env_complete(
            None,
            None,
            None,
            None,
            Some("false".into()),
            None,
            Some(app_secret.into()),
            Some(verify_token.into()),
            Some("ig-account-1".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(disabled.contains("INBOUND_ENABLED=true"), "{disabled}");
        assert!(!disabled.contains(app_secret), "{disabled}");
        assert!(!disabled.contains(verify_token), "{disabled}");

        // An invalid Page id fails after the outbound token was collected.
        let invalid_page = InstagramConfig::from_env_complete(
            Some("me".into()),
            Some(access_token.into()),
            Some("igsid-1".into()),
            Some("true".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(!invalid_page.contains(access_token), "{invalid_page}");
    }
}
