use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult, SecretBytes};
use futures_util::StreamExt;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::{DingTalkConfig, validate_https_url};

pub const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
const USER_AGENT: &str = concat!("emo-dingtalk/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    User(String),
    Group(String),
}

/// DingTalk uses different APIs for one-to-one and group sends. Require an
/// explicit prefix so a raw id can never be routed to the wrong API.
pub fn parse_destination(conversation_id: &str) -> EmoResult<Destination> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("DingTalk conversation id must start with user: or group:".into())
    })?;
    if id.is_empty() || id.contains(':') {
        return Err(EmoError::InvalidInput(
            "DingTalk conversation id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => Ok(Destination::User(id.to_owned())),
        "group" => Ok(Destination::Group(id.to_owned())),
        _ => Err(EmoError::InvalidInput(
            "DingTalk conversation id must start with user: or group:".into(),
        )),
    }
}

#[async_trait]
pub trait DingTalkTransport: Send + Sync {
    async fn send_text(&self, destination: Destination, text: &str) -> EmoResult<String>;
    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> EmoResult<String>;
    async fn download_file(&self, download_code: &str) -> EmoResult<Vec<u8>>;
}

#[derive(Debug, thiserror::Error)]
enum DingTalkHttpError {
    #[error("DingTalk request failed: {0}")]
    Http(String),
    #[error("DingTalk API returned status {0}")]
    Status(reqwest::StatusCode),
    #[error("DingTalk API returned error code {0}")]
    Api(String),
    #[error("DingTalk response was malformed")]
    Malformed,
    #[error("DingTalk resource exceeds {0} bytes")]
    TooLarge(usize),
}

impl From<DingTalkHttpError> for EmoError {
    fn from(error: DingTalkHttpError) -> Self {
        EmoError::Channel(error.to_string())
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "expireIn", default = "default_expire")]
    expire_in: u64,
}

fn default_expire() -> u64 {
    7_200
}

#[derive(Debug, Deserialize)]
struct LegacyTokenResponse {
    #[serde(rename = "access_token")]
    access_token: Option<String>,
    #[serde(default)]
    errcode: i64,
}

#[derive(Debug, Deserialize)]
struct MediaUploadResponse {
    #[serde(rename = "media_id")]
    media_id: Option<String>,
    #[serde(default)]
    errcode: i64,
}

#[derive(Debug, Deserialize)]
struct DownloadResponse {
    #[serde(rename = "downloadUrl")]
    download_url: String,
}

struct CachedToken {
    token: Zeroizing<String>,
    expires_at: u64,
}

pub struct HttpTransport {
    config: DingTalkConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
    legacy_token: Mutex<Option<CachedToken>>,
}

