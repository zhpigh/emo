use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use emo_core::{EmoError, EmoResult};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::normalize::StatusVisibility;

pub const ENV_BASE_URL: &str = "EMO_MASTODON_BASE_URL";
pub const ENV_ACCESS_TOKEN: &str = "EMO_MASTODON_ACCESS_TOKEN";
pub const ENV_ALLOW_SEND: &str = "EMO_MASTODON_ALLOW_SEND";
pub const ENV_VISIBILITY: &str = "EMO_MASTODON_VISIBILITY";
pub const ENV_ALLOWED_ACCOUNTS: &str = "EMO_MASTODON_ALLOWED_ACCOUNTS";
pub const ENV_POLL_INTERVAL_MS: &str = "EMO_MASTODON_POLL_INTERVAL_MS";

pub const DEFAULT_POLL_INTERVAL_MS: u64 = 10_000;
pub const MIN_POLL_INTERVAL_MS: u64 = 1_000;
pub const MAX_POLL_INTERVAL_MS: u64 = 60_000;
pub const DEFAULT_VISIBILITY: StatusVisibility = StatusVisibility::Unlisted;

/// Validate and normalize an operator-selected Mastodon HTTPS origin.
///
/// A base URL identifies one instance and must not contain credentials, a query,
/// a fragment, or a path. Localhost and literal IP hosts are rejected so an
/// owner cannot accidentally send an OAuth token to a non-federated endpoint.
pub fn validate_instance_base_url(value: &str) -> Result<String, EmoError> {
    let invalid = || {
        EmoError::Channel(
            "EMO_MASTODON_BASE_URL must be a canonical HTTPS instance origin without credentials, query, fragment, port, or path"
                .into(),
        )
    };
    let value = value.trim();
    if value.len() > 253 || value.is_empty() {
        return Err(invalid());
    }
    let url = Url::parse(value).map_err(|_| invalid())?;
    let host = match url.host() {
        Some(Host::Domain(host)) if !host.ends_with('.') => host,
        _ => return Err(invalid()),
    };
    let authority = value
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    if url.scheme() != "https"
        || host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || authority.contains(':')
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port().is_some()
        || url.path() != "/"
    {
        return Err(invalid());
    }
    Ok(format!("https://{}", url.host_str().ok_or_else(invalid)?))
}

#[derive(Clone)]
pub struct MastodonConfig {
    base_url: String,
    access_token: Zeroizing<String>,
    allow_send: bool,
    visibility: StatusVisibility,
    allowed_accounts: BTreeSet<String>,
    poll_interval: Duration,
}

