use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_core::{EmoError, EmoResult};
use serde::Deserialize;
use serde::de::Error as _;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::QqConfig;

const USER_AGENT: &str = concat!("emo-qq/", env!("CARGO_PKG_VERSION"));
const TOKEN_REFRESH_MARGIN_SECONDS: u64 = 60;
const DEFAULT_EXPIRES_IN: u64 = 7_200;

// Deliberately no `Debug`: the struct holds a live access token.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(
        default = "default_expires_in",
        deserialize_with = "deserialize_expires_in"
    )]
    expires_in: u64,
}

fn default_expires_in() -> u64 {
    DEFAULT_EXPIRES_IN
}

fn deserialize_expires_in<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| D::Error::custom("expires_in is not a positive integer")),
        Value::String(text) => text
            .parse::<u64>()
            .map_err(|_| D::Error::custom("expires_in is not an integer")),
        _ => Err(D::Error::custom("expires_in has an unsupported type")),
    }
}

struct CachedToken {
    token: Zeroizing<String>,
    expires_at: u64,
}

/// Access-token cache shared in shape by the OpenAPI transport and the gateway
/// connector. Construction performs no network I/O; the first request fetches
/// a token.
pub(crate) struct TokenClient {
    config: QqConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
}

impl TokenClient {
    pub(crate) fn new(config: QqConfig) -> EmoResult<Self> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(USER_AGENT)
            // Never forward the app secret or token to an arbitrary redirect.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build QQ HTTP client".into()))?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
        })
    }

    pub(crate) async fn access_token(&self) -> EmoResult<Zeroizing<String>> {
        let mut guard = self.token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + TOKEN_REFRESH_MARGIN_SECONDS
        {
            return Ok(Zeroizing::new(cached.token.to_string()));
        }

        let response = self
            .http
            .post(self.config.token_url())
            .json(&json!({
                "appId": self.config.app_id(),
                "clientSecret": self.config.client_secret().as_str(),
            }))
            .send()
            .await
            .map_err(redacted_http_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(EmoError::Channel(
                "QQ token endpoint is rate limited (HTTP 429)".into(),
            ));
        }
        if !status.is_success() {
            return Err(EmoError::Channel(format!(
                "QQ token endpoint returned HTTP status {}",
                status.as_u16()
            )));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| EmoError::Channel("QQ token response was malformed".into()))?;
        if let Some(code) = error_code(&value) {
            return Err(EmoError::Channel(format!(
                "QQ token endpoint returned error code {code}"
            )));
        }
        let token: TokenResponse = serde_json::from_value(value)
            .map_err(|_| EmoError::Channel("QQ token response was malformed".into()))?;
        if token.access_token.is_empty() {
            return Err(EmoError::Channel(
                "QQ token endpoint returned an empty token".into(),
            ));
        }

        let expires_in = token.expires_in.max(TOKEN_REFRESH_MARGIN_SECONDS * 2);
        *guard = Some(CachedToken {
            token: Zeroizing::new(token.access_token.clone()),
            expires_at: now + expires_in,
        });
        Ok(Zeroizing::new(token.access_token))
    }
}

/// reqwest's Display appends the request URL. The token URL is fixed, but
/// other transports share this rule so credentials and signed queries cannot
/// appear in logs or IPC errors.
pub(crate) fn redacted_http_error(error: reqwest::Error) -> EmoError {
    EmoError::Channel(format!("QQ request failed: {}", error.without_url()))
}

pub(crate) fn error_code(value: &Value) -> Option<String> {
    for key in ["code", "err_code"] {
        let Some(code) = value.get(key) else {
            continue;
        };
        let code = code
            .as_i64()
            .map(|number| number.to_string())
            .or_else(|| code.as_str().map(str::to_owned));
        if let Some(code) = code
            && !code.is_empty()
            && code != "0"
        {
            return Some(code);
        }
    }
    None
}

pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
