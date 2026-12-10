//! Official WeChat iLink QR login transport (lives strictly inside `emo-plugin-wechat`).
//!
//! Endpoints:
//! - `POST {base}/ilink/bot/get_bot_qrcode?bot_type=3` with body `{"local_token_list": []}`
//! - `GET {base}/ilink/bot/get_qrcode_status?qrcode=..[&verify_code=..]`

use std::collections::BTreeMap;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_proto::{AuthChallengeKind, AuthFieldSpec, PluginToHost};
use futures_util::StreamExt;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

use crate::config::{
    DEFAULT_BASE_URL, ENV_BASE_URL, ENV_BOT_ID, ENV_LEGACY_BASE_URL, ENV_LEGACY_ROUTE_TAG,
    ENV_ROUTE_TAG, ENV_TOKEN, ENV_USER_ID, validate_api_url,
};
use crate::transport_default::TransportError;

pub const GET_BOT_QRCODE_PATH: &str = "/ilink/bot/get_bot_qrcode";
pub const GET_QRCODE_STATUS_PATH: &str = "/ilink/bot/get_qrcode_status";
pub const DEFAULT_BOT_TYPE: &str = "3";
pub const QR_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(35);
pub const MAX_LOGIN_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
struct QrCodeRequest {
    local_token_list: Vec<String>,
}

#[derive(Clone, Deserialize)]
struct QrCodeResponse {
    qrcode: Option<String>,
    qrcode_img_content: Option<String>,
}

#[derive(Default, Deserialize)]
struct QrStatusResponse {
    status: Option<String>,
    bot_token: Option<String>,
    ilink_bot_id: Option<String>,
    baseurl: Option<String>,
    ilink_user_id: Option<String>,
    redirect_host: Option<String>,
}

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
        if value.contains("need_verifycode") {
            return Self::NeedVerifyCode;
        }
        match value {
            "wait" => Self::Wait,
            "scaned" | "scanned" => Self::Scanned,
            "scaned_but_redirect" => Self::ScannedButRedirect,
            "verify_code_blocked" => Self::VerifyCodeBlocked,
            "expired" => Self::Expired,
            "binded_redirect" => Self::BindedRedirect,
            "confirmed" => Self::Confirmed,
            _ => Self::Unknown,
        }
    }
}

pub struct WeChatQrSession {
    client: reqwest::Client,
    base_url: Url,
    route_tag: Option<String>,
    qrcode: Zeroizing<String>,
    session_id: String,
}

