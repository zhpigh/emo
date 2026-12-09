use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_core::{EmoError, EmoResult};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

pub const ENV_ENABLE: &str = "EMO_WECHAT_ILINK";
pub const ENV_TOKEN: &str = "EMO_WECHAT_ILINK_TOKEN";
pub const ENV_USER_ID: &str = "EMO_WECHAT_ILINK_USER_ID";
pub const ENV_BOT_ID: &str = "EMO_WECHAT_ILINK_BOT_ID";
pub const ENV_BASE_URL: &str = "EMO_WECHAT_ILINK_BASE_URL";
pub const ENV_ALLOWED_TARGETS: &str = "EMO_WECHAT_ILINK_ALLOWED_TARGETS";
pub const ENV_POLL_TIMEOUT_MS: &str = "EMO_WECHAT_ILINK_POLL_TIMEOUT_MS";
pub const ENV_REQUEST_TIMEOUT_MS: &str = "EMO_WECHAT_ILINK_REQUEST_TIMEOUT_MS";
pub const ENV_SESSION_TTL_MS: &str = "EMO_WECHAT_ILINK_SESSION_TTL_MS";
pub const ENV_ROUTE_TAG: &str = "EMO_WECHAT_ILINK_ROUTE_TAG";

pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
pub const DEFAULT_POLL_TIMEOUT_MS: u64 = 35_000;
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 45_000;
pub const DEFAULT_SESSION_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MIN_POLL_TIMEOUT_MS: u64 = 5_000;
pub const MAX_POLL_TIMEOUT_MS: u64 = 60_000;
pub const MIN_REQUEST_TIMEOUT_MS: u64 = 10_000;
pub const MAX_REQUEST_TIMEOUT_MS: u64 = 120_000;
pub const MIN_SESSION_TTL_MS: u64 = 60_000;
pub const MAX_SESSION_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
pub const MAX_TOKEN_BYTES: usize = 4096;
pub const MAX_ID_BYTES: usize = 512;
pub const MAX_TARGETS: usize = 256;

/// Session identity bound to the live token. It is empty while the daemon is
/// waiting for an owner QR login.
#[derive(Default)]
struct Identity {
    user_id: String,
    bot_id: Option<String>,
    /// True when the owner's own id was added because no explicit allowlist
    /// was configured; logout removes exactly that implicit entry.
    implicit_owner_target: bool,
}

#[derive(Clone)]
pub struct WeChatIlinkConfig {
    token: Arc<Mutex<Zeroizing<String>>>,
    identity: Arc<Mutex<Identity>>,
    base_url: Url,
    allowed_targets: Arc<Mutex<BTreeSet<String>>>,
    poll_timeout: Duration,
    request_timeout: Duration,
    session_ttl: Duration,
    route_tag: Option<String>,
}

