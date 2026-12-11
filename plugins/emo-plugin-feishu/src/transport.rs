use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::avatar::{AvatarCache, extract_avatar_url};
use crate::config::{CHANNEL_ID, FeishuConfig};
use crate::content::{normalize_feishu_content, resolve_feishu_sender_label};

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";
const SEND_MESSAGE_CHAT_PATH: &str = "/open-apis/im/v1/messages?receive_id_type=chat_id";
const SEND_MESSAGE_USER_PATH: &str = "/open-apis/im/v1/messages?receive_id_type=open_id";
const BOT_INFO_PATH: &str = "/open-apis/bot/v3/info";
const CHATS_LIST_PATH: &str = "/open-apis/im/v1/chats";
const USERS_LIST_PATH: &str = "/open-apis/contact/v3/users";
const MESSAGES_LIST_PATH: &str = "/open-apis/im/v1/messages";
const DOCX_CREATE_PATH: &str = "/open-apis/docx/v1/documents";
const CALENDARS_LIST_PATH: &str = "/open-apis/calendar/v4/calendars";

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

#[derive(Debug, Clone, Default)]
struct CachedRestUser {
    name: Option<String>,
    avatar_url: Option<String>,
}

pub struct FeishuRestClient {
    config: FeishuConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
    cached_bot_open_id: Mutex<Option<Option<String>>>,
    user_cache: Mutex<HashMap<String, CachedRestUser>>,
    avatar_cache: AvatarCache,
}