impl WeChatQrSession {
    pub async fn start(params: &Value) -> Result<(Self, PluginToHost), String> {
        let base_url_raw = params
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                std::env::var(ENV_BASE_URL)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var(ENV_LEGACY_BASE_URL)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let base_url =
            validate_api_url(&base_url_raw, "wechat base_url").map_err(|e| e.to_string())?;

        let route_tag = params
            .get("route_tag")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                std::env::var(ENV_ROUTE_TAG)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var(ENV_LEGACY_ROUTE_TAG)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });

        let bot_type = params
            .get("bot_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BOT_TYPE);

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(QR_LONG_POLL_TIMEOUT + Duration::from_secs(5))
            .build()
            .map_err(|_| "cannot initialize WeChat QR login HTTP client".to_string())?;

        let url = build_url(
            &base_url,
            GET_BOT_QRCODE_PATH,
            &[("bot_type", bot_type)],
            route_tag.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        let uin = BASE64.encode(rand::rng().random::<u32>().to_string());
        let mut req = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("AuthorizationType", "ilink_bot_token")
            .header("X-WECHAT-UIN", uin)
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", client_version_decimal())
            .json(&QrCodeRequest {
                local_token_list: Vec::new(),
            });
        if let Some(ref tag) = route_tag {
            req = req.header("SKRouteTag", tag);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| classify_error(e).to_string())?;
        let qr_resp: QrCodeResponse = read_json(resp).await.map_err(|e| e.to_string())?;

        let qrcode = qr_resp
            .qrcode
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "WeChat QR response missing `qrcode` handle".to_string())?;
        let qrcode_url = qr_resp
            .qrcode_img_content
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "WeChat QR response missing `qrcode_img_content`".to_string())?;

        let session_id = format!("wxqr_{:016x}", rand::rng().random::<u64>());
        let session = Self {
            client,
            base_url,
            route_tag,
            qrcode: Zeroizing::new(qrcode),
            session_id: session_id.clone(),
        };

        let challenge = PluginToHost::AuthChallenge {
            request_id: String::new(),
            session_id,
            kind: AuthChallengeKind::Qr,
            status: Some("wait".into()),
            qr_url: Some(qrcode_url),
            oauth_url: None,
            fields: Vec::new(),
            detail: Some("请使用微信扫描二维码确认登录".into()),
        };

        Ok((session, challenge))
    }

    pub async fn poll(
        &mut self,
        request_id: String,
        params: &Value,
    ) -> Result<(PluginToHost, bool), String> {
        let verify_code = params
            .get("verify_code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut query = vec![("qrcode", self.qrcode.as_str())];
        if let Some(code) = verify_code {
            query.push(("verify_code", code));
        }

        let url = build_url(
            &self.base_url,
            GET_QRCODE_STATUS_PATH,
            &query,
            self.route_tag.as_deref(),
        )
        .map_err(|e| e.to_string())?;

        let mut req = self
            .client
            .get(url)
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", client_version_decimal())
            .timeout(QR_LONG_POLL_TIMEOUT);
        if let Some(ref tag) = self.route_tag {
            req = req.header("SKRouteTag", tag);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) if e.is_timeout() => {
                return Ok((
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id: self.session_id.clone(),
                        kind: AuthChallengeKind::Qr,
                        status: Some("wait".into()),
                        qr_url: None,
                        oauth_url: None,
                        fields: Vec::new(),
                        detail: Some("等待扫码...".into()),
                    },
                    false,
                ));
            }
            Err(e) => return Err(classify_error(e).to_string()),
        };

        let status_resp: QrStatusResponse = read_json(resp).await.map_err(|e| e.to_string())?;
        let raw_status = status_resp.status.as_deref().unwrap_or("wait");

        match QrStatus::parse(raw_status) {
            QrStatus::Wait => Ok((
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: self.session_id.clone(),
                    kind: AuthChallengeKind::Qr,
                    status: Some("wait".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("等待微信扫码...".into()),
                },
                false,
            )),
            QrStatus::Scanned => Ok((
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: self.session_id.clone(),
                    kind: AuthChallengeKind::Qr,
                    status: Some("scanned".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some("已扫码，请在手机微信上点击确认".into()),
                },
                false,
            )),
            QrStatus::ScannedButRedirect | QrStatus::BindedRedirect => {
                if let Some(ref host) = status_resp.redirect_host {
                    let candidate = format!("https://{}", host.trim());
                    if let Ok(validated) = validate_api_url(&candidate, "wechat redirect_host") {
                        self.base_url = validated;
                    }
                }
                Ok((
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id: self.session_id.clone(),
                        kind: AuthChallengeKind::Qr,
                        status: Some("scanned".into()),
                        qr_url: None,
                        oauth_url: None,
                        fields: Vec::new(),
                        detail: Some("已扫码（重定向中），请在手机微信上确认".into()),
                    },
                    false,
                ))
            }
            QrStatus::NeedVerifyCode => Ok((
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: self.session_id.clone(),
                    kind: AuthChallengeKind::Fields,
                    status: Some("need_verifycode".into()),
                    qr_url: None,
                    oauth_url: None,
                    fields: vec![AuthFieldSpec {
                        key: "verify_code".into(),
                        label: "微信手机验证码".into(),
                        secret: true,
                        required: true,
                        default_value: None,
                        placeholder: Some("请输入手机上显示的验证码".into()),
                    }],
                    detail: Some("需要输入微信验证码以完成登录".into()),
                },
                false,
            )),
            QrStatus::Expired => Ok((
                PluginToHost::AuthError {
                    request_id,
                    error: "二维码已过期，请重新生成".into(),
                    retryable: false,
                },
                true,
            )),
            QrStatus::VerifyCodeBlocked => Ok((
                PluginToHost::AuthError {
                    request_id,
                    error: "验证码校验次数过多，请稍后重试".into(),
                    retryable: false,
                },
                true,
            )),
            QrStatus::Confirmed => {
                let token = status_resp
                    .bot_token
                    .filter(|t| !t.trim().is_empty())
                    .ok_or_else(|| "WeChat confirmed login missing `bot_token`".to_string())?;
                let mut secrets = BTreeMap::new();
                secrets.insert(ENV_TOKEN.to_string(), token.trim().to_string());
                if let Some(uid) = status_resp.ilink_user_id.filter(|s| !s.trim().is_empty()) {
                    secrets.insert(ENV_USER_ID.to_string(), uid.trim().to_string());
                }
                if let Some(bid) = status_resp.ilink_bot_id.filter(|s| !s.trim().is_empty()) {
                    secrets.insert(ENV_BOT_ID.to_string(), bid.trim().to_string());
                }
                if let Some(base) = status_resp.baseurl.filter(|s| !s.trim().is_empty()) {
                    if validate_api_url(&base, "wechat baseurl").is_ok() {
                        secrets.insert(ENV_BASE_URL.to_string(), base.trim().to_string());
                    }
                } else {
                    let configured_base = self.base_url.as_str().trim_end_matches('/');
                    if configured_base != DEFAULT_BASE_URL {
                        secrets.insert(ENV_BASE_URL.to_string(), configured_base.to_string());
                    }
                }
                if let Some(ref tag) = self.route_tag {
                    secrets.insert(ENV_ROUTE_TAG.to_string(), tag.clone());
                }
                Ok((
                    PluginToHost::AuthComplete {
                        request_id,
                        secrets,
                        detail: Some("微信扫码登录成功，凭据已安全保存".into()),
                    },
                    true,
                ))
            }
            QrStatus::Unknown => Ok((
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id: self.session_id.clone(),
                    kind: AuthChallengeKind::Qr,
                    status: Some(raw_status.to_string()),
                    qr_url: None,
                    oauth_url: None,
                    fields: Vec::new(),
                    detail: Some(format!("当前状态: {raw_status}")),
                },
                false,
            )),
        }
    }
}

fn build_url(
    base_url: &Url,
    path: &str,
    query: &[(&str, &str)],
    route_tag: Option<&str>,
) -> Result<Url, TransportError> {
    let mut url = base_url.join(path).map_err(|_| TransportError::Malformed)?;
    {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
        if let Some(tag) = route_tag {
            let cradle = if tag.starts_with('g') {
                tag.to_string()
            } else {
                format!("g{tag}")
            };
            pairs.append_pair("_cradle_hostname", &cradle);
        }
    }
    Ok(url)
}

fn client_version_decimal() -> String {
    let mut parts = env!("CARGO_PKG_VERSION")
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0).min(255);
    let minor = parts.next().unwrap_or(0).min(255);
    let patch = parts.next().unwrap_or(0).min(255);
    ((major << 16) | (minor << 8) | patch).to_string()
}

fn classify_error(err: reqwest::Error) -> TransportError {
    if err.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Network
    }
}

async fn read_json<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, TransportError> {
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
