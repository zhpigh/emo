//! Configuration for the X (Twitter) DM adapter.
//!
//! Every secret enters emo through the daemon environment, exactly like the
//! other channel adapters. Nothing here is read from a config file, and no
//! credential is ever written to a log line.

use std::fmt;
use std::time::Duration;

use emo_core::{ChannelReadiness, EmoError};
use zeroize::Zeroizing;

/// The only API host this adapter talks to.
pub const API_BASE: &str = "https://api.x.com";

/// Official OAuth 2.0 authorization endpoint.
pub const AUTHORIZE_URL: &str = "https://x.com/i/oauth2/authorize";

/// Official OAuth 2.0 token endpoint.
pub const TOKEN_URL: &str = "https://api.x.com/2/oauth2/token";

/// Official OAuth 2.0 revocation endpoint.
pub const REVOKE_URL: &str = "https://api.x.com/2/oauth2/revoke";

/// The four user-context scopes this adapter requests. No other scope is
/// requested, and `offline.access` is deliberately not requested.
pub const SCOPES: [&str; 4] = ["dm.read", "dm.write", "tweet.read", "users.read"];

pub const ENV_ACCESS_TOKEN: &str = "EMO_X_ACCESS_TOKEN";
pub const ENV_CLIENT_ID: &str = "EMO_X_CLIENT_ID";
pub const ENV_REDIRECT_URI: &str = "EMO_X_REDIRECT_URI";
pub const ENV_READINESS: &str = "EMO_X_READINESS";
pub const ENV_POLL_INTERVAL_SECONDS: &str = "EMO_X_POLL_INTERVAL_SECONDS";
pub const ENV_MAX_RESULTS: &str = "EMO_X_MAX_RESULTS";
pub const ENV_USER_ID: &str = "EMO_X_USER_ID";

/// Default seconds between polls. The documented DM read quota is as low as
/// 15 requests per 15 minutes per user, so the default poll cadence is kept
/// well below that ceiling.
pub const DEFAULT_POLL_INTERVAL_SECONDS: u64 = 180;

/// Shortest poll interval emo accepts. With one request per cycle this keeps
/// the default cadence at five requests per fifteen minutes, below the lowest
/// documented DM read quota and leaving room for reconciliation traffic.
pub const MIN_POLL_INTERVAL_SECONDS: u64 = 180;

/// Longest poll interval emo accepts.
pub const MAX_POLL_INTERVAL_SECONDS: u64 = 3_600;

/// Default page size. The documented `max_results` range is 1-100.
pub const DEFAULT_MAX_RESULTS: usize = 50;

/// Upper bound for the documented `max_results` range.
pub const MAX_RESULTS_LIMIT: usize = 100;

/// How many pages a single poll cycle may walk. One page keeps the default
/// cadence below the lowest documented read quota; a backlog is drained over
/// subsequent cycles instead of one burst of requests.
pub const MAX_PAGES_PER_POLL: usize = 1;

/// Readiness markers an owner may set once the matching evidence exists.
///
/// These are owner attestations, not automatic detection: emo cannot inspect
/// the X Console. `live_verified` must only be set after the documented live
/// acceptance steps in `docs/subsystems/emo-channel-x.md` were completed.
pub const READINESS_IMPLEMENTED: &str = "implemented_but_unverified";
pub const READINESS_MISSING_ENTITLEMENT: &str = "missing_entitlement";
pub const READINESS_LIVE_VERIFIED: &str = "live_verified";

#[derive(Clone)]
pub struct XConfig {
    client_id: Option<String>,
    redirect_uri: Option<String>,
    access_token: Zeroizing<String>,
    api_base: String,
    poll_interval: Duration,
    max_results: usize,
    readiness: ChannelReadiness,
    user_id: Option<String>,
}

