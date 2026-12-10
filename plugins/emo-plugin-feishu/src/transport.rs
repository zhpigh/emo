use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::FeishuConfig;

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";
const SEND_MESSAGE_PATH: &str = "/open-apis/im/v1/messages?receive_id_type=chat_id";
const BOT_INFO_PATH: &str = "/open-apis/bot/v3/info";

#[derive(Debug, thiserror::Error)]
pub enum RestError {
    #[error("feishu network error")]
    Network,
    #[error("feishu HTTP status {0}")]
    Http(u16),
    #[error("feishu API error {code}: {message}")]
    Api { code: i64, message: String },
    #[error("feishu response was malformed")]
    Malformed,
    #[error("feishu response exceeded size limit")]
    ResponseTooLarge,
    #[error("feishu invalid identifier: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    code: i64,
    #[serde(default)]
    msg: String,
    tenant_access_token: Option<String>,
    expire: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    code: i64,
    #[serde(default)]
    msg: String,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct MessageData {
    message_id: String,
}

#[derive(Debug, Deserialize)]
struct BotResponse {
    code: i64,
    #[serde(default)]
    msg: String,
    bot: Option<BotInfo>,
}

#[derive(Debug, Deserialize)]
struct BotInfo {
    open_id: Option<String>,
}

struct CachedToken {
    token: Zeroizing<String>,
    expires_at: u64,
}

pub struct FeishuRestClient {
    config: FeishuConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
    cached_bot_open_id: Mutex<Option<Option<String>>>,
}

impl FeishuRestClient {
    pub fn new(config: FeishuConfig) -> Result<Self, RestError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(concat!("emo-plugin-feishu/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| RestError::Network)?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
            cached_bot_open_id: Mutex::new(None),
        })
    }

    pub async fn clear_secrets(&self) {
        *self.token.lock().await = None;
    }

    async fn tenant_token(&self) -> Result<Zeroizing<String>, RestError> {
        let mut guard = self.token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + 60
        {
            return Ok(cached.token.clone());
        }

        let response = self
            .http
            .post(format!("{}{TOKEN_PATH}", self.config.domain_str()))
            .json(&json!({
                "app_id": self.config.app_id,
                "app_secret": self.config.app_secret.as_str(),
            }))
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        let body: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
        if !status.is_success() || body.code != 0 {
            return Err(RestError::Api {
                code: body.code,
                message: body.msg,
            });
        }
        let token = body
            .tenant_access_token
            .filter(|t| !t.is_empty())
            .ok_or(RestError::Malformed)?;
        let expires_at = now + body.expire.unwrap_or(7_200).max(120) as u64;
        let z = Zeroizing::new(token);
        *guard = Some(CachedToken {
            token: z.clone(),
            expires_at,
        });
        Ok(z)
    }

    pub async fn bot_open_id(&self) -> Option<String> {
        if let Some(ref configured) = self.config.bot_open_id {
            return Some(configured.clone());
        }
        let mut guard = self.cached_bot_open_id.lock().await;
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
        let fetched = self.fetch_bot_open_id().await.ok().flatten();
        *guard = Some(fetched.clone());
        fetched
    }

    async fn fetch_bot_open_id(&self) -> Result<Option<String>, RestError> {
        let token = self.tenant_token().await?;
        let response = self
            .http
            .get(format!("{}{BOT_INFO_PATH}", self.config.domain_str()))
            .bearer_auth(token.as_str())
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        let body: BotResponse = serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
        if !status.is_success() || body.code != 0 {
            return Err(RestError::Api {
                code: body.code,
                message: body.msg,
            });
        }
        Ok(body.bot.and_then(|b| b.open_id))
    }

    pub async fn send_text(
        &self,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), RestError> {
        if chat_id.is_empty() || chat_id.len() > 512 {
            return Err(RestError::InvalidInput("invalid chat_id".into()));
        }
        let token = self.tenant_token().await?;
        let content =
            serde_json::to_string(&json!({ "text": text })).map_err(|_| RestError::Malformed)?;

        let (url, payload) = if let Some(parent_id) = reply_to.filter(|id| !id.is_empty()) {
            validate_path_segment(parent_id)?;
            (
                format!(
                    "{}/open-apis/im/v1/messages/{parent_id}/reply",
                    self.config.domain_str()
                ),
                json!({
                    "msg_type": "text",
                    "content": content,
                }),
            )
        } else {
            (
                format!("{}{SEND_MESSAGE_PATH}", self.config.domain_str()),
                json!({
                    "receive_id": chat_id,
                    "msg_type": "text",
                    "content": content,
                }),
            )
        };

        let response = self
            .http
            .post(url)
            .bearer_auth(token.as_str())
            .json(&payload)
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let data: MessageData = parse_api(response).await?;
        Ok((data.message_id, now_unix_ms()))
    }
}

fn validate_path_segment(id: &str) -> Result<(), RestError> {
    if id.is_empty()
        || id.len() > 256
        || id.contains('/')
        || id.contains('\\')
        || id.contains('?')
        || id.contains('#')
        || id == "."
        || id == ".."
    {
        return Err(RestError::InvalidInput(
            "invalid reply_to message_id".into(),
        ));
    }
    Ok(())
}

async fn parse_api<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, RestError> {
    let status = response.status();
    let bytes = read_limited(response).await?;
    let body: ApiResponse<T> = serde_json::from_slice(&bytes).map_err(|_| {
        if !status.is_success() {
            RestError::Http(status.as_u16())
        } else {
            RestError::Malformed
        }
    })?;
    if !status.is_success() || body.code != 0 {
        return Err(RestError::Api {
            code: body.code,
            message: body.msg,
        });
    }
    body.data.ok_or(RestError::Malformed)
}

pub async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, RestError> {
    let mut stream = response.bytes_stream();
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| RestError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(RestError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn parse_json_payload(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok()
}