impl HttpTransport {
    pub fn new(config: DingTalkConfig) -> Result<Self, EmoError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(USER_AGENT)
            // API credentials and signed download URLs must not be forwarded to
            // an arbitrary redirect target supplied by a remote response.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build DingTalk HTTP client".into()))?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
            legacy_token: Mutex::new(None),
        })
    }

    async fn access_token(&self) -> Result<Zeroizing<String>, DingTalkHttpError> {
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
                "{}/v1.0/oauth2/accessToken",
                self.config.api_base()
            ))
            .json(&json!({
                "appKey": self.config.client_id(),
                "appSecret": self.config.client_secret().as_str(),
            }))
            .send()
            .await
            .map_err(|error| DingTalkHttpError::Http(error.to_string()))?;
        let body: TokenResponse = parse_json(response).await?;
        if body.access_token.is_empty() {
            return Err(DingTalkHttpError::Malformed);
        }
        let expires_at = now + body.expire_in.max(120);
        *guard = Some(CachedToken {
            token: Zeroizing::new(body.access_token.clone()),
            expires_at,
        });
        Ok(Zeroizing::new(body.access_token))
    }

    async fn legacy_access_token(&self) -> Result<Zeroizing<String>, DingTalkHttpError> {
        let mut guard = self.legacy_token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + 60
        {
            return Ok(Zeroizing::new(cached.token.to_string()));
        }
        let mut url = url::Url::parse("https://oapi.dingtalk.com/gettoken")
            .map_err(|_| DingTalkHttpError::Malformed)?;
        url.query_pairs_mut()
            .append_pair("appkey", self.config.client_id())
            .append_pair("appsecret", self.config.client_secret().as_str());
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|error| DingTalkHttpError::Http(error.to_string()))?;
        let body: LegacyTokenResponse = parse_json(response).await?;
        if body.errcode != 0 {
            return Err(DingTalkHttpError::Api(body.errcode.to_string()));
        }
        let token = body.access_token.ok_or(DingTalkHttpError::Malformed)?;
        if token.is_empty() {
            return Err(DingTalkHttpError::Malformed);
        }
        *guard = Some(CachedToken {
            token: Zeroizing::new(token.clone()),
            expires_at: now + 6_600,
        });
        Ok(Zeroizing::new(token))
    }

    async fn post_authenticated(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<Value, DingTalkHttpError> {
        let token = self.access_token().await?;
        let response = self
            .http
            .post(format!("{}{path}", self.config.api_base()))
            .header("x-acs-dingtalk-access-token", token.as_str())
            .json(body)
            .send()
            .await
            .map_err(|error| DingTalkHttpError::Http(error.to_string()))?;
        parse_json(response).await
    }

    async fn send_template(
        &self,
        destination: Destination,
        msg_key: &str,
        msg_param: Value,
    ) -> Result<String, DingTalkHttpError> {
        let msg_param =
            serde_json::to_string(&msg_param).map_err(|_| DingTalkHttpError::Malformed)?;
        let robot_code = self.config.robot_code();
        let (path, body) = match destination {
            Destination::User(user_id) => (
                "/v1.0/robot/oToMessages/batchSend",
                json!({
                    "robotCode": robot_code,
                    "userIds": [user_id],
                    "msgKey": msg_key,
                    "msgParam": msg_param,
                }),
            ),
            Destination::Group(conversation_id) => (
                "/v1.0/robot/groupMessages/send",
                json!({
                    "robotCode": robot_code,
                    "openConversationId": conversation_id,
                    "msgKey": msg_key,
                    "msgParam": msg_param,
                }),
            ),
        };
        let response = self.post_authenticated(path, &body).await?;
        if let Some(reference) = response
            .get("processQueryKey")
            .or_else(|| response.get("taskId"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            Ok(reference.to_owned())
        } else {
            Ok(format!("dingtalk-sent-{}", now_unix_ms()))
        }
    }

    async fn upload_media(
        &self,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> Result<String, DingTalkHttpError> {
        let token = self.legacy_access_token().await?;
        let mut url = url::Url::parse("https://oapi.dingtalk.com/media/upload")
            .map_err(|_| DingTalkHttpError::Malformed)?;
        url.query_pairs_mut()
            .append_pair("access_token", token.as_str())
            .append_pair("type", "file");
        let part = Part::bytes(bytes.as_bytes().to_vec())
            .file_name(file_name.to_owned())
            .mime_str("application/octet-stream")
            .map_err(|_| DingTalkHttpError::Malformed)?;
        let response = self
            .http
            .post(url)
            .multipart(Form::new().part("media", part))
            .send()
            .await
            .map_err(|error| DingTalkHttpError::Http(error.to_string()))?;
        let body: MediaUploadResponse = parse_json(response).await?;
        if body.errcode != 0 {
            return Err(DingTalkHttpError::Api(body.errcode.to_string()));
        }
        body.media_id
            .filter(|value| !value.is_empty())
            .ok_or(DingTalkHttpError::Malformed)
    }
}

async fn parse_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, DingTalkHttpError> {
    let status = response.status();
    if !status.is_success() {
        return Err(DingTalkHttpError::Status(status));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|_| DingTalkHttpError::Malformed)?;
    if let Some(code) = value.get("code") {
        let code = code
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| code.to_string());
        if code != "0" && code != "200" {
            return Err(DingTalkHttpError::Api(code));
        }
    }
    serde_json::from_value(value).map_err(|_| DingTalkHttpError::Malformed)
}

#[async_trait]
impl DingTalkTransport for HttpTransport {
    async fn send_text(&self, destination: Destination, text: &str) -> EmoResult<String> {
        self.send_template(destination, "sampleText", json!({ "content": text }))
            .await
            .map_err(Into::into)
    }

    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> EmoResult<String> {
        let media_id = self
            .upload_media(file_name, bytes)
            .await
            .map_err(EmoError::from)?;
        let file_type = Path::new(file_name)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("file")
            .to_ascii_lowercase();
        self.send_template(
            destination,
            "sampleFile",
            json!({
                "mediaId": media_id,
                "fileName": file_name,
                "fileType": file_type,
            }),
        )
        .await
        .map_err(Into::into)
    }

    async fn download_file(&self, download_code: &str) -> EmoResult<Vec<u8>> {
        if download_code.is_empty() {
            return Err(EmoError::InvalidInput(
                "DingTalk download code is empty".into(),
            ));
        }
        let response = self
            .post_authenticated(
                "/v1.0/robot/messageFiles/download",
                &json!({
                    "downloadCode": download_code,
                    "robotCode": self.config.robot_code(),
                }),
            )
            .await
            .map_err(EmoError::from)?;
        let data: DownloadResponse = serde_json::from_value(response)
            .map_err(|_| EmoError::Channel("DingTalk response was malformed".into()))?;
        validate_https_url(&data.download_url, "DingTalk download URL")?;
        let response = self
            .http
            .get(&data.download_url)
            .send()
            .await
            .map_err(|error| {
                EmoError::Channel(DingTalkHttpError::Http(error.to_string()).to_string())
            })?;
        if !response.status().is_success() {
            return Err(EmoError::Channel(
                DingTalkHttpError::Status(response.status()).to_string(),
            ));
        }
        if let Some(length) = response.content_length()
            && length as usize > MAX_DOWNLOAD_BYTES
        {
            return Err(EmoError::Channel(
                DingTalkHttpError::TooLarge(MAX_DOWNLOAD_BYTES).to_string(),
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
                EmoError::Channel(DingTalkHttpError::Http(error.to_string()).to_string())
            })?;
            if body.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
                return Err(EmoError::Channel(
                    DingTalkHttpError::TooLarge(MAX_DOWNLOAD_BYTES).to_string(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
