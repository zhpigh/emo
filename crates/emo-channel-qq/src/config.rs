use std::fmt;

use emo_core::EmoError;
use zeroize::Zeroizing;

pub const ENV_APP_ID: &str = "EMO_QQ_APP_ID";
pub const ENV_CLIENT_SECRET: &str = "EMO_QQ_CLIENT_SECRET";
pub const ENV_API_BASE: &str = "EMO_QQ_API_BASE";
pub const ENV_TOKEN_URL: &str = "EMO_QQ_TOKEN_URL";

pub const DEFAULT_API_BASE: &str = "https://api.sgroup.qq.com";
pub const DEFAULT_TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";

/// Only `GROUP_AND_C2C_EVENT` is requested. The bot therefore receives
/// `C2C_MESSAGE_CREATE` and `GROUP_AT_MESSAGE_CREATE` and nothing else.
pub const INTENT_GROUP_AND_C2C: u64 = 1 << 25;

#[derive(Clone)]
pub struct QqConfig {
    app_id: String,
    client_secret: Zeroizing<String>,
    api_base: String,
    token_url: String,
}

impl QqConfig {
    pub fn new(
        app_id: impl Into<String>,
        client_secret: impl Into<String>,
        api_base: impl Into<String>,
        token_url: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
            api_base: api_base.into().trim_end_matches('/').to_owned(),
            token_url: token_url.into().trim_end_matches('/').to_owned(),
        }
    }

    pub fn from_env() -> Result<Option<Self>, EmoError> {
        let app_id = std::env::var(ENV_APP_ID).ok();
        let client_secret = std::env::var(ENV_CLIENT_SECRET).ok();
        match (app_id, client_secret) {
            (None, None) => Ok(None),
            (Some(app_id), Some(client_secret)) => {
                if app_id.is_empty() || client_secret.is_empty() {
                    return Err(EmoError::InvalidInput(
                        "QQ app id and client secret must not be empty".into(),
                    ));
                }
                let api_base =
                    std::env::var(ENV_API_BASE).unwrap_or_else(|_| DEFAULT_API_BASE.to_owned());
                let token_url =
                    std::env::var(ENV_TOKEN_URL).unwrap_or_else(|_| DEFAULT_TOKEN_URL.to_owned());
                let config = Self::new(app_id, client_secret, api_base, token_url);
                config.validate()?;
                Ok(Some(config))
            }
            _ => Err(EmoError::InvalidInput(format!(
                "set both {ENV_APP_ID} and {ENV_CLIENT_SECRET}"
            ))),
        }
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn client_secret(&self) -> &Zeroizing<String> {
        &self.client_secret
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn token_url(&self) -> &str {
        &self.token_url
    }

    pub fn intents(&self) -> u64 {
        INTENT_GROUP_AND_C2C
    }

    pub fn validate(&self) -> Result<(), EmoError> {
        if self.app_id.is_empty() || self.client_secret.is_empty() {
            return Err(EmoError::InvalidInput("QQ credentials are empty".into()));
        }
        validate_https_url(
            &self.api_base,
            "QQ API base",
            "api.sgroup.qq.com",
            &["", "/"],
        )?;
        validate_https_url(
            &self.token_url,
            "QQ token URL",
            "bots.qq.com",
            &["/app/getAppAccessToken"],
        )?;
        Ok(())
    }
}

pub(crate) fn validate_https_url(
    value: &str,
    label: &str,
    allowed_host: &str,
    allowed_paths: &[&str],
) -> Result<(), EmoError> {
    let url = url::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput(format!("{label} is not a URL")))?;
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(allowed_host))
        || !matches!(url.port(), None | Some(443))
        || !allowed_paths.contains(&url.path())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(EmoError::InvalidInput(format!(
            "{label} must be an absolute HTTPS URL without credentials, query, or fragment"
        )));
    }
    Ok(())
}

/// QQ attachment URLs are provider-signed and can carry query parameters.
/// Keep this policy separate from the strict API/token validators, but still
/// reject embedded credentials and non-network schemes.
pub(crate) fn validate_download_url(value: &str) -> Result<url::Url, EmoError> {
    let url = url::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput("QQ attachment URL is not a URL".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(EmoError::InvalidInput(
            "QQ attachment URL must be an absolute HTTP(S) URL without credentials".into(),
        ));
    }
    Ok(url)
}

impl fmt::Debug for QqConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QqConfig")
            .field("app_id", &self.app_id)
            .field("client_secret", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("token_url", &self.token_url)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_overrides_are_limited_to_official_hosts_and_paths() {
        assert!(
            QqConfig::new("app", "secret", DEFAULT_API_BASE, DEFAULT_TOKEN_URL)
                .validate()
                .is_ok()
        );
        for (api_base, token_url) in [
            ("https://attacker.example", DEFAULT_TOKEN_URL),
            (DEFAULT_API_BASE, "https://attacker.example/token"),
            ("https://api.sgroup.qq.com/path", DEFAULT_TOKEN_URL),
            (DEFAULT_API_BASE, "https://bots.qq.com/wrong"),
            ("https://user:password@api.sgroup.qq.com", DEFAULT_TOKEN_URL),
        ] {
            assert!(
                QqConfig::new("app", "secret", api_base, token_url)
                    .validate()
                    .is_err()
            );
        }
    }
}