impl WeChatIlinkConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token: impl Into<String>,
        user_id: impl Into<String>,
        bot_id: Option<String>,
        base_url: impl AsRef<str>,
        allowed_targets: impl IntoIterator<Item = String>,
        poll_timeout: Duration,
        request_timeout: Duration,
        session_ttl: Duration,
        route_tag: Option<String>,
    ) -> EmoResult<Self> {
        let token = clean_secret(token.into(), ENV_TOKEN)?;
        let user_id = clean_id(user_id.into(), ENV_USER_ID)?;
        let bot_id = bot_id
            .map(|value| clean_id(value, ENV_BOT_ID))
            .transpose()?;
        let base_url = parse_base_url(base_url.as_ref())?;
        let allowed_targets = validate_targets(allowed_targets)?;
        validate_duration(
            poll_timeout,
            MIN_POLL_TIMEOUT_MS,
            MAX_POLL_TIMEOUT_MS,
            ENV_POLL_TIMEOUT_MS,
        )?;
        validate_duration(
            request_timeout,
            MIN_REQUEST_TIMEOUT_MS,
            MAX_REQUEST_TIMEOUT_MS,
            ENV_REQUEST_TIMEOUT_MS,
        )?;
        validate_duration(
            session_ttl,
            MIN_SESSION_TTL_MS,
            MAX_SESSION_TTL_MS,
            ENV_SESSION_TTL_MS,
        )?;
        let route_tag = route_tag.map(clean_route_tag).transpose()?;
        Ok(Self {
            token: Arc::new(Mutex::new(Zeroizing::new(token))),
            identity: Arc::new(Mutex::new(Identity {
                user_id,
                bot_id,
                implicit_owner_target: false,
            })),
            base_url,
            allowed_targets: Arc::new(Mutex::new(allowed_targets)),
            poll_timeout,
            request_timeout,
            session_ttl,
            route_tag,
        })
    }

    pub fn from_env() -> EmoResult<Option<Self>> {
        let enabled = std::env::var(ENV_ENABLE).ok();
        let legacy_desktop_enabled = std::env::var("EMO_WECHAT_DESKTOP")
            .ok()
            .and_then(|value| emo_core::config::parse_config_bool(&value))
            == Some(true);
        if legacy_desktop_enabled
            && enabled
                .as_deref()
                .and_then(emo_core::config::parse_config_bool)
                != Some(true)
        {
            return Err(EmoError::Channel(
                "legacy EMO_WECHAT_DESKTOP is disabled; configure official iLink credentials instead".into(),
            ));
        }
        if enabled
            .as_deref()
            .and_then(emo_core::config::parse_config_bool)
            != Some(true)
        {
            return Ok(None);
        }
        let token = optional_env(ENV_TOKEN)?.map(Zeroizing::new);
        let user_id = optional_env(ENV_USER_ID)?;
        let bot_id = optional_env(ENV_BOT_ID)?;
        let base_url = optional_env(ENV_BASE_URL)?.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let targets = parse_targets(optional_env(ENV_ALLOWED_TARGETS)?.as_deref().unwrap_or(""))?;
        let poll_timeout = duration_env(ENV_POLL_TIMEOUT_MS, DEFAULT_POLL_TIMEOUT_MS)?;
        let request_timeout = duration_env(ENV_REQUEST_TIMEOUT_MS, DEFAULT_REQUEST_TIMEOUT_MS)?;
        let session_ttl = duration_env(ENV_SESSION_TTL_MS, DEFAULT_SESSION_TTL_MS)?;
        let route_tag = optional_env(ENV_ROUTE_TAG)?;
        match (token, user_id) {
            // Owner-supplied env credentials keep the original route.
            (Some(token), Some(user_id)) => Self::new(
                token.to_string(),
                user_id,
                bot_id,
                base_url,
                targets,
                poll_timeout,
                request_timeout,
                session_ttl,
                route_tag,
            )
            .map(Some),
            // No credentials: the channel waits for `emo wechat login`.
            (None, None) if bot_id.is_none() => Self::awaiting_login(
                base_url,
                targets,
                poll_timeout,
                request_timeout,
                session_ttl,
                route_tag,
            )
            .map(Some),
            (None, None) => Err(EmoError::Channel(format!(
                "{ENV_BOT_ID} requires {ENV_TOKEN} and {ENV_USER_ID}; omit all three to use `emo wechat login`"
            ))),
            _ => Err(EmoError::Channel(format!(
                "{ENV_TOKEN} and {ENV_USER_ID} must be set together; omit both to use `emo wechat login`"
            ))),
        }
    }

    /// Build a channel configuration with no credentials. The daemon loads it
    /// so an owner can complete the official QR login over local IPC; polling
    /// and sends stay unavailable until [`Self::install_session`] succeeds.
    pub fn awaiting_login(
        base_url: impl AsRef<str>,
        allowed_targets: impl IntoIterator<Item = String>,
        poll_timeout: Duration,
        request_timeout: Duration,
        session_ttl: Duration,
        route_tag: Option<String>,
    ) -> EmoResult<Self> {
        let config = Self::new(
            "pending",
            "pending",
            None,
            base_url,
            allowed_targets,
            poll_timeout,
            request_timeout,
            session_ttl,
            route_tag,
        )?;
        config.clear_session();
        Ok(config)
    }

    /// True when a non-empty token is installed.
    pub fn has_session(&self) -> bool {
        !self.token.lock().unwrap().is_empty()
    }

    /// Install a token confirmed by the official QR flow into the shared
    /// in-memory buffer. The previous buffer is zeroized first. When no
    /// explicit allowlist was configured, only the logged-in owner's own id
    /// becomes a target; visibility is never widened beyond that.
    pub fn install_session(
        &self,
        token: Zeroizing<String>,
        user_id: &str,
        bot_id: Option<&str>,
    ) -> EmoResult<()> {
        validate_secret(&token, ENV_TOKEN)?;
        let user_id = clean_id(user_id.to_owned(), ENV_USER_ID)?;
        let bot_id = bot_id
            .map(|value| clean_id(value.to_owned(), ENV_BOT_ID))
            .transpose()?;
        self.clear_session();
        {
            let mut buffer = self.token.lock().unwrap();
            buffer.zeroize();
            buffer.push_str(&token);
        }
        let mut identity = self.identity.lock().unwrap();
        let mut targets = self.allowed_targets.lock().unwrap();
        identity.implicit_owner_target = targets.is_empty();
        if identity.implicit_owner_target {
            targets.insert(user_id.clone());
        }
        identity.user_id = user_id;
        identity.bot_id = bot_id;
        Ok(())
    }

    /// Zeroize the token and forget the session identity, removing only an
    /// implicitly added owner target.
    pub fn clear_session(&self) {
        self.token.lock().unwrap().zeroize();
        let mut identity = self.identity.lock().unwrap();
        if identity.implicit_owner_target {
            self.allowed_targets
                .lock()
                .unwrap()
                .remove(&identity.user_id);
        }
        identity.user_id.zeroize();
        identity.bot_id = None;
        identity.implicit_owner_target = false;
    }

    pub fn token(&self) -> Zeroizing<String> {
        Zeroizing::new(self.token.lock().unwrap().as_str().to_owned())
    }
    pub(crate) fn token_handle(&self) -> Arc<Mutex<Zeroizing<String>>> {
        Arc::clone(&self.token)
    }
    pub fn user_id(&self) -> String {
        self.identity.lock().unwrap().user_id.clone()
    }
    pub fn bot_id(&self) -> Option<String> {
        self.identity.lock().unwrap().bot_id.clone()
    }
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }
    pub fn allowed_targets(&self) -> BTreeSet<String> {
        self.allowed_targets.lock().unwrap().clone()
    }
    pub fn allows_target(&self, target: &str) -> bool {
        self.allowed_targets.lock().unwrap().contains(target)
    }
    pub fn poll_timeout(&self) -> Duration {
        self.poll_timeout
    }
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }
    pub fn session_ttl(&self) -> Duration {
        self.session_ttl
    }
    pub fn route_tag(&self) -> Option<&str> {
        self.route_tag.as_deref()
    }
}

