use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::{CHANNEL_ID, DingTalkConfig};

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const OAUTH_TOKEN_PATH: &str = "/v1.0/oauth2/accessToken";
const OTO_SEND_PATH: &str = "/v1.0/robot/oToMessages/batchSend";
const GROUP_SEND_PATH: &str = "/v1.0/robot/groupMessages/send";
const CONVERSATIONS_LIST_PATH: &str = "/v1.0/im/conversations";
const CONTACTS_LIST_PATH: &str = "/v1.0/contact/users";
const WORKFLOW_INSTANCES_PATH: &str = "/v1.0/workflow/processes/instanceIds/query";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    User(String),
    Group(String),
}

/// DingTalk uses different Robot OpenAPI endpoints for 1:1 vs group messages.
/// Require an explicit `user:` or `group:` prefix so a raw id is never routed
/// to the wrong API.
pub fn parse_destination(conversation_id: &str) -> Result<Destination, RestError> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        RestError::InvalidInput(
            "dingtalk conversation_id must start with `user:` or `group:`".into(),
        )
    })?;
    if id.is_empty() || id.contains(':') || id.len() > 512 {
        return Err(RestError::InvalidInput(
            "dingtalk conversation_id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => Ok(Destination::User(id.to_string())),
        "group" => Ok(Destination::Group(id.to_string())),
        _ => Err(RestError::InvalidInput(
            "dingtalk conversation_id must start with `user:` or `group:`".into(),
        )),
    }
}

/// Parses single (`user:<id>`, `group:<id>`) or multi-target
/// (`multi:user:u1,user:u2,group:g1` or `user:u1,user:u2`).
pub fn parse_destinations(conversation_id: &str) -> Result<Vec<Destination>, RestError> {
    let trimmed = conversation_id.trim();
    let body = trimmed.strip_prefix("multi:").unwrap_or(trimmed);
    let parts: Vec<&str> = body
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 32 {
        return Err(RestError::InvalidInput(
            "dingtalk requires 1..=32 destinations".into(),
        ));
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        out.push(parse_destination(part)?);
    }
    Ok(out)
}

#[derive(Debug, thiserror::Error)]
pub enum RestError {
    #[error("dingtalk network error")]
    Network,
    #[error("dingtalk HTTP status {0}")]
    Http(u16),
    #[error("dingtalk API error: {0}")]
    Api(String),
    #[error("dingtalk response was malformed")]
    Malformed,
    #[error("dingtalk response exceeded size limit")]
    ResponseTooLarge,
    #[error("dingtalk invalid input: {0}")]
    InvalidInput(String),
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

struct CachedToken {
    token: Zeroizing<String>,
    expires_at: u64,
}

pub struct DingTalkRestClient {
    config: DingTalkConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
}

impl DingTalkRestClient {
    pub fn new(config: DingTalkConfig) -> Result<Self, RestError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(concat!("emo-plugin-dingtalk/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| RestError::Network)?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
        })
    }

    pub async fn clear_secrets(&self) {
        *self.token.lock().await = None;
    }

    async fn access_token(&self) -> Result<Zeroizing<String>, RestError> {
        let mut guard = self.token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + 60
        {
            return Ok(cached.token.clone());
        }

        let response = self
            .http
            .post(format!("{}{OAUTH_TOKEN_PATH}", self.config.api_base_str()))
            .json(&json!({
                "appKey": self.config.client_id,
                "appSecret": self.config.client_secret.as_str(),
            }))
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        if !status.is_success() {
            return Err(RestError::Http(status.as_u16()));
        }
        let body: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
        if body.access_token.is_empty() {
            return Err(RestError::Malformed);
        }
        let expires_at = now + body.expire_in.max(120);
        let z = Zeroizing::new(body.access_token);
        *guard = Some(CachedToken {
            token: z.clone(),
            expires_at,
        });
        Ok(z)
    }

    async fn bearer_token(&self) -> Result<Zeroizing<String>, RestError> {
        if let Some(ref user_tok) = self.config.user_access_token {
            return Ok(user_tok.clone());
        }
        self.access_token().await
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, RestError> {
        let token = self.bearer_token().await?;
        let max = limit.unwrap_or(50).clamp(1, 100);
        let response = self
            .http
            .get(format!(
                "{}{CONVERSATIONS_LIST_PATH}?limit={max}",
                self.config.api_base_str()
            ))
            .header("x-acs-dingtalk-access-token", token.as_str())
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let body = parse_dt_json(response).await?;
        let items = body
            .get("conversations")
            .or_else(|| body.get("items"))
            .or_else(|| body.get("list"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(raw_id) = item
                .get("openConversationId")
                .or_else(|| item.get("conversationId"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let is_dm = item
                .get("conversationType")
                .and_then(Value::as_str)
                .is_some_and(|t| t == "1" || t.eq_ignore_ascii_case("direct"));
            let conv_id = if raw_id.starts_with("user:") || raw_id.starts_with("group:") {
                raw_id.to_owned()
            } else if is_dm {
                format!("user:{raw_id}")
            } else {
                format!("group:{raw_id}")
            };
            let title = item
                .get("title")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&conv_id)
                .to_owned();
            let unread_count = item
                .get("unreadCount")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            out.push(PluginConversation {
                conversation_id: conv_id,
                title,
                kind: if is_dm {
                    PluginConversationKind::Direct
                } else {
                    PluginConversationKind::Group
                },
                unread_count,
                last_activity_ms: item.get("lastActivityMs").and_then(Value::as_i64),
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        }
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

        if let Ok(response) = self
            .http
            .get(format!(
                "{}{CONTACTS_LIST_PATH}?limit={max}",
                self.config.api_base_str()
            ))
            .header("x-acs-dingtalk-access-token", token.as_str())
            .send()
            .await
            && let Ok(body) = parse_dt_json(response).await
            && let Some(items) = body
                .get("users")
                .or_else(|| body.get("items"))
                .and_then(Value::as_array)
        {
            for u in items {
                let Some(uid) = u
                    .get("userId")
                    .or_else(|| u.get("staffId"))
                    .or_else(|| u.get("unionId"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let cid = format!("user:{uid}");
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let name = u
                    .get("name")
                    .or_else(|| u.get("nick"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(uid)
                    .to_owned();
                let handle = u
                    .get("email")
                    .or_else(|| u.get("mobile"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if matches_query(&name, &cid, handle.as_deref(), needle.as_deref()) {
                    out.push(PluginContact {
                        contact_id: cid,
                        display_name: name,
                        kind: PluginContactKind::Friend,
                        handle,
                        avatar: None,
                    });
                }
                if out.len() >= max {
                    return Ok(out);
                }
            }
        }

        if let Ok(convs) = self.list_conversations(Some(max)).await {
            for cv in convs {
                if !seen.insert(cv.conversation_id.clone()) {
                    continue;
                }
                let kind = match cv.kind {
                    PluginConversationKind::Direct => PluginContactKind::Friend,
                    _ => PluginContactKind::Group,
                };
                if matches_query(&cv.title, &cv.conversation_id, None, needle.as_deref()) {
                    out.push(PluginContact {
                        contact_id: cv.conversation_id,
                        display_name: cv.title,
                        kind,
                        handle: None,
                        avatar: cv.avatar,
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
        let dest = parse_destination(conversation_id)?;
        let raw_id = match &dest {
            Destination::User(id) | Destination::Group(id) => id.as_str(),
        };
        validate_path_segment(raw_id)?;
        let token = self.bearer_token().await?;
        let max = limit.unwrap_or(20).clamp(1, 100);
        let response = self
            .http
            .get(format!(
                "{}{CONVERSATIONS_LIST_PATH}/{raw_id}/messages?limit={max}",
                self.config.api_base_str()
            ))
            .header("x-acs-dingtalk-access-token", token.as_str())
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let body = parse_dt_json(response).await?;
        let items = body
            .get("messages")
            .or_else(|| body.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for (idx, item) in items.into_iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.pointer("/content/text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let msg_id = item
                .get("msgId")
                .or_else(|| item.get("messageId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("dt_msg_{}", idx + 1));
            let sender = item
                .get("senderId")
                .or_else(|| item.get("senderStaffId"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let ts = item
                .get("createAt")
                .or_else(|| item.get("timestampMs"))
                .and_then(Value::as_i64)
                .unwrap_or_else(now_unix_ms);
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: msg_id,
                timestamp_ms: ts,
                sender_hash: hash_sender(sender),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: None,
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                out.push(MessageView {
                    seq: (idx + 1) as u64,
                    envelope: env,
                    text: Some(text.to_owned()),
                });
            }
        }
        Ok(out)
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, RestError> {
        let token = self.bearer_token().await?;
        match action {
            "todo_create" => {
                let subject = params
                    .get("subject")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        RestError::InvalidInput("todo_create requires subject".into())
                    })?;
                let union_id = params
                    .get("union_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or(self.config.union_id.as_deref())
                    .unwrap_or("me");
                validate_path_segment(union_id)?;
                let mut payload = json!({ "subject": subject });
                if let Some(desc) = params
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    payload["description"] = json!(desc);
                }
                if let Some(due) = params.get("due_time_ms").and_then(Value::as_i64) {
                    payload["dueTime"] = json!(due);
                }
                let response = self
                    .http
                    .post(format!(
                        "{}/v1.0/todo/users/{union_id}/tasks",
                        self.config.api_base_str()
                    ))
                    .header("x-acs-dingtalk-access-token", token.as_str())
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|_| RestError::Network)?;
                parse_dt_json(response).await
            }
            "approval_list" => {
                let max_results = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 50);
                let mut payload = json!({ "maxResults": max_results });
                if let Some(code) = params
                    .get("process_code")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    payload["processCode"] = json!(code);
                }
                let response = self
                    .http
                    .post(format!(
                        "{}{WORKFLOW_INSTANCES_PATH}",
                        self.config.api_base_str()
                    ))
                    .header("x-acs-dingtalk-access-token", token.as_str())
                    .json(&payload)
                    .send()
                    .await
                    .map_err(|_| RestError::Network)?;
                parse_dt_json(response).await
            }
            other => Err(RestError::InvalidInput(format!("unknown action `{other}`"))),
        }
    }

    pub async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), RestError> {
        let destinations = parse_destinations(conversation_id)?;
        let token = self.bearer_token().await?;
        let msg_param =
            serde_json::to_string(&json!({ "content": text })).map_err(|_| RestError::Malformed)?;

        // Batch all user destinations into DingTalk's official `oToMessages/batchSend`
        // and send each group destination to `groupMessages/send`.
        let mut user_ids = Vec::new();
        let mut group_ids = Vec::new();
        for dest in destinations {
            match dest {
                Destination::User(u) => user_ids.push(u),
                Destination::Group(g) => group_ids.push(g),
            }
        }

        let mut sent_ids = Vec::new();
        let ts = now_unix_ms();

        if !user_ids.is_empty() {
            let payload = json!({
                "robotCode": self.config.robot_code,
                "userIds": user_ids,
                "msgKey": "sampleText",
                "msgParam": msg_param,
            });
            let response = self
                .http
                .post(format!("{}{OTO_SEND_PATH}", self.config.api_base_str()))
                .header("x-acs-dingtalk-access-token", token.as_str())
                .json(&payload)
                .send()
                .await
                .map_err(|_| RestError::Network)?;
            let body = parse_dt_json(response).await?;
            let id = body
                .get("processQueryKey")
                .or_else(|| body.get("taskId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("dingtalk-sent-{ts}"));
            sent_ids.push(id);
        }

        for open_conversation_id in group_ids {
            let payload = json!({
                "robotCode": self.config.robot_code,
                "openConversationId": open_conversation_id,
                "msgKey": "sampleText",
                "msgParam": msg_param,
            });
            let response = self
                .http
                .post(format!("{}{GROUP_SEND_PATH}", self.config.api_base_str()))
                .header("x-acs-dingtalk-access-token", token.as_str())
                .json(&payload)
                .send()
                .await
                .map_err(|_| RestError::Network)?;
            let body = parse_dt_json(response).await?;
            let id = body
                .get("processQueryKey")
                .or_else(|| body.get("taskId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("dingtalk-sent-{ts}"));
            sent_ids.push(id);
        }

        Ok((sent_ids.join(","), ts))
    }
}

async fn parse_dt_json(response: reqwest::Response) -> Result<Value, RestError> {
    let status = response.status();
    let bytes = read_limited(response).await?;
    if !status.is_success() {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && let Some(code) = val.get("code").and_then(Value::as_str)
        {
            return Err(RestError::Api(code.to_string()));
        }
        return Err(RestError::Http(status.as_u16()));
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
    if let Some(code) = body
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty() && *c != "0")
    {
        return Err(RestError::Api(code.to_string()));
    }
    Ok(body)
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
            "invalid DingTalk path identifier".into(),
        ));
    }
    Ok(())
}

fn hash_sender(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_parser_requires_explicit_prefix() {
        assert_eq!(
            parse_destination("user:staff_1").unwrap(),
            Destination::User("staff_1".into())
        );
        assert_eq!(
            parse_destination("group:cid_abc").unwrap(),
            Destination::Group("cid_abc".into())
        );
        assert!(parse_destination("staff_1").is_err());
        assert!(parse_destination("user:").is_err());
        assert!(parse_destination("other:abc").is_err());
        assert!(parse_destination("user:a:b").is_err());
    }
}
