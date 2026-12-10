use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_proto::{Envelope, MessageKind};
use futures_util::StreamExt;
use rand::Rng;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::Zeroizing;

use crate::config::{CHANNEL_ID, DefaultTransportConfig};

pub const GET_UPDATES_PATH: &str = "/ilink/bot/getupdates";
pub const SEND_MESSAGE_PATH: &str = "/ilink/bot/sendmessage";
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CURSOR_BYTES: usize = 64 * 1024;
pub const MAX_MESSAGES_PER_RESPONSE: usize = 256;
pub const MAX_CONTEXT_TOKENS: usize = 1_024;
pub const MAX_DEDUP_IDS: usize = 4_096;

pub const MESSAGE_TYPE_USER: i64 = 1;
pub const MESSAGE_TYPE_BOT: i64 = 2;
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
    TargetNotAllowed,
}

impl TransportError {
    pub fn is_permanent_auth(&self) -> bool {
        matches!(self, Self::Unauthorized | Self::Revoked)
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network => f.write_str("wechat network error (details redacted)"),
            Self::Timeout => f.write_str("wechat request timed out"),
            Self::Http(status) => write!(f, "wechat HTTP status {status}"),
            Self::Unauthorized => f.write_str("wechat authorization rejected"),
            Self::Revoked => f.write_str("wechat authorization revoked"),
            Self::ResponseTooLarge => f.write_str("wechat response exceeded size limit"),
            Self::Malformed => f.write_str("malformed wechat response"),
            Self::Application(code) => write!(f, "wechat api error {code}"),
            Self::SendOutcomeUnknown => {
                f.write_str("wechat send outcome unknown; not retried automatically")
            }
            Self::TargetNotAllowed => f.write_str("wechat destination is not in allowed_targets"),
        }
    }
}

impl std::error::Error for TransportError {}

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

#[derive(Debug, Clone)]
pub struct InboundItem {
    pub envelope: Envelope,
    pub text: String,
}

#[derive(Default)]
struct ContextTokenCache {
    map: HashMap<String, Zeroizing<String>>,
    order: VecDeque<String>,
}

impl ContextTokenCache {
    fn put(&mut self, conversation_id: String, token: String) {
        if token.is_empty() {
            return;
        }
        if !self.map.contains_key(&conversation_id) {
            if self.order.len() >= MAX_CONTEXT_TOKENS
                && let Some(oldest) = self.order.pop_front()
            {
                self.map.remove(&oldest);
            }
            self.order.push_back(conversation_id.clone());
        }
        self.map.insert(conversation_id, Zeroizing::new(token));
    }