impl XConfig {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            client_id: None,
            redirect_uri: None,
            access_token: Zeroizing::new(access_token.into()),
            api_base: API_BASE.to_owned(),
            poll_interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECONDS),
            max_results: DEFAULT_MAX_RESULTS,
            readiness: ChannelReadiness::ImplementedButUnverified,
            user_id: None,
        }
    }

    /// Read the adapter configuration from the daemon environment.
    ///
    /// `None` means the owner has not configured X at all, so the daemon does
    /// not register the channel and makes no claim about it. When some X
    /// variable is present but the access token is missing, the channel is
    /// still registered and reports [`ChannelReadiness::MissingCredentials`].
    pub fn from_env() -> Result<Option<Self>, EmoError> {
        // Wrap the original credential before reading any other setting,
        // including settings whose decoding may fail.
        let access_token = env_text(ENV_ACCESS_TOKEN)?.map(Zeroizing::new);
        let client_id = env_text(ENV_CLIENT_ID)?
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let redirect_uri = env_text(ENV_REDIRECT_URI)?.filter(|v| !v.is_empty());
        let readiness = env_text(ENV_READINESS)?.filter(|v| !v.is_empty());
        let poll_interval = env_text(ENV_POLL_INTERVAL_SECONDS)?;
        let max_results = env_text(ENV_MAX_RESULTS)?;
        let user_id = env_text(ENV_USER_ID)?.filter(|v| !v.is_empty());

        if access_token.is_none()
            && client_id.is_none()
            && redirect_uri.is_none()
            && readiness.is_none()
            && poll_interval.is_none()
            && max_results.is_none()
            && user_id.is_none()
        {
            return Ok(None);
        }

        let mut config = Self::new(
            access_token
                .as_ref()
                .map_or_else(String::new, |value| value.trim().to_owned()),
        );
        config.client_id = client_id;
        config.redirect_uri = redirect_uri;
        config.user_id = user_id;
        config.readiness = parse_readiness(readiness.as_deref())?;
        config.poll_interval = Duration::from_secs(parse_poll_interval(poll_interval.as_deref())?);
        config.max_results = parse_max_results(max_results.as_deref())?;
        config.validate()?;
        Ok(Some(config))
    }

    pub fn client_id(&self) -> Option<&str> {
        self.client_id.as_deref()
    }

    pub fn redirect_uri(&self) -> Option<&str> {
        self.redirect_uri.as_deref()
    }

    pub fn access_token(&self) -> &Zeroizing<String> {
        &self.access_token
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn max_results(&self) -> usize {
        self.max_results
    }

    pub fn readiness(&self) -> ChannelReadiness {
        self.readiness
    }

    pub fn user_id(&self) -> Option<&str> {
        self.user_id.as_deref()
    }

    pub fn with_client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    pub fn with_redirect_uri(mut self, redirect_uri: impl Into<String>) -> Self {
        self.redirect_uri = Some(redirect_uri.into());
        self
    }

    pub fn with_readiness(mut self, readiness: ChannelReadiness) -> Self {
        self.readiness = readiness;
        self
    }

    /// Point the adapter at another API base.
    ///
    /// Only used by the in-process mock server in the crate tests. The
    /// production path always uses [`API_BASE`].
    #[doc(hidden)]
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    pub fn validate(&self) -> Result<(), EmoError> {
        if let Some(user_id) = self.user_id.as_deref()
            && !crate::model::is_numeric_id(user_id)
        {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_USER_ID} must be a numeric X user id"
            )));
        }
        if !self.access_token.is_empty() && self.user_id.is_none() {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_USER_ID} is required when {ENV_ACCESS_TOKEN} is configured"
            )));
        }
        if self.max_results == 0 || self.max_results > MAX_RESULTS_LIMIT {
            return Err(EmoError::InvalidInput(format!(
                "X max_results must be between 1 and {MAX_RESULTS_LIMIT}"
            )));
        }
        if self.api_base != API_BASE && !cfg!(test) {
            return Err(EmoError::InvalidInput(
                "X API base is fixed to api.x.com outside tests".into(),
            ));
        }
        let url = url::Url::parse(&self.api_base)
            .map_err(|_| EmoError::InvalidInput("X API base is not a URL".into()))?;
        let host = url.host_str().unwrap_or_default();
        let loopback = url.scheme() == "http"
            && (host == "127.0.0.1" || host == "localhost" || host == "::1")
            && cfg!(test);
        if (url.scheme() != "https" && !loopback) || (host != "api.x.com" && !loopback) {
            return Err(EmoError::InvalidInput(
                "X API base must use api.x.com over HTTPS (loopback is test-only)".into(),
            ));
        }
        if url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(EmoError::InvalidInput(
                "X API base must not carry credentials, a query string, or a fragment".into(),
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for XConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XConfig")
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("access_token", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("poll_interval", &self.poll_interval)
            .field("max_results", &self.max_results)
            .field("readiness", &self.readiness)
            .field("user_id", &self.user_id)
            .finish()
    }
}

fn env_text(name: &'static str) -> Result<Option<String>, EmoError> {
    decode_env_text(name, std::env::var(name))
}

fn decode_env_text(
    name: &'static str,
    value: Result<String, std::env::VarError>,
) -> Result<Option<String>, EmoError> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(value)) => {
            // The invalid bytes may still contain credential material.
            let _discarded = Zeroizing::new(value.into_encoded_bytes());
            Err(EmoError::InvalidInput(format!("{name} must be Unicode")))
        }
    }
}

