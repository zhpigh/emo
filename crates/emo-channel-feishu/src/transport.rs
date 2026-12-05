use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult, SecretBytes};
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::FeishuConfig;

pub const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

#[async_trait]
pub trait FeishuTransport: Send + Sync {
    async fn send_text(&self, chat_id: &str, text: &str) -> EmoResult<String>;
    async fn send_file(
        &self,
        chat_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> EmoResult<String>;
    async fn download_resource(
        &self,
        message_id: &str,
        file_key: &str,
        resource_type: &str,
    ) -> EmoResult<Vec<u8>>;
    async fn bot_open_id(&self) -> EmoResult<Option<String>>;
}

#[derive(Debug, thiserror::Error)]
pub enum FeishuHttpError {
    #[error("Feishu request failed: {0}")]
    Http(String),
    #[error("Feishu API error {code}: {message}")]
    Api { code: i64, message: String },
    #[error("Feishu response was malformed")]
    Malformed,
    #[error("Feishu resource exceeds {0} bytes")]
    TooLarge(usize),
}

impl From<FeishuHttpError> for EmoError {
    fn from(error: FeishuHttpError) -> Self {
        EmoError::Channel(error.to_string())
    }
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
struct FileData {
    file_key: String,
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

pub struct HttpTransport {
    config: FeishuConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
}

impl HttpTransport {
    pub fn new(config: FeishuConfig) -> Result<Self, EmoError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo/", env!("CARGO_PKG_VERSION")))
            // Do not forward app credentials to a redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build Feishu HTTP client".into()))?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
        })
    }

    async fn tenant_token(&self) -> Result<Zeroizing<String>, FeishuHttpError> {
        let mut guard = self.token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + 60
        {
            return Ok(Zeroizing::new(cached.token.to_string()));
        }
        let response = self
            .http
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                self.config.domain()
            ))
            .json(&json!({
                "app_id": self.config.app_id(),
                "app_secret": self.config.app_secret().as_str(),
            }))
            .send()
            .await
            .map_err(|error| FeishuHttpError::Http(error.to_string()))?;
        let status = response.status();
        let body: TokenResponse = response
            .json()
            .await
            .map_err(|_| FeishuHttpError::Malformed)?;
        if !status.is_success() || body.code != 0 {
            return Err(FeishuHttpError::Api {
                code: body.code,
                message: body.msg,
            });
        }
        let token = body.tenant_access_token.ok_or(FeishuHttpError::Malformed)?;
        let expires_at = now + body.expire.unwrap_or(7_200).max(120) as u64;
        *guard = Some(CachedToken {
            token: Zeroizing::new(token.clone()),
            expires_at,
        });
        Ok(Zeroizing::new(token))
    }

    async fn post_json<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<T, FeishuHttpError> {
        let token = self.tenant_token().await?;
        let response = self
            .http
            .post(format!("{}{path}", self.config.domain()))
            .bearer_auth(token.as_str())
            .json(body)
            .send()
            .await
            .map_err(|error| FeishuHttpError::Http(error.to_string()))?;
        parse_api(response).await
    }

    async fn upload_file(
        &self,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> Result<String, FeishuHttpError> {
        let token = self.tenant_token().await?;
        let payload = bytes.as_bytes().to_vec();
        let part = Part::bytes(payload)
            .file_name(file_name.to_owned())
            .mime_str("application/octet-stream")
            .map_err(|_| FeishuHttpError::Malformed)?;
        let form = Form::new()
            .text("file_type", "stream")
            .text("file_name", file_name.to_owned())
            .part("file", part);
        let response = self
            .http
            .post(format!("{}/open-apis/im/v1/files", self.config.domain()))
            .bearer_auth(token.as_str())
            .multipart(form)
            .send()
            .await
            .map_err(|error| FeishuHttpError::Http(error.to_string()))?;
        let data: FileData = parse_api(response).await?;
        Ok(data.file_key)
    }

    async fn send_message(
        &self,
        chat_id: &str,
        message_type: &str,
        content: Value,
    ) -> Result<String, FeishuHttpError> {
        let content = serde_json::to_string(&content).map_err(|_| FeishuHttpError::Malformed)?;
        let data: MessageData = self
            .post_json(
                "/open-apis/im/v1/messages?receive_id_type=chat_id",
                &json!({
                    "receive_id": chat_id,
                    "msg_type": message_type,
                    "content": content,
                }),
            )
            .await?;
        Ok(data.message_id)
    }
}