    fn get(&self, conversation_id: &str) -> Option<Zeroizing<String>> {
        self.map.get(conversation_id).cloned()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

#[derive(Default)]
pub struct DedupRing {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl DedupRing {
    pub fn insert(&mut self, id: &str) -> bool {
        if self.set.contains(id) {
            return false;
        }
        if self.order.len() >= MAX_DEDUP_IDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        let owned = id.to_string();
        self.set.insert(owned.clone());
        self.order.push_back(owned);
        true
    }
}

pub struct DefaultWeChatTransport {
    client: reqwest::Client,
    config: DefaultTransportConfig,
    token: Mutex<Zeroizing<String>>,
    context_tokens: Mutex<ContextTokenCache>,
    dedup: Mutex<DedupRing>,
}

impl DefaultWeChatTransport {
    pub fn new(config: DefaultTransportConfig) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(concat!("emo-plugin-wechat/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| TransportError::Network)?;
        let token = config.token.clone();
        Ok(Self {
            client,
            config,
            token: Mutex::new(token),
            context_tokens: Mutex::new(ContextTokenCache::default()),
            dedup: Mutex::new(DedupRing::default()),
        })
    }

    pub fn poll_timeout(&self) -> Duration {
        self.config.poll_timeout
    }

    pub fn clear_secrets(&self) {
        if let Ok(mut tok) = self.token.lock() {
            *tok = Zeroizing::new(String::new());
        }
        if let Ok(mut ctx) = self.context_tokens.lock() {
            ctx.clear();
        }
    }

    fn build_url(&self, path: &str) -> Result<Url, TransportError> {
        let mut url = self
            .config
            .base_url
            .join(path)
            .map_err(|_| TransportError::Malformed)?;
        if let Some(ref route_tag) = self.config.route_tag {
            let cradle = if route_tag.starts_with('g') {
                route_tag.clone()
            } else {
                format!("g{route_tag}")
            };
            url.query_pairs_mut()
                .append_pair("_cradle_hostname", &cradle);
        }
        Ok(url)
    }

    fn apply_headers(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, TransportError> {
        let token = self
            .token
            .lock()
            .map_err(|_| TransportError::Revoked)?
            .clone();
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
        let request = if let Some(ref route_tag) = self.config.route_tag {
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

    pub async fn poll_once(
        &self,
        cursor: &mut String,
        timeout_override: Option<Duration>,
    ) -> Result<(Vec<InboundItem>, Option<Duration>), TransportError> {
        let url = self.build_url(GET_UPDATES_PATH)?;
        let req_body = GetUpdatesRequest {
            get_updates_buf: cursor.clone(),
            base_info: BaseInfo {
                channel_version: env!("CARGO_PKG_VERSION").to_string(),
                bot_agent: "emo".to_string(),
            },
        };
        let poll_timeout = timeout_override.unwrap_or(self.config.poll_timeout);
        let response = self
            .apply_headers(self.client.post(url).json(&req_body))?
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
            self.clear_secrets();
            return Err(TransportError::Revoked);
        }
        if let Some(code) = parsed.ret.or(parsed.errcode).filter(|code| *code != 0) {
            return Err(TransportError::Application(code));
        }
        if parsed.msgs.len() > MAX_MESSAGES_PER_RESPONSE
            || parsed
                .get_updates_buf
                .as_ref()
                .is_some_and(|c| c.len() > MAX_CURSOR_BYTES)
        {
            return Err(TransportError::ResponseTooLarge);
        }
        if let Some(next_cursor) = parsed.get_updates_buf {
            *cursor = next_cursor;
        }
        let next_timeout = parsed
            .longpolling_timeout_ms
            .map(|ms| Duration::from_millis(ms.clamp(50, 60_000)));

        let mut inbound = Vec::new();
        for msg in parsed.msgs {
            if let Some(item) = self.normalize_message(msg) {
                inbound.push(item);
            }
        }
        Ok((inbound, next_timeout))
    }

    fn normalize_message(&self, msg: WeixinMessage) -> Option<InboundItem> {
        if msg.message_type == Some(MESSAGE_TYPE_BOT) {
            return None;
        }
        if msg.group_id.as_deref().is_some_and(|g| !g.is_empty()) {
            return None;
        }
        let from_user_id = msg.from_user_id?.trim().to_string();
        if from_user_id.is_empty() {
            return None;
        }
        if self.config.bot_id.as_deref() == Some(from_user_id.as_str()) {
            return None;
        }
        if let Some(ctx_token) = msg.context_token.filter(|t| !t.is_empty())
            && let Ok(mut cache) = self.context_tokens.lock()
        {
            cache.put(from_user_id.clone(), ctx_token);
        }

        let text = extract_text(msg.item_list.as_deref()?)?;
        let message_id = msg
            .message_id
            .or(msg.client_id)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("wx_{}", now_unix_ms()));

        if let Ok(mut dedup) = self.dedup.lock()
            && !dedup.insert(&message_id)
        {
            return None;
        }

        let envelope = Envelope {
            source: CHANNEL_ID.to_string(),
            conversation_id: from_user_id.clone(),
            message_id,
            timestamp_ms: msg.create_time_ms.unwrap_or_else(now_unix_ms),
            sender_hash: hash_sender(&from_user_id),
            kind: MessageKind::Text,
            size: text.len(),
            reply_to: None,
            mentions: Vec::new(),
        };
        envelope.validate().ok()?;
        Some(InboundItem { envelope, text })
    }

    pub async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), TransportError> {
        if !self.config.allowed_targets.is_empty()
            && !self.config.allowed_targets.contains(conversation_id)
        {
            return Err(TransportError::TargetNotAllowed);
        }

        let context_token = self
            .context_tokens
            .lock()
            .ok()
            .and_then(|cache| cache.get(conversation_id))
            .map(|z| z.to_string())
            .unwrap_or_default();

        let client_id = format!("emo_{}_{}", now_unix_ms(), rand::rng().random::<u32>());
        let req_body = SendMessageRequest {
            msg: OutboundMessage {
                from_user_id: String::new(),
                to_user_id: conversation_id.to_string(),
                client_id: client_id.clone(),
                message_type: MESSAGE_TYPE_BOT,
                message_state: MESSAGE_STATE_FINISH,
                context_token,
                item_list: vec![OutboundItem {
                    kind: ITEM_TYPE_TEXT,
                    text_item: OutboundText {
                        text: text.to_string(),
                    },
                }],
            },
            base_info: BaseInfo {
                channel_version: env!("CARGO_PKG_VERSION").to_string(),
                bot_agent: "emo".to_string(),
            },
        };

        let url = self.build_url(SEND_MESSAGE_PATH)?;
        let response = self
            .apply_headers(self.client.post(url).json(&req_body))?
            .send()
            .await
            .map_err(|_| TransportError::SendOutcomeUnknown)?;
        let parsed: SendMessageResponse =
            self.read_json(response).await.map_err(|err| match err {
                TransportError::Unauthorized | TransportError::Revoked => err,
                _ => TransportError::SendOutcomeUnknown,
            })?;
        if let Some(code) = parsed.ret.filter(|c| *c != 0) {
            if code == -14 || code == 401 || code == 403 {
                self.clear_secrets();
                return Err(TransportError::Revoked);
            }
            return Err(TransportError::Application(code));
        }

        let message_id = parsed
            .message_id
            .filter(|id| !id.is_empty())
            .unwrap_or(client_id);
        Ok((message_id, now_unix_ms()))
    }
}

fn extract_text(items: &[MessageItem]) -> Option<String> {
    let mut out = String::new();
    for item in items {
        let kind = item.item_type.or(item.kind);
        if kind == Some(ITEM_TYPE_TEXT)
            && let Some(text) = item
                .text_item
                .as_ref()
                .and_then(|t| t.text.as_deref())
                .filter(|t| !t.is_empty())
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn classify_request_error(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else {
        TransportError::Network
    }
}

pub async fn read_limited(
    response: reqwest::Response,
) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    let mut stream = response.bytes_stream();
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn hash_sender(sender: &str) -> String {
    let digest = Sha256::digest(sender.as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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
    (major << 16) | (minor << 8) | patch
}

fn deserialize_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_numeric_ids_without_precision_loss() {
        let parsed: GetUpdatesResponse = serde_json::from_value(serde_json::json!({
            "ret": 0,
            "msgs": [{
                "message_id": 9007199254740993u64,
                "from_user_id": "wxid_123",
                "message_type": 1,
                "item_list": [{"type": 1, "text_item": {"text": "hello"}}]
            }]
        }))
        .unwrap();
        assert_eq!(
            parsed.msgs[0].message_id.as_deref(),
            Some("9007199254740993")
        );
    }

    #[test]
    fn client_version_packs_u32_and_hash_is_sha256_prefixed() {
        assert_eq!(build_client_version("0.2.0"), 512);
        assert_eq!(build_client_version("1.0.11"), 65_547);
        let h = hash_sender("wxid_alice");
        assert!(h.starts_with("sha256:"));
        assert!(!h.contains("wxid_alice"));
    }
}
