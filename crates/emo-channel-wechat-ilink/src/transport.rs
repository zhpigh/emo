use std::time::Duration;

use crate::config::WeChatIlinkConfig;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use url::Url;

pub const GET_UPDATES_PATH: &str = "/ilink/bot/getupdates";
pub const SEND_MESSAGE_PATH: &str = "/ilink/bot/sendmessage";
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CURSOR_BYTES: usize = 64 * 1024;
pub const MAX_MESSAGES_PER_RESPONSE: usize = 256;
pub const MESSAGE_TYPE_USER: i64 = 1;
pub const MESSAGE_TYPE_BOT: i64 = 2;
pub const MESSAGE_STATE_NEW: i64 = 0;
pub const MESSAGE_STATE_FINISH: i64 = 2;
pub const ITEM_TYPE_TEXT: i64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Network,
    Timeout,
    Http(u16),
    Unauthorized,
    Revoked,
    ResponseTooLarge,
    Malformed,
    Application(i64),
    SendOutcomeUnknown,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network => f.write_str("WeChat iLink network error (details redacted)"),
            Self::Timeout => f.write_str("WeChat iLink request timed out"),
            Self::Http(status) => write!(f, "WeChat iLink HTTP status {status}"),
            Self::Unauthorized => f.write_str("WeChat iLink authorization rejected"),
            Self::Revoked => f.write_str("WeChat iLink authorization was revoked"),
            Self::ResponseTooLarge => f.write_str("WeChat iLink response is too large"),
            Self::Malformed => f.write_str("malformed WeChat iLink response"),
            Self::Application(code) => write!(f, "WeChat iLink application error {code}"),
            Self::SendOutcomeUnknown => {
                f.write_str("WeChat iLink delivery outcome is unknown; do not retry automatically")
            }
        }
    }
}
impl std::error::Error for TransportError {}
impl From<TransportError> for emo_core::EmoError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Unauthorized | TransportError::Revoked => {
                emo_core::EmoError::ChannelAuthorizationRevoked
            }
            TransportError::SendOutcomeUnknown => emo_core::EmoError::DeliveryOutcomeUnknown,
            other => emo_core::EmoError::Channel(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BaseInfo {
    pub channel_version: String,
    pub bot_agent: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GetUpdatesRequest {
    pub get_updates_buf: String,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GetUpdatesResponse {
    pub ret: Option<i64>,
    pub errcode: Option<i64>,
    #[allow(dead_code)]
    pub errmsg: Option<String>,
    #[serde(default)]
    pub msgs: Vec<WeixinMessage>,
    pub get_updates_buf: Option<String>,
    pub longpolling_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WeixinMessage {
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub message_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub client_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub from_user_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub to_user_id: Option<String>,
    pub create_time_ms: Option<i64>,
    pub message_type: Option<i64>,
    pub message_state: Option<i64>,
    pub group_id: Option<String>,
    pub item_list: Option<Vec<MessageItem>>,
    pub context_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MessageItem {
    pub item_type: Option<i64>,
    #[serde(rename = "type")]
    pub kind: Option<i64>,
    pub text_item: Option<TextItem>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextItem {
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SendMessageRequest {
    pub msg: OutboundMessage,
    pub base_info: BaseInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutboundMessage {
    pub from_user_id: String,
    pub to_user_id: String,
    pub client_id: String,
    pub message_type: i64,
    pub message_state: i64,
    pub context_token: String,
    pub item_list: Vec<OutboundItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutboundItem {
    #[serde(rename = "type")]
    pub kind: i64,
    pub text_item: OutboundText,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutboundText {
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendMessageResponse {
    pub ret: Option<i64>,
    #[allow(dead_code)]
    pub errmsg: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub message_id: Option<String>,
}

#[async_trait]
pub trait IlinkTransport: Send + Sync {
    async fn get_updates(
        &self,
        request: GetUpdatesRequest,
        poll_timeout: Duration,
    ) -> Result<GetUpdatesResponse, TransportError>;
    async fn send_message(
        &self,
        request: SendMessageRequest,
    ) -> Result<SendMessageResponse, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    config: WeChatIlinkConfig,
}

/// Shared hardening for every official iLink HTTP client.
///
/// The bearer bot token and every message body travel on these clients, and
/// the login client additionally carries the QR handle and the phone PIN in
/// its query string. Ambient `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` or OS
/// proxy configuration must never reroute them, and a transport-level retry
/// must never replay a request whose outcome is unknown.
pub(crate) fn harden_client(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("emo-wechat-ilink/", env!("CARGO_PKG_VERSION")))
}

impl HttpTransport {
    pub fn new(config: WeChatIlinkConfig) -> Result<Self, emo_core::EmoError> {
        let client = harden_client(reqwest::Client::builder().timeout(config.request_timeout()))
            .build()
            .map_err(|_| {
                emo_core::EmoError::Channel("cannot initialize WeChat iLink HTTP client".into())
            })?;
        Ok(Self { client, config })
    }

    fn url(&self, path: &str) -> Result<Url, TransportError> {
        let mut url = self
            .config
            .base_url()
            .join(path)
            .map_err(|_| TransportError::Malformed)?;
        if let Some(route_tag) = self.config.route_tag() {
            let cradle = if route_tag.starts_with('g') {
                route_tag.to_owned()
            } else {
                format!("g{route_tag}")
            };
            url.query_pairs_mut()
                .append_pair("_cradle_hostname", &cradle);
        }
        Ok(url)
    }

    fn common_headers(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, TransportError> {
        let token = self.config.token();
        if token.is_empty() {
            return Err(TransportError::Revoked);
        }
        let mut rng = rand::rng();
        let uin = BASE64.encode(rng.random::<u32>().to_string());
        let request = request
            .header("Content-Type", "application/json")
            .header("AuthorizationType", "ilink_bot_token")
            .header("Authorization", format!("Bearer {}", token.as_str()))
            .header("X-WECHAT-UIN", uin)
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", client_version_decimal());
        let request = if let Some(route_tag) = self.config.route_tag() {
            request.header("SKRouteTag", route_tag)
        } else {
            request
        };
        Ok(request)
    }

    async fn read_json<T: for<'de> Deserialize<'de>>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, TransportError> {
        let status = response.status();
        let bytes = read_limited(response).await?;
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => TransportError::Unauthorized,
                code => TransportError::Http(code),
            });
        }
        serde_json::from_slice(&bytes).map_err(|_| TransportError::Malformed)
    }
}

#[async_trait]
impl IlinkTransport for HttpTransport {
    async fn get_updates(
        &self,
        request: GetUpdatesRequest,
        poll_timeout: Duration,
    ) -> Result<GetUpdatesResponse, TransportError> {
        let url = self.url(GET_UPDATES_PATH)?;
        let response = self
            .common_headers(self.client.post(url).json(&request))?
            .timeout(poll_timeout)
            .send()
            .await
            .map_err(classify_request_error)?;
        let parsed: GetUpdatesResponse = self.read_json(response).await?;
        if parsed
            .ret
            .or(parsed.errcode)
            .is_some_and(|code| code == -14 || code == 401 || code == 403)
        {
            return Err(TransportError::Revoked);
        }
        if let Some(code) = parsed.ret.or(parsed.errcode).filter(|code| *code != 0) {
            return Err(TransportError::Application(code));
        }
        if parsed.msgs.len() > MAX_MESSAGES_PER_RESPONSE
            || parsed
                .get_updates_buf
                .as_ref()
                .is_some_and(|cursor| cursor.len() > MAX_CURSOR_BYTES)
        {
            return Err(TransportError::ResponseTooLarge);
        }
        Ok(parsed)
    }

    async fn send_message(
        &self,
        request: SendMessageRequest,
    ) -> Result<SendMessageResponse, TransportError> {
        let url = self.url(SEND_MESSAGE_PATH)?;
        let response = self
            .common_headers(self.client.post(url).json(&request))?
            .send()
            .await
            .map_err(|_| TransportError::SendOutcomeUnknown)?;
        let parsed: SendMessageResponse =
            self.read_json(response)
                .await
                .map_err(|error| match error {
                    TransportError::Unauthorized | TransportError::Revoked => error,
                    _ => TransportError::SendOutcomeUnknown,
                })?;
        if let Some(code) = parsed.ret.filter(|code| *code != 0) {
            if code == -14 || code == 401 || code == 403 {
                return Err(TransportError::Revoked);
            }
            return Err(TransportError::Application(code));
        }
        Ok(parsed)
    }
}

fn classify_request_error(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Network
    }
}

async fn read_limited(
    response: reqwest::Response,
) -> Result<zeroize::Zeroizing<Vec<u8>>, TransportError> {
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn client_version_decimal() -> String {
    build_client_version(env!("CARGO_PKG_VERSION")).to_string()
}

fn build_client_version(version: &str) -> u32 {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0).min(255);
    let minor = parts.next().unwrap_or(0).min(255);
    let patch = parts.next().unwrap_or(0).min(255);
    major << 16 | minor << 8 | patch
}

fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Value::String(value) => Some(value),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_BASE_URL, WeChatIlinkConfig};

    #[test]
    fn parses_numeric_ids_without_precision_loss() {
        let response: GetUpdatesResponse = serde_json::from_value(serde_json::json!({
            "ret": 0,
            "msgs": [{"message_id": 9007199254740993u64, "from_user_id": "u", "item_list": [{"type": 1, "text_item": {"text": "opaque"}}]}]
        })).unwrap();
        assert_eq!(
            response.msgs[0].message_id.as_deref(),
            Some("9007199254740993")
        );
    }

    #[test]
    fn outbound_shape_uses_official_text_direct_fields() {
        let request = SendMessageRequest {
            msg: OutboundMessage {
                from_user_id: String::new(),
                to_user_id: "user".into(),
                client_id: "c".into(),
                message_type: MESSAGE_TYPE_BOT,
                message_state: MESSAGE_STATE_FINISH,
                context_token: "ctx".into(),
                item_list: vec![OutboundItem {
                    kind: ITEM_TYPE_TEXT,
                    text_item: OutboundText {
                        text: "body".into(),
                    },
                }],
            },
            base_info: BaseInfo {
                channel_version: "2.4.8".into(),
                bot_agent: "emo".into(),
            },
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["msg"]["item_list"][0]["type"], 1);
        assert_eq!(json["msg"]["context_token"], "ctx");
        assert_eq!(json["msg"]["from_user_id"], "");
    }

    #[test]
    fn client_version_uses_protocol_u32_encoding_and_route_cradle_query() {
        assert_eq!(build_client_version("1.0.11"), 65_547);
        assert_eq!(build_client_version("300.400.500"), 16_777_215);
        let config = WeChatIlinkConfig::new(
            "token",
            "bot",
            None,
            DEFAULT_BASE_URL,
            [],
            Duration::from_secs(35),
            Duration::from_secs(45),
            Duration::from_secs(3600),
            Some("route-1".into()),
        )
        .unwrap();
        let transport = HttpTransport::new(config).unwrap();
        let url = transport.url(GET_UPDATES_PATH).unwrap();
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "_cradle_hostname")
                .map(|(_, value)| value.into_owned()),
            Some("groute-1".into())
        );
    }

    /// The bearer bot token, the message body, the QR handle and the phone PIN
    /// all travel on these clients. Ambient proxy configuration must never
    /// reroute them, so the shared hardening has to survive a proxy set in
    /// the environment.
    ///
    /// The environment is process-global, so the actual requests run in an
    /// isolated child process and parallel tests cannot race proxy mutation.
    #[test]
    fn environment_proxy_variables_cannot_reroute_official_traffic() {
        const CHILD_FLAG: &str = "EMO_WECHAT_ILINK_PROXY_REGRESSION_CHILD";
        if std::env::var_os(CHILD_FLAG).is_some() {
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::tests::environment_proxy_variables_cannot_reroute_official_traffic_child",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("all_proxy", "http://127.0.0.1:9")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "proxy regression child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn environment_proxy_variables_cannot_reroute_official_traffic_child() {
        if std::env::var_os("EMO_WECHAT_ILINK_PROXY_REGRESSION_CHILD").is_none() {
            return;
        }
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            // Child-only mutation; the parent test never changes its environment.
            unsafe { std::env::set_var(name, &proxy_url) };
        }
        for name in ["NO_PROXY", "no_proxy"] {
            unsafe { std::env::set_var(name, "") };
        }

        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_address = direct.local_addr().unwrap();
        let direct_accept = tokio::spawn(async move {
            let (stream, _) = direct.accept().await.unwrap();
            drop(stream);
        });
        let proxy_accept = tokio::spawn(async move { proxy.accept().await });

        // The official host is pinned, so the request must resolve to the
        // direct listener instead of the ambient proxy.
        let client = harden_client(
            reqwest::Client::builder()
                .resolve("ilinkai.weixin.qq.com", direct_address)
                // Exercise no_proxy's matcher-clearing behavior even when this
                // reqwest feature set lacks automatic system-proxy discovery.
                .proxy(reqwest::Proxy::all(&proxy_url).unwrap())
                .danger_accept_invalid_certs(true),
        )
        .build()
        .unwrap();
        // The direct loopback listener accepts and closes before TLS, so this
        // never contacts the official host and needs no credential.
        assert!(
            client
                .get("https://ilinkai.weixin.qq.com/ilink/bot/get_qrcode_status?qrcode=fixture")
                .send()
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), direct_accept)
                .await
                .is_ok(),
            "official-origin request did not reach the direct resolver"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), proxy_accept)
                .await
                .is_err(),
            "official-origin request reached the ambient proxy"
        );
    }
}