async fn parse_api<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, FeishuHttpError> {
    let status = response.status();
    let body: ApiResponse<T> = response
        .json()
        .await
        .map_err(|_| FeishuHttpError::Malformed)?;
    if !status.is_success() || body.code != 0 {
        return Err(FeishuHttpError::Api {
            code: body.code,
            message: body.msg,
        });
    }
    body.data.ok_or(FeishuHttpError::Malformed)
}

#[async_trait]
impl FeishuTransport for HttpTransport {
    async fn send_text(&self, chat_id: &str, text: &str) -> EmoResult<String> {
        self.send_message(chat_id, "text", json!({ "text": text }))
            .await
            .map_err(Into::into)
    }

    async fn send_file(
        &self,
        chat_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> EmoResult<String> {
        let file_key = self
            .upload_file(file_name, bytes)
            .await
            .map_err(EmoError::from)?;
        self.send_message(chat_id, "file", json!({ "file_key": file_key }))
            .await
            .map_err(Into::into)
    }

    async fn download_resource(
        &self,
        message_id: &str,
        file_key: &str,
        resource_type: &str,
    ) -> EmoResult<Vec<u8>> {
        let token = self.tenant_token().await.map_err(EmoError::from)?;
        let mut url = url::Url::parse(self.config.domain())
            .map_err(|_| EmoError::Channel("invalid Feishu domain".into()))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| EmoError::Channel("Feishu domain cannot carry a path".into()))?;
            segments.pop_if_empty().extend([
                "open-apis",
                "im",
                "v1",
                "messages",
                message_id,
                "resources",
                file_key,
            ]);
        }
        url.query_pairs_mut().append_pair("type", resource_type);
        let response = self
            .http
            .get(url)
            .bearer_auth(token.as_str())
            .send()
            .await
            .map_err(|error| {
                EmoError::Channel(FeishuHttpError::Http(error.to_string()).to_string())
            })?;
        if !response.status().is_success() {
            return Err(EmoError::Channel(format!(
                "Feishu resource download failed with status {}",
                response.status().as_u16()
            )));
        }
        if let Some(length) = response.content_length()
            && length as usize > MAX_DOWNLOAD_BYTES
        {
            return Err(EmoError::Channel(
                FeishuHttpError::TooLarge(MAX_DOWNLOAD_BYTES).to_string(),
            ));
        }
        let mut body = Vec::with_capacity(
            usize::try_from(response.content_length().unwrap_or(0))
                .unwrap_or(0)
                .min(MAX_DOWNLOAD_BYTES),
        );
        let mut stream = response.bytes_stream().take(MAX_DOWNLOAD_BYTES + 1);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                EmoError::Channel(FeishuHttpError::Http(error.to_string()).to_string())
            })?;
            if body.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
                return Err(EmoError::Channel(
                    FeishuHttpError::TooLarge(MAX_DOWNLOAD_BYTES).to_string(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn bot_open_id(&self) -> EmoResult<Option<String>> {
        let token = self.tenant_token().await.map_err(EmoError::from)?;
        let response = self
            .http
            .get(format!("{}/open-apis/bot/v3/info", self.config.domain()))
            .bearer_auth(token.as_str())
            .send()
            .await
            .map_err(|error| {
                EmoError::Channel(FeishuHttpError::Http(error.to_string()).to_string())
            })?;
        let status = response.status();
        let body: BotResponse = response
            .json()
            .await
            .map_err(|_| EmoError::Channel(FeishuHttpError::Malformed.to_string()))?;
        if !status.is_success() || body.code != 0 {
            return Err(EmoError::Channel(
                FeishuHttpError::Api {
                    code: body.code,
                    message: body.msg,
                }
                .to_string(),
            ));
        }
        Ok(body.bot.and_then(|bot| bot.open_id))
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