impl fmt::Debug for WeChatIlinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeChatIlinkConfig")
            .field("token", &"<redacted>")
            .field("has_session", &self.has_session())
            .field("user_id", &self.user_id())
            .field("bot_id", &self.bot_id())
            .field("base_url", &self.base_url)
            .field("allowed_targets", &self.allowed_targets())
            .field("poll_timeout", &self.poll_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("session_ttl", &self.session_ttl)
            .field("route_tag", &self.route_tag.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn validate_secret(value: &str, name: &str) -> EmoResult<()> {
    if value.is_empty() || value.len() > MAX_TOKEN_BYTES || value.chars().any(char::is_whitespace) {
        return Err(EmoError::Channel(format!(
            "{name} must be a bounded non-whitespace secret"
        )));
    }
    Ok(())
}

fn optional_env(name: &str) -> EmoResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(EmoError::Channel(format!("{name} must be valid UTF-8")))
        }
    }
}

fn clean_secret(value: String, name: &str) -> EmoResult<String> {
    validate_secret(&value, name)?;
    Ok(value)
}

fn clean_id(value: String, name: &str) -> EmoResult<String> {
    if value.is_empty()
        || value.len() > MAX_ID_BYTES
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(EmoError::Channel(format!(
            "{name} must be a bounded opaque id"
        )));
    }
    Ok(value)
}