impl MastodonConfig {
    pub fn new(
        base_url: impl Into<String>,
        access_token: impl Into<String>,
        allow_send: bool,
        visibility: StatusVisibility,
        allowed_accounts: impl IntoIterator<Item = String>,
        poll_interval: Duration,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            access_token: Zeroizing::new(access_token.into()),
            allow_send,
            visibility,
            allowed_accounts: allowed_accounts.into_iter().collect(),
            poll_interval,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn allow_send(&self) -> bool {
        self.allow_send
    }

    pub fn visibility(&self) -> StatusVisibility {
        self.visibility
    }

    pub fn allowed_accounts(&self) -> &BTreeSet<String> {
        &self.allowed_accounts
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn account_allowed(&self, account_id: &str) -> bool {
        self.allowed_accounts.contains(account_id)
    }

    pub fn validate(&self) -> EmoResult<()> {
        if validate_instance_base_url(&self.base_url)? != self.base_url {
            return Err(EmoError::Channel(
                "EMO_MASTODON_BASE_URL must use the canonical HTTPS origin".into(),
            ));
        }
        if !valid_access_token(&self.access_token) {
            return Err(EmoError::Channel(
                "EMO_MASTODON_ACCESS_TOKEN must be nonempty visible ASCII without whitespace"
                    .into(),
            ));
        }
        if !(MIN_POLL_INTERVAL_MS..=MAX_POLL_INTERVAL_MS).contains(
            &self
                .poll_interval
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        ) {
            return Err(EmoError::Channel(format!(
                "EMO_MASTODON_POLL_INTERVAL_MS must be between {MIN_POLL_INTERVAL_MS} and {MAX_POLL_INTERVAL_MS}"
            )));
        }
        if self.allowed_accounts.len() > 256
            || self
                .allowed_accounts
                .iter()
                .any(|account| !valid_account_id(account))
        {
            return Err(EmoError::Channel(
                "EMO_MASTODON_ALLOWED_ACCOUNTS must contain at most 256 Mastodon account IDs"
                    .into(),
            ));
        }
        Ok(())
    }

    /// Read local environment configuration only. Missing optional settings use
    /// fail-closed defaults; partial or malformed configuration is rejected.
    pub fn from_env() -> EmoResult<Option<Self>> {
        if std::env::var_os(ENV_BASE_URL).is_none() && std::env::var_os(ENV_ACCESS_TOKEN).is_none()
        {
            return Ok(None);
        }
        let base_url = required(ENV_BASE_URL)?;
        let access_token = required(ENV_ACCESS_TOKEN)?;
        let allow_send = match optional(ENV_ALLOW_SEND)? {
            None => false,
            Some(value) => match value.as_str() {
                "1" | "true" | "TRUE" => true,
                "0" | "false" | "FALSE" => false,
                _ => {
                    return Err(EmoError::Channel(
                        "EMO_MASTODON_ALLOW_SEND must be 0/1/true/false".into(),
                    ));
                }
            },
        };
        let visibility = match optional(ENV_VISIBILITY)?.as_deref() {
            None => DEFAULT_VISIBILITY,
            Some("public") => StatusVisibility::Public,
            Some("unlisted") => StatusVisibility::Unlisted,
            Some("private") => StatusVisibility::Private,
            Some("direct") => StatusVisibility::Direct,
            _ => {
                return Err(EmoError::Channel(
                    "EMO_MASTODON_VISIBILITY must be public, unlisted, private, or direct".into(),
                ));
            }
        };
        let allowed_accounts = match optional(ENV_ALLOWED_ACCOUNTS)? {
            None => BTreeSet::new(),
            Some(value) => value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        let poll_interval = match optional(ENV_POLL_INTERVAL_MS)? {
            None => DEFAULT_POLL_INTERVAL_MS,
            Some(value) => value.parse::<u64>().map_err(|_| {
                EmoError::Channel("EMO_MASTODON_POLL_INTERVAL_MS must be an integer".into())
            })?,
        };
        let config = Self::new(
            base_url,
            access_token,
            allow_send,
            visibility,
            allowed_accounts,
            Duration::from_millis(poll_interval),
        );
        config.validate()?;
        Ok(Some(config))
    }
}

fn required(name: &str) -> EmoResult<String> {
    let value = optional(name)?.ok_or_else(|| {
        EmoError::Channel(format!(
            "{name} is required when Mastodon configuration is present"
        ))
    })?;
    if value.is_empty() {
        return Err(EmoError::Channel(format!("{name} must not be empty")));
    }
    Ok(value)
}

fn optional(name: &str) -> EmoResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(EmoError::Channel(format!("{name} is not valid UTF-8"))),
    }
}

/// Validate an OAuth access token without exposing or normalizing it.
pub fn valid_access_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= 4096 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(crate) fn valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

impl fmt::Debug for MastodonConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MastodonConfig")
            .field("base_url", &self.base_url)
            .field("access_token", &"<redacted>")
            .field("allow_send", &self.allow_send)
            .field("visibility", &self.visibility)
            .field("allowed_accounts", &self.allowed_accounts)
            .field("poll_interval", &self.poll_interval)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str) -> MastodonConfig {
        MastodonConfig::new(
            base_url,
            "synthetic-token",
            false,
            DEFAULT_VISIBILITY,
            [],
            Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
        )
    }

    #[test]
    fn only_canonical_https_origins_are_accepted() {
        assert_eq!(
            validate_instance_base_url("https://mastodon.example").unwrap(),
            "https://mastodon.example"
        );
        assert_eq!(
            validate_instance_base_url("https://mastodon.example/").unwrap(),
            "https://mastodon.example"
        );
        assert_eq!(
            validate_instance_base_url("HTTPS://MASTODON.EXAMPLE").unwrap(),
            "https://mastodon.example"
        );
        for value in [
            "http://mastodon.example",
            "https://user:secret@mastodon.example",
            "https://mastodon.example:8443",
            "https://mastodon.example:443",
            "https://mastodon.example.",
            "https://mastodon.example/api",
            "https://mastodon.example/?token=secret",
            "https://mastodon.example/#fragment",
            "https://127.0.0.1",
            "https://localhost",
            "https://localhost.",
        ] {
            assert!(validate_instance_base_url(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn send_is_opt_in_and_debug_redacts_the_token() {
        let disabled = config("https://mastodon.example");
        assert!(!disabled.allow_send());
        assert!(!format!("{disabled:?}").contains("synthetic-token"));
        assert!(config("https://mastodon.example").validate().is_ok());
        let enabled = MastodonConfig::new(
            "https://mastodon.example",
            "synthetic-token",
            true,
            DEFAULT_VISIBILITY,
            ["123".to_owned()],
            Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
        );
        assert!(enabled.allow_send());
        assert!(enabled.account_allowed("123"));
        assert!(!enabled.account_allowed("456"));
        for token in ["", "bad token", "bad\0token", "tökén"] {
            let invalid = MastodonConfig::new(
                "https://mastodon.example",
                token,
                false,
                DEFAULT_VISIBILITY,
                [],
                Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
            );
            assert!(invalid.validate().is_err());
        }
    }
}
