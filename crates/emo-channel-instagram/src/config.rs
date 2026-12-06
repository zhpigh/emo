use std::collections::BTreeSet;
use std::fmt;

use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const ENV_PAGE_ID: &str = "EMO_INSTAGRAM_PAGE_ID";
pub const ENV_ACCESS_TOKEN: &str = "EMO_INSTAGRAM_ACCESS_TOKEN";
pub const ENV_ALLOWED_RECIPIENTS: &str = "EMO_INSTAGRAM_ALLOWED_RECIPIENTS";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_INSTAGRAM_SEND_AUTHORIZED";

pub const MAX_PAGE_ID_BYTES: usize = 128;
pub const MAX_RECIPIENT_ID_BYTES: usize = 128;
pub const MAX_ALLOWED_RECIPIENTS: usize = 64;
pub const MAX_ACCESS_TOKEN_BYTES: usize = 4_096;

/// Environment-only configuration for the Page-linked Instagram Messaging API.
///
/// The recipient allowlist and explicit owner send authorization are mandatory
/// adapter-level send boundaries. The daemon's global policy remains an
/// additional gate. Construction performs no network I/O.
#[derive(Clone)]
pub struct InstagramConfig {
    page_id: String,
    access_token: Zeroizing<String>,
    allowed_recipients: BTreeSet<String>,
    send_authorized: bool,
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
        })
    }

    /// Read configuration from environment-variable names only. No credential
    /// value is included in diagnostics and no network request is made.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let page_id = std::env::var_os(ENV_PAGE_ID);
        let access_token = std::env::var_os(ENV_ACCESS_TOKEN);
        let allowed_recipients = std::env::var_os(ENV_ALLOWED_RECIPIENTS);
        let send_authorized = std::env::var_os(ENV_SEND_AUTHORIZED);
        if page_id.is_none()
            && access_token.is_none()
            && allowed_recipients.is_none()
            && send_authorized.is_none()
        {
            return Ok(None);
        }

        // Wrap a valid token before any fallible Page or recipient validation so
        // configuration-error paths still wipe its backing allocation.
        let access_token = Zeroizing::new(required_utf8(ENV_ACCESS_TOKEN, access_token)?);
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

    pub fn page_id(&self) -> &str {
        &self.page_id
    }

    pub fn allowed_recipients(&self) -> &BTreeSet<String> {
        &self.allowed_recipients
    }

    pub fn send_authorized(&self) -> bool {
        self.send_authorized
    }

    pub fn allows_recipient(&self, recipient_id: &str) -> bool {
        self.allowed_recipients.contains(recipient_id)
    }

    pub(crate) fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn validate(&self) -> EmoResult<()> {
        validate_identifier(&self.page_id, MAX_PAGE_ID_BYTES, "Facebook Page id")?;
        validate_recipients(self.allowed_recipients.iter().cloned().collect())?;
        if self.access_token.is_empty()
            || self.access_token.len() > MAX_ACCESS_TOKEN_BYTES
            || self
                .access_token
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        {
            return Err(EmoError::Channel(format!(
                "{ENV_ACCESS_TOKEN} must be a non-empty bounded token without whitespace"
            )));
        }
        Ok(())
    }
}

impl fmt::Debug for InstagramConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InstagramConfig")
            .field("page_id", &self.page_id)
            .field("access_token", &"<redacted>")
            .field("allowed_recipient_count", &self.allowed_recipients.len())
            .field("send_authorized", &self.send_authorized)
            .finish()
    }
}

fn parse_send_authorized(value: Option<std::ffi::OsString>) -> bool {
    value
        .and_then(|value| value.into_string().ok())
        .as_deref()
        .and_then(emo_core::config::parse_config_bool)
        .unwrap_or(false)
}

fn required_utf8(name: &str, value: Option<std::ffi::OsString>) -> EmoResult<String> {
    value
        .ok_or_else(|| {
            EmoError::Channel(format!("{name} is required when Instagram is configured"))
        })?
        .into_string()
        .map_err(|_| EmoError::Channel(format!("{name} must be valid UTF-8")))
}

/// Validate an opaque Meta identifier without assuming that it is numeric.
/// This deliberately conservative lexical boundary prevents path/query
/// injection; it is an emo safety rule, not a claim about Meta's ID grammar.
pub fn normalize_page_id(value: &str) -> EmoResult<()> {
    validate_identifier(value, MAX_PAGE_ID_BYTES, "Facebook Page id")
}

pub fn normalize_recipient_id(value: &str) -> EmoResult<String> {
    validate_identifier(value, MAX_RECIPIENT_ID_BYTES, "Instagram-scoped id")?;
    Ok(value.to_owned())
}

fn validate_identifier(value: &str, max_bytes: usize, label: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > max_bytes
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(EmoError::InvalidInput(format!(
            "{label} must be a bounded opaque identifier using ASCII letters, digits, '_' or '-'"
        )));
    }
    Ok(())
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
        for invalid in ["", "../page", "page?x=1", "page/id", "page id", "页面"] {
            assert!(normalize_page_id(invalid).is_err(), "{invalid:?}");
        }
        assert!(normalize_recipient_id(&"a".repeat(129)).is_err());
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
}
