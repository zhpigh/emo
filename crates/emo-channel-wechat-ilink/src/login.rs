//! Official iLink QR login transport.
//!
//! Mirrors Tencent `openclaw-weixin` `src/auth/login-qr.ts` and the request
//! helpers in `src/api/api.ts`:
//!
//! - `POST {base}/ilink/bot/get_bot_qrcode?bot_type=3` with the bot JSON
//!   headers (no `Authorization`) and body `{"local_token_list": []}`. emo
//!   persists no tokens, so the local token list is always empty, and the
//!   optional `bot_spam_*` fields (other-owner bind, verify_pin dev switch) are
//!   omitted exactly like the official self-bind default.
//! - `GET {base}/ilink/bot/get_qrcode_status?qrcode=..[&verify_code=..]` with
//!   only `iLink-App-Id`, `iLink-App-ClientVersion` and optional `SKRouteTag`.
//!
//! The base URL is fixed to the official host. Responses are size-bounded, and
//! no response field is logged; the bot token never leaves zeroizing storage.

use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rand::Rng;
use serde::{Deserialize, Serialize};
use url::Url;
use zeroize::Zeroizing;

use crate::config::DEFAULT_BASE_URL;
use crate::transport::{TransportError, client_version_decimal};

pub const GET_BOT_QRCODE_PATH: &str = "/ilink/bot/get_bot_qrcode";
pub const GET_QRCODE_STATUS_PATH: &str = "/ilink/bot/get_qrcode_status";
/// Official default `bot_type` for this channel build.
pub const DEFAULT_BOT_TYPE: &str = "3";
/// Official client-side timeout for one `get_qrcode_status` long poll.
pub const QR_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(35);
pub const MAX_LOGIN_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_QR_FIELD_BYTES: usize = 4096;
pub const MAX_VERIFY_CODE_BYTES: usize = 16;

#[derive(Debug, Clone, Serialize)]
pub struct QrCodeRequest {
    pub local_token_list: Vec<String>,
}

#[derive(Clone, Deserialize)]
pub struct QrCodeResponse {
    pub qrcode: Option<String>,
    pub qrcode_img_content: Option<String>,
}

impl std::fmt::Debug for QrCodeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QrCodeResponse(<redacted>)")
    }
}

#[derive(Default, Deserialize)]
pub struct QrStatusResponse {
    pub status: Option<String>,
    pub bot_token: Option<Zeroizing<String>>,
    pub ilink_bot_id: Option<String>,
    pub baseurl: Option<String>,
    pub ilink_user_id: Option<String>,
    pub redirect_host: Option<String>,
}

impl std::fmt::Debug for QrStatusResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrStatusResponse")
            .field("status", &self.status)
            .field("has_bot_token", &self.bot_token.is_some())
            .finish_non_exhaustive()
    }
}

/// Official status values, including the misspelled `scaned` forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrStatus {
    Wait,
    Scanned,
    ScannedButRedirect,
    NeedVerifyCode,
    VerifyCodeBlocked,
    Expired,
    BindedRedirect,
    Confirmed,
    Unknown,
}

impl QrStatus {
    pub fn parse(value: &str) -> Self {
        // Official rule: any status containing `need_verifycode` asks for the
        // phone PIN, including `confirmed_but_need_verifycode`.
        if value.contains("need_verifycode") {
            return Self::NeedVerifyCode;
        }
        match value {
            "wait" => Self::Wait,
            "scaned" => Self::Scanned,
            "scaned_but_redirect" => Self::ScannedButRedirect,
            "verify_code_blocked" => Self::VerifyCodeBlocked,
            "expired" => Self::Expired,
            "binded_redirect" => Self::BindedRedirect,
            "confirmed" => Self::Confirmed,
            _ => Self::Unknown,
        }
    }
}

#[async_trait]
pub trait LoginTransport: Send + Sync {
    async fn get_bot_qrcode(&self, bot_type: &str) -> Result<QrCodeResponse, TransportError>;
    async fn get_qrcode_status(
        &self,
        qrcode: &str,
        verify_code: Option<&str>,
    ) -> Result<QrStatusResponse, TransportError>;
}

pub struct HttpLoginTransport {
    client: reqwest::Client,
    base_url: Url,
    route_tag: Option<String>,
}

impl HttpLoginTransport {
    pub fn new(route_tag: Option<String>) -> Result<Self, emo_core::EmoError> {
        // The QR handle travels in the query string, the phone PIN travels in
        // the same query string, and the response carries the bot token. The
        // shared hardening keeps ambient proxy configuration from rerouting
        // any of it and stops a transport retry from replaying a login step.
        let client = crate::transport::harden_client(
            reqwest::Client::builder().timeout(QR_LONG_POLL_TIMEOUT + Duration::from_secs(5)),
        )
        .build()
        .map_err(|_| {
            emo_core::EmoError::Channel("cannot initialize WeChat iLink login client".into())
        })?;
        let base_url = Url::parse(DEFAULT_BASE_URL)
            .map_err(|_| emo_core::EmoError::Channel("invalid official iLink host".into()))?;
        Ok(Self {
            client,
            base_url,
            route_tag,
        })
    }

    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url, TransportError> {
        let mut url = self
            .base_url
            .join(path)
            .map_err(|_| TransportError::Malformed)?;
        {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
            if let Some(route_tag) = &self.route_tag {
                let cradle = if route_tag.starts_with('g') {
                    route_tag.clone()
                } else {
                    format!("g{route_tag}")
                };
                pairs.append_pair("_cradle_hostname", &cradle);
            }
        }
        Ok(url)
    }

    fn common_headers(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = request
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", client_version_decimal());
        match &self.route_tag {
            Some(route_tag) => request.header("SKRouteTag", route_tag),
            None => request,
        }
    }
}

#[async_trait]
impl LoginTransport for HttpLoginTransport {
    async fn get_bot_qrcode(&self, bot_type: &str) -> Result<QrCodeResponse, TransportError> {
        let url = self.url(GET_BOT_QRCODE_PATH, &[("bot_type", bot_type)])?;
        let uin = BASE64.encode(rand::rng().random::<u32>().to_string());
        let request = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", uin)
            .json(&QrCodeRequest {
                local_token_list: Vec::new(),
            });
        let response = self
            .common_headers(request)
            .send()
            .await
            .map_err(classify)?;
        read_json(response).await
    }

    async fn get_qrcode_status(
        &self,
        qrcode: &str,
        verify_code: Option<&str>,
    ) -> Result<QrStatusResponse, TransportError> {
        let mut query = vec![("qrcode", qrcode)];
        if let Some(code) = verify_code {
            query.push(("verify_code", code));
        }
        let url = self.url(GET_QRCODE_STATUS_PATH, &query)?;
        let response = self
            .common_headers(self.client.get(url))
            .timeout(QR_LONG_POLL_TIMEOUT)
            .send()
            .await
            .map_err(classify)?;
        read_json(response).await
    }
}

fn classify(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Network
    }
}

async fn read_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, TransportError> {
    use futures_util::StreamExt;
    let status = response.status();
    let mut stream = response.bytes_stream();
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_LOGIN_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => TransportError::Unauthorized,
            code => TransportError::Http(code),
        });
    }
    serde_json::from_slice(&bytes).map_err(|_| TransportError::Malformed)
}