/// Parse the owner-attested readiness marker. An unknown value is an error
/// rather than a silent default: an unrecognized marker must not be read as
/// "verified".
pub fn parse_readiness(value: Option<&str>) -> Result<ChannelReadiness, EmoError> {
    let Some(value) = value else {
        return Ok(ChannelReadiness::ImplementedButUnverified);
    };
    match value {
        READINESS_IMPLEMENTED => Ok(ChannelReadiness::ImplementedButUnverified),
        READINESS_MISSING_ENTITLEMENT => Ok(ChannelReadiness::MissingEntitlement),
        READINESS_LIVE_VERIFIED => Ok(ChannelReadiness::LiveVerified),
        other => Err(EmoError::InvalidInput(format!(
            "{ENV_READINESS} must be one of {READINESS_IMPLEMENTED}, \
             {READINESS_MISSING_ENTITLEMENT}, {READINESS_LIVE_VERIFIED}, got {other}"
        ))),
    }
}

fn parse_poll_interval(value: Option<&str>) -> Result<u64, EmoError> {
    let Some(value) = value else {
        return Ok(DEFAULT_POLL_INTERVAL_SECONDS);
    };
    let seconds: u64 = value.trim().parse().map_err(|_| {
        EmoError::InvalidInput(format!("{ENV_POLL_INTERVAL_SECONDS} must be a number"))
    })?;
    if !(MIN_POLL_INTERVAL_SECONDS..=MAX_POLL_INTERVAL_SECONDS).contains(&seconds) {
        return Err(EmoError::InvalidInput(format!(
            "{ENV_POLL_INTERVAL_SECONDS} must be between {MIN_POLL_INTERVAL_SECONDS} and \
             {MAX_POLL_INTERVAL_SECONDS}"
        )));
    }
    Ok(seconds)
}

