use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{EmoError, EmoResult, SecretBytes};
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use url::Url;

use crate::config::{QqConfig, validate_download_url};
use crate::token::{TokenClient, error_code, redacted_http_error};

pub const MAX_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// The official whole-file endpoint accepts direct binary uploads up to 5 MiB.
/// Larger files require URL upload or multipart upload; emo deliberately does
/// not introduce a public file relay.
pub const MAX_FILE_UPLOAD_BYTES: usize = 5 * 1024 * 1024;

const USER_AGENT: &str = concat!("emo-qq/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    User(String),
    Group(String),
}

/// QQ sends one-to-one and group messages to different endpoints. Require an
/// explicit prefix so a raw openid can never be routed to the wrong API.
pub fn parse_destination(conversation_id: &str) -> EmoResult<Destination> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("QQ conversation id must start with user: or group:".into())
    })?;
    if id.is_empty() || id.contains(':') {
        return Err(EmoError::InvalidInput(
            "QQ conversation id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => Ok(Destination::User(id.to_owned())),
        "group" => Ok(Destination::Group(id.to_owned())),
        _ => Err(EmoError::InvalidInput(
            "QQ conversation id must start with user: or group:".into(),
        )),
    }
}

#[async_trait]
pub trait QqTransport: Send + Sync {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String>;

    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String>;

    async fn download_file(&self, url: &str) -> EmoResult<Vec<u8>>;
}

fn endpoint(api_base: &str, destination: &Destination, suffix: &str) -> EmoResult<Url> {
    let mut url = Url::parse(api_base)
        .map_err(|_| EmoError::InvalidInput("QQ API base is not a URL".into()))?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| EmoError::InvalidInput("QQ API base cannot be a base URL".into()))?;
        segments.pop_if_empty();
        segments.push("v2");
        match destination {
            Destination::User(openid) => {
                segments.push("users");
                segments.push(openid);
            }
            Destination::Group(group_openid) => {
                segments.push("groups");
                segments.push(group_openid);
            }
        }
        segments.push(suffix);
    }
    Ok(url)
}

#[derive(Debug, Deserialize)]
struct SendResponse {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Deserialize)]
struct FileUploadResponse {
    #[serde(default)]
    file_info: String,
}

pub struct HttpTransport {
    config: QqConfig,
    http: reqwest::Client,
    token: TokenClient,
}

impl HttpTransport {
    pub fn new(config: QqConfig) -> EmoResult<Self> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(USER_AGENT)
            // API credentials, openids, and signed attachment URLs must not be
            // forwarded to an arbitrary redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build QQ HTTP client".into()))?;
        let token = TokenClient::new(config.clone())?;
        Ok(Self {
            config,
            http,
            token,
        })
    }

    async fn post_json<T: DeserializeOwned>(&self, url: Url, body: &Value) -> EmoResult<T> {
        let token = self.token.access_token().await?;
        let response = self
            .http
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("QQBot {}", token.as_str()),
            )
            .json(body)
            .send()
            .await
            .map_err(redacted_http_error)?;
        parse_json(response).await
    }

    async fn send_media(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String> {
        if bytes.len() > MAX_FILE_UPLOAD_BYTES {
            return Err(EmoError::Channel(format!(
                "QQ direct file upload is limited to {MAX_FILE_UPLOAD_BYTES} bytes"
            )));
        }
        let upload_url = endpoint(self.config.api_base(), &destination, "files")?;
        let upload: FileUploadResponse = self
            .post_json(
                upload_url,
                &json!({
                    "file_type": infer_file_type(file_name),
                    "file_name": file_name,
                    "file_data": BASE64.encode(bytes.as_bytes()),
                    "srv_send_msg": false,
                }),
            )
            .await?;
        if upload.file_info.is_empty() {
            return Err(EmoError::Channel("QQ file upload omitted file_info".into()));
        }

        let message_url = endpoint(self.config.api_base(), &destination, "messages")?;
        let mut message = json!({
            "msg_type": 7,
            "media": { "file_info": upload.file_info },
        });
        attach_reply(&mut message, reply_to, msg_seq);
        let sent: SendResponse = self.post_json(message_url, &message).await?;
        if sent.id.is_empty() {
            return Err(EmoError::Channel(
                "QQ media send omitted its message id".into(),
            ));
        }
        Ok(sent.id)
    }
}

fn attach_reply(body: &mut Value, reply_to: Option<&str>, msg_seq: u32) {
    if let Some(message_id) = reply_to.filter(|value| !value.is_empty()) {
        body["msg_id"] = json!(message_id);
        body["msg_seq"] = json!(msg_seq);
    }
}

fn infer_file_type(file_name: &str) -> u8 {
    match Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("png" | "jpg" | "jpeg") => 1,
        Some("mp4") => 2,
        Some("silk") => 3,
        _ => 4,
    }
}

