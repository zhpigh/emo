use std::fmt;

use emo_core::EmoError;
use zeroize::Zeroizing;

pub const ENV_BOT_ID: &str = "EMO_WECOM_BOT_ID";
pub const ENV_BOT_SECRET: &str = "EMO_WECOM_BOT_SECRET";
pub const ENV_WS_URL: &str = "EMO_WECOM_WS_URL";

/// Official WeCom Intelligent Bot (企业微信智能机器人) long-connection endpoint.
pub const DEFAULT_WS_URL: &str = "wss://openws.work.weixin.qq.com";
/// Only this official host is accepted. Sending the bot secret to any other
/// host would be a credential leak, so overrides are not general-purpose.
pub(crate) const OFFICIAL_WS_HOST: &str = "openws.work.weixin.qq.com";

#[derive(Clone)]
pub struct WecomConfig {
    bot_id: String,
    bot_secret: Zeroizing<String>,
    ws_url: String,
}

impl WecomConfig {
    pub fn new(
        bot_id: impl Into<String>,
        bot_secret: impl Into<String>,
        ws_url: impl Into<String>,
    ) -> Self {
        Self {
            bot_id: bot_id.into(),
            bot_secret: Zeroizing::new(bot_secret.into()),
            ws_url: ws_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Build configuration from the environment. Performs no network I/O and
    /// never prints the secret. A partially configured channel is an error
    /// rather than a silent fallback.
    pub fn from_env() -> Result<Option<Self>, EmoError> {
        let bot_id = std::env::var(ENV_BOT_ID).ok();
        let bot_secret = std::env::var(ENV_BOT_SECRET).ok();
        match (bot_id, bot_secret) {
            (None, None) => Ok(None),
            (Some(bot_id), Some(bot_secret)) => {
                if bot_id.is_empty() || bot_secret.is_empty() {
                    return Err(EmoError::InvalidInput(
                        "WeCom bot id and secret must not be empty".into(),
                    ));
                }
                let ws_url =
                    std::env::var(ENV_WS_URL).unwrap_or_else(|_| DEFAULT_WS_URL.to_owned());
                let config = Self::new(bot_id, bot_secret, ws_url);
                config.validate()?;
                Ok(Some(config))
            }
            _ => Err(EmoError::InvalidInput(format!(
                "set both {ENV_BOT_ID} and {ENV_BOT_SECRET}"
            ))),
        }
    }

    pub fn bot_id(&self) -> &str {
        &self.bot_id
    }

    pub fn bot_secret(&self) -> &Zeroizing<String> {
        &self.bot_secret
    }

    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    pub fn validate(&self) -> Result<(), EmoError> {
        if self.bot_id.is_empty() || self.bot_secret.is_empty() {
            return Err(EmoError::InvalidInput("WeCom credentials are empty".into()));
        }
        validate_wss_url(&self.ws_url)?;
        Ok(())
    }
}

pub(crate) fn validate_wss_url(value: &str) -> Result<(), EmoError> {
    let url = url::Url::parse(value)
        .map_err(|_| EmoError::InvalidInput("WeCom WebSocket URL is not a URL".into()))?;
    let host = url.host_str().unwrap_or_default();
    let port_ok = url.port().is_none() || url.port() == Some(443);
    let path_ok = matches!(url.path(), "" | "/");
    if url.scheme() != "wss"
        || !host.eq_ignore_ascii_case(OFFICIAL_WS_HOST)
        || !port_ok
        || !path_ok
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(EmoError::InvalidInput(
            "WeCom WebSocket URL must be the official WSS endpoint without credentials, query, or fragment"
                .into(),
        ));
    }
    Ok(())
}

impl fmt::Debug for WecomConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WecomConfig")
            .field("bot_id", &self.bot_id)
            .field("bot_secret", &"<redacted>")
            .field("ws_url", &self.ws_url)
            .finish()
    }
}