fn parse_max_results(value: Option<&str>) -> Result<usize, EmoError> {
    let Some(value) = value else {
        return Ok(DEFAULT_MAX_RESULTS);
    };
    let results: usize = value
        .trim()
        .parse()
        .map_err(|_| EmoError::InvalidInput(format!("{ENV_MAX_RESULTS} must be a number")))?;
    if results == 0 || results > MAX_RESULTS_LIMIT {
        return Err(EmoError::InvalidInput(format!(
            "{ENV_MAX_RESULTS} must be between 1 and {MAX_RESULTS_LIMIT}"
        )));
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn non_unicode_environment_settings_are_not_treated_as_absent() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

        assert_eq!(
            decode_env_text(
                ENV_POLL_INTERVAL_SECONDS,
                Err(std::env::VarError::NotPresent)
            )
            .unwrap(),
            None
        );
        let invalid = OsString::from_vec(vec![0xff]);
        let error = decode_env_text(
            ENV_POLL_INTERVAL_SECONDS,
            Err(std::env::VarError::NotUnicode(invalid)),
        )
        .unwrap_err();
        assert!(
            matches!(error, EmoError::InvalidInput(detail) if detail == "EMO_X_POLL_INTERVAL_SECONDS must be Unicode")
        );
    }

    #[test]
    fn readiness_markers_are_distinct_and_fail_closed() {
        assert_eq!(
            parse_readiness(None).unwrap(),
            ChannelReadiness::ImplementedButUnverified
        );
        assert_eq!(
            parse_readiness(Some(READINESS_IMPLEMENTED)).unwrap(),
            ChannelReadiness::ImplementedButUnverified
        );
        assert_eq!(
            parse_readiness(Some(READINESS_MISSING_ENTITLEMENT)).unwrap(),
            ChannelReadiness::MissingEntitlement
        );
        assert_eq!(
            parse_readiness(Some(READINESS_LIVE_VERIFIED)).unwrap(),
            ChannelReadiness::LiveVerified
        );
        assert!(parse_readiness(Some("live_verified ")).is_err());
        assert!(parse_readiness(Some("verified")).is_err());
        assert!(parse_readiness(Some("")).is_err());
    }

    #[test]
    fn poll_interval_is_bounded() {
        assert_eq!(
            parse_poll_interval(None).unwrap(),
            DEFAULT_POLL_INTERVAL_SECONDS
        );
        assert_eq!(parse_poll_interval(Some("180")).unwrap(), 180);
        assert!(parse_poll_interval(Some("179")).is_err());
        assert!(parse_poll_interval(Some("3601")).is_err());
        assert!(parse_poll_interval(Some("soon")).is_err());
    }

    #[test]
    fn max_results_stays_inside_the_documented_range() {
        assert_eq!(parse_max_results(None).unwrap(), DEFAULT_MAX_RESULTS);
        assert_eq!(parse_max_results(Some("1")).unwrap(), 1);
        assert_eq!(parse_max_results(Some("100")).unwrap(), 100);
        assert!(parse_max_results(Some("0")).is_err());
        assert!(parse_max_results(Some("101")).is_err());
    }

    #[test]
    fn api_base_must_be_https_and_credential_free() {
        let config = XConfig::new("token").with_user_id("42");
        assert!(config.validate().is_ok());
        assert!(XConfig::new("token").validate().is_err());
        assert!(
            XConfig::new("token")
                .with_user_id("abc")
                .validate()
                .is_err()
        );
        assert!(XConfig::new("").validate().is_ok());

        let config = XConfig::new("token")
            .with_user_id("42")
            .with_api_base("http://api.x.com");
        assert!(config.validate().is_err());

        let config = XConfig::new("token")
            .with_user_id("42")
            .with_api_base("https://user:pw@api.x.com");
        assert!(config.validate().is_err());

        let config = XConfig::new("token")
            .with_user_id("42")
            .with_api_base("https://api.x.com?token=secret");
        assert!(config.validate().is_err());

        let config = XConfig::new("token")
            .with_user_id("42")
            .with_api_base("https://api.x.com#token=secret");
        assert!(config.validate().is_err());

        // The loopback base is only reachable from the crate's own tests.
        let config = XConfig::new("token")
            .with_user_id("42")
            .with_api_base("http://127.0.0.1:8080");
        assert!(config.validate().is_ok());
    }

    #[test]
    fn debug_output_never_shows_the_access_token() {
        let config = XConfig::new("super-secret-token");
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("<redacted>"));
    }
}