fn clean_route_tag(value: String) -> EmoResult<String> {
    if value.is_empty()
        || value.len() > 128
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '/' || ch == '?')
    {
        return Err(EmoError::Channel(format!(
            "{ENV_ROUTE_TAG} must be a bounded route tag"
        )));
    }
    Ok(value)
}

fn parse_base_url(value: &str) -> EmoResult<Url> {
    let url = Url::parse(value.trim()).map_err(|_| {
        EmoError::Channel(format!(
            "{ENV_BASE_URL} must be the official HTTPS iLink host"
        ))
    })?;
    if url.scheme() != "https"
        || url.host_str() != Some("ilinkai.weixin.qq.com")
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(EmoError::Channel(format!(
            "{ENV_BASE_URL} must be the official HTTPS iLink host without credentials or query"
        )));
    }
    Ok(url)
}

fn validate_targets(values: impl IntoIterator<Item = String>) -> EmoResult<BTreeSet<String>> {
    let mut targets = BTreeSet::new();
    for target in values {
        let target = clean_id(target, ENV_ALLOWED_TARGETS)?;
        if target.len() > MAX_ID_BYTES {
            return Err(EmoError::Channel(format!(
                "{ENV_ALLOWED_TARGETS} contains an oversized target"
            )));
        }
        targets.insert(target);
    }
    if targets.len() > MAX_TARGETS {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_TARGETS} supports at most {MAX_TARGETS} targets"
        )));
    }
    Ok(targets)
}

fn parse_targets(value: &str) -> EmoResult<Vec<String>> {
    if value.trim().is_empty() {
        return Ok(Vec::new());
    }
    value
        .split(',')
        .map(|item| {
            let item = item.trim();
            if item.is_empty() {
                Err(EmoError::Channel(format!(
                    "{ENV_ALLOWED_TARGETS} contains an empty target"
                )))
            } else {
                Ok(item.to_owned())
            }
        })
        .collect()
}

fn duration_env(name: &str, default: u64) -> EmoResult<Duration> {
    let millis = match optional_env(name)? {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| EmoError::Channel(format!("{name} must be an unsigned integer")))?,
        None => default,
    };
    Ok(Duration::from_millis(millis))
}

fn validate_duration(value: Duration, min: u64, max: u64, name: &str) -> EmoResult<()> {
    let millis = value.as_millis();
    if millis < min as u128 || millis > max as u128 {
        return Err(EmoError::Channel(format!(
            "{name} must be between {min} and {max} milliseconds"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> WeChatIlinkConfig {
        WeChatIlinkConfig::new(
            "token",
            "user@id",
            None,
            DEFAULT_BASE_URL,
            ["user@id".to_owned()],
            Duration::from_secs(35),
            Duration::from_secs(45),
            Duration::from_secs(3600),
            None,
        )
        .unwrap()
    }

    #[test]
    fn rejects_unsafe_base_urls_and_secret_debug() {
        assert!(
            WeChatIlinkConfig::new(
                "token",
                "user",
                None,
                "http://ilinkai.weixin.qq.com",
                [],
                Duration::from_secs(35),
                Duration::from_secs(45),
                Duration::from_secs(3600),
                None
            )
            .is_err()
        );
        assert!(!format!("{:?}", config()).contains("\"token\": \"token\""));
    }

    #[test]
    fn rejects_empty_and_duplicate_target_entries() {
        assert!(validate_targets(["".to_owned()]).is_err());
        let targets = validate_targets(["a".to_owned(), "a".to_owned()]).unwrap();
        assert_eq!(targets.len(), 1);
    }
}
