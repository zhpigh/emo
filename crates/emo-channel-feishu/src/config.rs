use std::fmt;

use emo_core::EmoError;
use zeroize::Zeroizing;

pub const ENV_APP_ID: &str = "EMO_FEISHU_APP_ID";
pub const ENV_APP_SECRET: &str = "EMO_FEISHU_APP_SECRET";
pub const ENV_DOMAIN: &str = "EMO_FEISHU_DOMAIN";
pub const ENV_BOT_OPEN_ID: &str = "EMO_FEISHU_BOT_OPEN_ID";

#[derive(Clone)]
pub struct FeishuConfig {
    app_id: String,
    app_secret: Zeroizing<String>,
    domain: String,
    bot_open_id: Option<String>,
}

impl FeishuConfig {
    pub fn new(
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
        domain: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            app_secret: Zeroizing::new(app_secret.into()),
            domain: domain.into().trim_end_matches('/').to_owned(),
            bot_open_id: None,
        }
    }

    pub fn from_env() -> Result<Option<Self>, EmoError> {
        let app_id = std::env::var(ENV_APP_ID).ok();
        let app_secret = std::env::var(ENV_APP_SECRET).ok();
        match (app_id, app_secret) {
            (None, None) => Ok(None),
            (Some(app_id), Some(app_secret)) => {
                if app_id.is_empty() || app_secret.is_empty() {
                    return Err(EmoError::InvalidInput(
                        "Feishu app id and secret must not be empty".into(),
                    ));
                }
                let domain = std::env::var(ENV_DOMAIN)
                    .unwrap_or_else(|_| feishu_ws::FEISHU_DOMAIN.to_owned());
                let mut config = Self::new(app_id, app_secret, domain);
                config.bot_open_id = std::env::var(ENV_BOT_OPEN_ID)
                    .ok()
                    .filter(|value| !value.is_empty());
                Ok(Some(config))
            }
            _ => Err(EmoError::InvalidInput(format!(
                "set both {ENV_APP_ID} and {ENV_APP_SECRET}"
            ))),
        }
    }

    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    pub fn app_secret(&self) -> &Zeroizing<String> {
        &self.app_secret
    }

    pub fn domain(&self) -> &str {
        &self.domain
    }

    pub fn bot_open_id(&self) -> Option<&str> {
        self.bot_open_id.as_deref()
    }

    pub fn with_bot_open_id(mut self, bot_open_id: impl Into<String>) -> Self {
        self.bot_open_id = Some(bot_open_id.into());
        self
    }

    pub fn websocket_config(&self) -> feishu_ws::Config {
        feishu_ws::Config::new(self.app_id.clone(), self.app_secret.to_string())
            .domain(self.domain.clone())
    }

    pub fn validate(&self) -> Result<(), EmoError> {
        if self.app_id.is_empty() || self.app_secret.is_empty() {
            return Err(EmoError::InvalidInput(
                "Feishu credentials are empty".into(),
            ));
        }
        let url = url::Url::parse(&self.domain)
            .map_err(|_| EmoError::InvalidInput("Feishu domain is not a URL".into()))?;
        if !matches!(url.scheme(), "https") || url.host_str().is_none() {
            return Err(EmoError::InvalidInput(
                "Feishu domain must be an absolute HTTPS URL".into(),
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for FeishuConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeishuConfig")
            .field("app_id", &self.app_id)
            .field("app_secret", &"<redacted>")
            .field("domain", &self.domain)
            .field("bot_open_id", &self.bot_open_id)
            .finish()
    }
}