impl FeishuRestClient {
    pub fn new(config: FeishuConfig) -> Result<Self, RestError> {
        let allow_loopback = config.domain_str().starts_with("http://127.0.0.1")
            || config.domain_str().starts_with("http://localhost");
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
            user_cache: Mutex::new(HashMap::new()),
            avatar_cache: AvatarCache::new(allow_loopback),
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

    /// Prefers personal `user_access_token` (User OAuth) when present so workspace
    /// chats, contacts, docs, and calendars cover the user's personal account;
    /// falls back to app `tenant_access_token` when only app credentials exist.
    async fn bearer_token(&self) -> Result<Zeroizing<String>, RestError> {
        if let Some(ref user_tok) = self.config.user_access_token {
            return Ok(user_tok.clone());
        }
        self.tenant_token().await
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, RestError> {
        let token = self.bearer_token().await?;
        let page_size = limit.unwrap_or(50).clamp(1, 100);
        let response = self
            .http
            .get(format!(
                "{}{CHATS_LIST_PATH}?page_size={page_size}",
                self.config.domain_str()
            ))
            .bearer_auth(token.as_str())
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let data: Value = parse_api(response).await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let profiles = self.user_cache.lock().await.clone();
        struct PendingChat {
            conv: PluginConversation,
            avatar_url: Option<String>,
            owner_avatar_url: Option<String>,
        }
        let mut pending = Vec::with_capacity(items.len());
        let mut urls = Vec::new();
        for item in items {
            let Some(chat_id) = item.get("chat_id").and_then(Value::as_str) else {
                continue;
            };
            let title = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(chat_id)
                .to_owned();
            let kind = match item.get("chat_mode").and_then(Value::as_str) {
                Some("p2p") => PluginConversationKind::Direct,
                _ => PluginConversationKind::Group,
            };
            let unread_count = item
                .get("unread_count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            let avatar_url = extract_avatar_url(&item);
            if let Some(ref u) = avatar_url {
                urls.push(u.clone());
            }
            let owner_id = item
                .get("owner_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (owner_name, owner_avatar_url) = if kind != PluginConversationKind::Direct
                && let Some(oid) = owner_id
                && let Some(prof) = profiles.get(oid)
            {
                if let Some(ref u) = prof.avatar_url {
                    urls.push(u.clone());
                }
                (prof.name.clone(), prof.avatar_url.clone())
            } else {
                (None, None)
            };
            pending.push(PendingChat {
                conv: PluginConversation {
                    conversation_id: chat_id.to_owned(),
                    title,
                    kind,
                    unread_count,
                    last_activity_ms: None,
                    avatar: None,
                    owner_name,
                    owner_avatar: None,
                },
                avatar_url,
                owner_avatar_url,
            });
        }
        let fetched = self.avatar_cache.fetch_many(urls).await;
        let out = pending
            .into_iter()
            .map(|mut p| {
                if let Some(ref u) = p.avatar_url
                    && let Some(uri) = fetched.get(u)
                {
                    p.conv.avatar = Some(uri.clone());
                }
                if let Some(ref u) = p.owner_avatar_url
                    && let Some(uri) = fetched.get(u)
                {
                    p.conv.owner_avatar = Some(uri.clone());
                }
                p.conv
            })
            .collect();
        Ok(out)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, RestError> {
        let token = self.bearer_token().await?;
        let max = limit.unwrap_or(100).clamp(1, 200);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        // 1. Personal/org contacts via `/open-apis/contact/v3/users`
        if let Ok(response) = self
            .http
            .get(format!(
                "{}{USERS_LIST_PATH}?page_size={}",
                self.config.domain_str(),
                max.min(50)
            ))
            .bearer_auth(token.as_str())
            .send()
            .await
            && let Ok(data) = parse_api::<Value>(response).await
            && let Some(items) = data.get("items").and_then(Value::as_array)
        {
            let mut pending_contacts: Vec<(PluginContact, Option<String>)> = Vec::new();
            let mut urls = Vec::new();
            for u in items {
                let Some(open_id) = u.get("open_id").and_then(Value::as_str) else {
                    continue;
                };
                let cid = format!("user:{open_id}");
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let name = u
                    .get("name")
                    .or_else(|| u.get("en_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(open_id)
                    .to_owned();
                let handle = u
                    .get("email")
                    .or_else(|| u.get("enterprise_email"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let avatar_url = extract_avatar_url(u);
                {
                    let mut cache = self.user_cache.lock().await;
                    if cache.len() < 500 || cache.contains_key(open_id) {
                        cache.insert(
                            open_id.to_owned(),
                            CachedRestUser {
                                name: Some(name.clone()),
                                avatar_url: avatar_url.clone(),
                            },
                        );
                    }
                }
                if matches_query(&name, &cid, handle.as_deref(), needle.as_deref()) {
                    if let Some(ref u_url) = avatar_url {
                        urls.push(u_url.clone());
                    }
                    pending_contacts.push((
                        PluginContact {
                            contact_id: cid,
                            display_name: name,
                            kind: PluginContactKind::Friend,
                            handle,
                            avatar: None,
                        },
                        avatar_url,
                    ));
                }
                if pending_contacts.len() >= max {
                    break;
                }
            }
            let fetched = self.avatar_cache.fetch_many(urls).await;
            for (mut ct, av_url) in pending_contacts {
                if let Some(ref u_url) = av_url
                    && let Some(uri) = fetched.get(u_url)
                {
                    ct.avatar = Some(uri.clone());
                }
                out.push(ct);
            }
            if out.len() >= max {
                return Ok(out);
            }
        }

        // 2. User's groups via `/open-apis/im/v1/chats`
        if let Ok(chats) = self.list_conversations(Some(max)).await {
            for ch in chats {
                if !seen.insert(ch.conversation_id.clone()) {
                    continue;
                }
                let kind = match ch.kind {
                    PluginConversationKind::Direct => PluginContactKind::Friend,
                    _ => PluginContactKind::Group,
                };
                if matches_query(&ch.title, &ch.conversation_id, None, needle.as_deref()) {
                    out.push(PluginContact {
                        contact_id: ch.conversation_id,
                        display_name: ch.title,
                        kind,
                        handle: None,
                        avatar: ch.avatar,
                    });
                }
                if out.len() >= max {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, RestError> {
        let chat_id = conversation_id
            .strip_prefix("group:")
            .or_else(|| conversation_id.strip_prefix("chat:"))
            .unwrap_or(conversation_id);
        validate_path_segment(chat_id)?;
        let token = self.bearer_token().await?;
        let page_size = limit.unwrap_or(20).clamp(1, 50);
        let response = self
            .http
            .get(format!(
                "{}{MESSAGES_LIST_PATH}?container_id_type=chat&container_id={chat_id}&page_size={page_size}",
                self.config.domain_str()
            ))
            .bearer_auth(token.as_str())
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let data: Value = parse_api(response).await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let known_names: HashMap<String, String> = self
            .user_cache
            .lock()
            .await
            .iter()
            .filter_map(|(id, prof)| prof.name.as_ref().map(|n| (id.clone(), n.clone())))
            .collect();
        let mut out = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            let Some(msg_id) = item.get("message_id").and_then(Value::as_str) else {
                continue;
            };
            let raw_content = item
                .pointer("/body/content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg_type = item
                .get("msg_type")
                .or_else(|| item.get("message_type"))
                .and_then(Value::as_str);
            let text = extract_feishu_text(raw_content, msg_type);
            if text.is_empty() {
                continue;
            }
            let sender_label = resolve_feishu_sender_label(item.get("sender"), &known_names, None);
            let ts = item
                .get("create_time")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or_else(now_unix_ms);
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: msg_id.to_owned(),
                timestamp_ms: ts,
                sender_hash: sender_label,
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: item
                    .get("parent_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                out.push(MessageView {
                    seq: (idx + 1) as u64,
                    envelope: env,
                    text: Some(text),
                });
            }
        }
        Ok(out)
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, RestError> {
        let token = self.bearer_token().await?;
        match action {
            "doc_read" => {
                let doc_id = params
                    .get("document_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        RestError::InvalidInput("doc_read requires document_id".into())
                    })?;
                validate_path_segment(doc_id)?;
                let response = self
                    .http
                    .get(format!(
                        "{}/open-apis/docx/v1/documents/{doc_id}/raw_content",
                        self.config.domain_str()
                    ))
                    .bearer_auth(token.as_str())
                    .send()
                    .await
                    .map_err(|_| RestError::Network)?;
                let data: Value = parse_api(response).await?;
                Ok(json!({
                    "document_id": doc_id,
                    "content": data.get("content").and_then(Value::as_str).unwrap_or("")
                }))
            }
            "doc_create" => {
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| RestError::InvalidInput("doc_create requires title".into()))?;
                let mut payload = json!({ "title": title });
                if let Some(folder) = params
                    .get("folder_token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    payload["folder_token"] = json!(folder);
                }
                let response = self
                    .http
                    .post(format!("{}{DOCX_CREATE_PATH}", self.config.domain_str()))
                    .bearer_auth(token.as_str())
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|_| RestError::Network)?;
                let data: Value = parse_api(response).await?;
                Ok(data)
            }
            "calendar_list" => {
                let page_size = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 100);
                let url = if let Some(cal_id) = params
                    .get("calendar_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    validate_path_segment(cal_id)?;
                    format!(
                        "{}/open-apis/calendar/v4/calendars/{cal_id}/events?page_size={page_size}",
                        self.config.domain_str()
                    )
                } else {
                    format!(
                        "{}{CALENDARS_LIST_PATH}?page_size={page_size}",
                        self.config.domain_str()
                    )
                };
                let response = self
                    .http
                    .get(url)
                    .bearer_auth(token.as_str())
                    .send()
                    .await
                    .map_err(|_| RestError::Network)?;
                let data: Value = parse_api(response).await?;
                Ok(data)
            }
            other => Err(RestError::InvalidInput(format!("unknown action `{other}`"))),
        }
    }

    pub async fn send_text(
        &self,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), RestError> {
        let targets = parse_feishu_targets(chat_id)?;
        let token = self.bearer_token().await?;
        let content =
            serde_json::to_string(&json!({ "text": text })).map_err(|_| RestError::Malformed)?;

        let mut sent_ids = Vec::with_capacity(targets.len());
        for (idx, target) in targets.iter().enumerate() {
            let (url, payload) = if idx == 0
                && targets.len() == 1
                && let Some(parent_id) = reply_to.filter(|id| !id.is_empty())
            {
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
                match target {
                    FeishuTarget::User(open_id) => (
                        format!("{}{SEND_MESSAGE_USER_PATH}", self.config.domain_str()),
                        json!({
                            "receive_id": open_id,
                            "msg_type": "text",
                            "content": content,
                        }),
                    ),
                    FeishuTarget::Chat(cid) => (
                        format!("{}{SEND_MESSAGE_CHAT_PATH}", self.config.domain_str()),
                        json!({
                            "receive_id": cid,
                            "msg_type": "text",
                            "content": content,
                        }),
                    ),
                }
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
            sent_ids.push(data.message_id);
        }
        Ok((sent_ids.join(","), now_unix_ms()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeishuTarget {
    User(String),
    Chat(String),
}

pub fn parse_feishu_targets(raw: &str) -> Result<Vec<FeishuTarget>, RestError> {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix("multi:").unwrap_or(trimmed);
    let parts: Vec<&str> = body
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 32 {
        return Err(RestError::InvalidInput("invalid Feishu target(s)".into()));
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        if part.len() > 512 {
            return Err(RestError::InvalidInput(
                "target exceeds length limit".into(),
            ));
        }
        if let Some(open_id) = part.strip_prefix("user:") {
            validate_path_segment(open_id)?;
            out.push(FeishuTarget::User(open_id.to_owned()));
        } else if let Some(cid) = part
            .strip_prefix("group:")
            .or_else(|| part.strip_prefix("chat:"))
        {
            validate_path_segment(cid)?;
            out.push(FeishuTarget::Chat(cid.to_owned()));
        } else {
            validate_path_segment(part)?;
            out.push(FeishuTarget::Chat(part.to_owned()));
        }
    }
    Ok(out)
}

fn extract_feishu_text(raw_content: &str, msg_type: Option<&str>) -> String {
    normalize_feishu_content(raw_content, msg_type)
}

fn matches_query(name: &str, id: &str, handle: Option<&str>, needle: Option<&str>) -> bool {
    match needle {
        Some(q) if !q.is_empty() => {
            name.to_ascii_lowercase().contains(q)
                || id.to_ascii_lowercase().contains(q)
                || handle.is_some_and(|h| h.to_ascii_lowercase().contains(q))
        }
        _ => true,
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