async fn parse_json<T: DeserializeOwned>(response: reqwest::Response) -> EmoResult<T> {
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(EmoError::Channel(
            "QQ Bot API is rate limited (HTTP 429)".into(),
        ));
    }
    if !status.is_success() {
        return Err(EmoError::Channel(format!(
            "QQ Bot API returned HTTP status {}",
            status.as_u16()
        )));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|_| EmoError::Channel("QQ Bot response was malformed".into()))?;
    if let Some(code) = error_code(&value) {
        return Err(EmoError::Channel(format!(
            "QQ Bot API returned error code {code}"
        )));
    }
    serde_json::from_value(value)
        .map_err(|_| EmoError::Channel("QQ Bot response was malformed".into()))
}

#[async_trait]
impl QqTransport for HttpTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String> {
        if text.is_empty() {
            return Err(EmoError::InvalidInput("QQ text is empty".into()));
        }
        let url = endpoint(self.config.api_base(), &destination, "messages")?;
        let mut body = json!({ "msg_type": 0, "content": text });
        attach_reply(&mut body, reply_to, msg_seq);
        let sent: SendResponse = self.post_json(url, &body).await?;
        if sent.id.is_empty() {
            return Err(EmoError::Channel(
                "QQ text send omitted its message id".into(),
            ));
        }
        Ok(sent.id)
    }

    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String> {
        self.send_media(destination, file_name, bytes, reply_to, msg_seq)
            .await
    }

    async fn download_file(&self, url: &str) -> EmoResult<Vec<u8>> {
        let url = validate_download_url(url)?;
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(redacted_http_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(EmoError::Channel(
                "QQ attachment download is rate limited (HTTP 429)".into(),
            ));
        }
        if !status.is_success() {
            return Err(EmoError::Channel(format!(
                "QQ attachment download returned HTTP status {}",
                status.as_u16()
            )));
        }
        if let Some(length) = response.content_length()
            && length as usize > MAX_DOWNLOAD_BYTES
        {
            return Err(EmoError::Channel(format!(
                "QQ attachment exceeds {MAX_DOWNLOAD_BYTES} bytes"
            )));
        }
        let mut body = Vec::with_capacity(
            usize::try_from(response.content_length().unwrap_or(0))
                .unwrap_or(0)
                .min(MAX_DOWNLOAD_BYTES),
        );
        let mut stream = response.bytes_stream().take(MAX_DOWNLOAD_BYTES + 1);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(redacted_http_error)?;
            if body.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
                return Err(EmoError::Channel(format!(
                    "QQ attachment exceeds {MAX_DOWNLOAD_BYTES} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::validate_https_url;

    fn transport() -> HttpTransport {
        HttpTransport::new(QqConfig::new(
            "qq_app",
            "secret",
            "https://api.sgroup.qq.com",
            "https://bots.qq.com/app/getAppAccessToken",
        ))
        .unwrap()
    }

    #[test]
    fn endpoints_encode_openids_as_single_path_segments() {
        let user = endpoint(
            "https://api.sgroup.qq.com",
            &Destination::User("openid/with?unsafe".into()),
            "messages",
        )
        .unwrap();
        assert_eq!(
            user.as_str(),
            "https://api.sgroup.qq.com/v2/users/openid%2Fwith%3Funsafe/messages"
        );

        let group = endpoint(
            "https://api.sgroup.qq.com/",
            &Destination::Group("GROUP_OPENID".into()),
            "files",
        )
        .unwrap();
        assert_eq!(
            group.as_str(),
            "https://api.sgroup.qq.com/v2/groups/GROUP_OPENID/files"
        );
    }

    #[test]
    fn api_bases_reject_credentials_and_query() {
        assert!(
            validate_https_url(
                "https://api.sgroup.qq.com?clientSecret=secret",
                "QQ API base",
                "api.sgroup.qq.com",
                &["", "/"]
            )
            .is_err()
        );
        assert!(
            validate_https_url(
                "http://api.sgroup.qq.com",
                "QQ API base",
                "api.sgroup.qq.com",
                &["", "/"]
            )
            .is_err()
        );
        assert!(
            validate_download_url("https://user:password@example.com/file?signature=secret")
                .is_err()
        );
        assert!(validate_download_url("ftp://example.com/file").is_err());
    }

    #[test]
    fn file_types_are_inferred_without_trusting_the_name() {
        assert_eq!(infer_file_type("photo.JPG"), 1);
        assert_eq!(infer_file_type("clip.mp4"), 2);
        assert_eq!(infer_file_type("voice.silk"), 3);
        assert_eq!(infer_file_type("../../report.pdf"), 4);
        assert_eq!(infer_file_type("no-extension"), 4);
    }

    #[test]
    fn token_errors_do_not_expose_the_token_url() {
        let url = Url::parse("https://bots.qq.com/SECRET_PATH/app/getAppAccessToken").unwrap();
        let error = reqwest::Client::new()
            .post(url.clone())
            .header("x-test", "\n")
            .build()
            .unwrap_err()
            .with_url(url);
        assert!(error.to_string().contains("SECRET_PATH"));

        let message = redacted_http_error(error).to_string();
        assert!(!message.contains("SECRET_PATH"));
        assert!(!message.contains("bots.qq.com"));
    }

    #[test]
    fn builds_without_network_io() {
        let _ = transport();
    }
}
