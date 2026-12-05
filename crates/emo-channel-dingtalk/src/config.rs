use std::fmt;

use emo_core::EmoError;
use zeroize::Zeroizing;

pub const ENV_CLIENT_ID: &str = "EMO_DINGTALK_CLIENT_ID";
pub const ENV_CLIENT_SECRET: &str = "EMO_DINGTALK_CLIENT_SECRET";
pub const ENV_ROBOT_CODE: &str = "EMO_DINGTALK_ROBOT_CODE";
pub const ENV_API_BASE: &str = "EMO_DINGTALK_API_BASE";
pub const DEFAULT_API_BASE: &str = "https://api.dingtalk.com";

#[derive(Clone)]
pub struct DingTalkConfig {
    client_id: String,
    client_secret: Zeroizing<String>,
    robot_code: Option<String>,
    api_base: String,
}

impl DingTalkConfig {
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        api_base: impl Into<String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
            robot_code: None,
            api_base: api_base.into().trim_end_matches('/').to_owned(),
        }
    }

    pub fn from_env() -> Result<Option<Self>, EmoError> {
        let client_id = std::env::var(ENV_CLIENT_ID).ok();
        let client_secret = std::env::var(ENV_CLIENT_SECRET).ok();
        match (client_id, client_secret) {
            (None, None) => Ok(None),
            (Some(client_id), Some(client_secret)) => {
                if client_id.is_empty() || client_secret.is_empty() {
                    return Err(EmoError::InvalidInput(
                        "DingTalk client id and secret must not be empty".into(),
                    ));
                }
                let api_base =
                    std::env::var(ENV_API_BASE).unwrap_or_else(|_| DEFAULT_API_BASE.to_owned());
                let robot_code = std::env::var(ENV_ROBOT_CODE)
                    .ok()
                    .filter(|value| !value.is_empty());
                let mut config = Self::new(client_id, client_secret, api_base);
                config.robot_code = robot_code;
                config.validate()?;
                Ok(Some(config))
            }
            _ => Err(EmoError::InvalidInput(format!(
                "set both {ENV_CLIENT_ID} and {ENV_CLIENT_SECRET}"
            ))),
        }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn client_secret(&self) -> &Zeroizing<String> {
        &self.client_secret
    }

    /// Robot code defaults to the client id when an app has one robot.
    pub fn robot_code(&self) -> &str {
        self.robot_code.as_deref().unwrap_or(&self.client_id)
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn with_robot_code(mut self, robot_code: impl Into<String>) -> Self {
        self.robot_code = Some(robot_code.into());
        self
    }

    pub fn validate(&self) -> Result<(), EmoError> {
        if self.client_id.is_empty() || self.client_secret.is_empty() {
            return Err(EmoError::InvalidInput(
                "DingTalk credentials are empty".into(),
            ));
        }
        if self.robot_code.as_ref().is_some_and(String::is_empty) {
            return Err(EmoError::InvalidInput(
                "DingTalk robot code must not be empty".into(),
            ));
        }
        validate_https_url(&self.api_base, "DingTalk API base")?;
        Ok(())
    }
}

pub(crate) fn validate_https_url(value: &str, label: &str) -> Result<(), EmoError> {
    let url = url::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput(format!("{label} is not a URL")))?;
    let host_ok = url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("api.dingtalk.com"));
    if url.scheme() != "https"
        || !host_ok
        || !matches!(url.port(), None | Some(443))
        || !matches!(url.path(), "" | "/")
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

/// DingTalk can issue HTTP(S) download URLs with signed query parameters. Keep
/// this policy separate from the strict API-base validator, but still reject
/// embedded credentials and non-network schemes.
pub(crate) fn validate_signed_download_url(value: &str) -> Result<(), EmoError> {
    let url = url::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput("DingTalk download URL is not a URL".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(EmoError::InvalidInput(
            "DingTalk download URL must be an absolute HTTP(S) URL without credentials".into(),
        ));
    }
    Ok(())
}

impl fmt::Debug for DingTalkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DingTalkConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("robot_code", &self.robot_code)
            .field("api_base", &self.api_base)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_base_overrides_are_limited_to_the_official_host() {
        assert!(
            DingTalkConfig::new("client", "secret", DEFAULT_API_BASE)
                .validate()
                .is_ok()
        );
        for api_base in [
            "https://attacker.example",
            "https://api.dingtalk.com.attacker.example",
            "https://api.dingtalk.com/path",
            "https://user:password@api.dingtalk.com",
            "http://api.dingtalk.com",
        ] {
            assert!(
                DingTalkConfig::new("client", "secret", api_base)
                    .validate()
                    .is_err()
            );
        }
    }
}
