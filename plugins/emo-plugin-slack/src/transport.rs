use std::collections::HashSet;
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde_json::{Value, json};

use crate::config::SlackConfig;
use crate::gateway::{http_error, safe_api_code};
use crate::protocol::{CHANNEL_ID, hash_sender, now_unix_ms};

pub const MAX_TEXT_BYTES: usize = 40_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Channel(String),
    Dm(String),
    User(String),
}

impl Destination {
    pub fn as_slack_id(&self) -> &str {
        match self {
            Self::Channel(id) | Self::Dm(id) | Self::User(id) => id,
        }
    }

    pub fn canonical_id(&self) -> String {
        match self {
            Self::Channel(id) => format!("channel:{id}"),
            Self::Dm(id) => format!("dm:{id}"),
            Self::User(id) => format!("user:{id}"),
        }
    }
}

/// Only explicit IDs are accepted; names, URLs, and arbitrary handles are rejected.
pub fn parse_destination(value: &str) -> Result<Destination, String> {
    let (kind, id) = value.trim().split_once(':').ok_or_else(|| {
        "Slack destination must be channel:<id>, dm:<id>, or user:<id>".to_owned()
    })?;
    if !matches!(kind, "channel" | "dm" | "user")
        || id.len() < 2
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        || (kind == "dm" && !id.starts_with('D'))
        || (kind == "user" && !id.starts_with('U') && !id.starts_with('W'))
    {
        return Err(
            "Slack destination must be channel:<id>, dm:<app_dm_id>, or user:<user_id>".to_owned(),
        );
    }
    Ok(match kind {
        "channel" => Destination::Channel(id.to_owned()),
        "dm" => Destination::Dm(id.to_owned()),
        _ => Destination::User(id.to_owned()),
    })
}

/// Parses single (`channel:C...`, `dm:D...`, `user:U...`) or multi-target
/// (`multi:channel:C1,dm:D2` or `channel:C1,dm:D2`).
pub fn parse_destinations(value: &str) -> Result<Vec<Destination>, String> {
    let trimmed = value.trim();
    let body = trimmed.strip_prefix("multi:").unwrap_or(trimmed);
    let parts: Vec<&str> = body
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() || parts.len() > 32 {
        return Err("Slack requires 1..=32 destinations".to_owned());
    }
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        out.push(parse_destination(part)?);
    }
    Ok(out)
}

pub fn valid_ts(value: &str) -> bool {
    let Some((secs, micros)) = value.split_once('.') else {
        return false;
    };
    !secs.is_empty()
        && secs.len() <= 16
        && secs.bytes().all(|b| b.is_ascii_digit())
        && !micros.is_empty()
        && micros.len() <= 9
        && micros.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone)]
pub struct HttpTransport {
    config: SlackConfig,
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new(config: SlackConfig) -> Result<Self, String> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo-plugin-slack/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(http_error)?;
        Ok(Self { config, client })
    }

    async fn get_api(&self, method_and_query: &str) -> Result<Value, String> {
        let url = format!("{}/{method_and_query}", self.config.api_base());
        let response = self
            .client
            .get(&url)
            .bearer_auth(self.config.api_token())
            .send()
            .await
            .map_err(|e| format!("Slack GET failed: {}", http_error(e)))?;
        if !response.status().is_success() {
            return Err(format!(
                "Slack API returned HTTP status {}",
                response.status().as_u16()
            ));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("Slack response was invalid: {}", http_error(e)))?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = safe_api_code(body.get("error").and_then(Value::as_str));
            return Err(format!("Slack API failed ({code})"));
        }
        Ok(body)
    }

    async fn post_api(&self, method: &str, payload: &Value) -> Result<Value, String> {
        let url = format!("{}/{method}", self.config.api_base());
        let response = self
            .client
            .post(&url)
            .bearer_auth(self.config.api_token())
            .json(payload)
            .send()
            .await
            .map_err(|e| format!("Slack {method} failed: {}", http_error(e)))?;
        if !response.status().is_success() {
            return Err(format!(
                "Slack {method} returned HTTP status {}",
                response.status().as_u16()
            ));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("Slack response was invalid: {}", http_error(e)))?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = safe_api_code(body.get("error").and_then(Value::as_str));
            return Err(format!("Slack {method} failed ({code})"));
        }
        Ok(body)
    }

    async fn resolve_channel_id(&self, dest: &Destination) -> Result<String, String> {
        match dest {
            Destination::Channel(id) | Destination::Dm(id) => Ok(id.clone()),
            Destination::User(user_id) => {
                let body = self
                    .post_api("conversations.open", &json!({ "users": user_id }))
                    .await?;
                body.pointer("/channel/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| "Slack conversations.open omitted channel id".to_owned())
            }
        }
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let max = limit.unwrap_or(50).clamp(1, 200);
        let body = self
            .get_api(&format!(
                "conversations.list?types=public_channel,private_channel,mpim,im&limit={max}"
            ))
            .await?;
        let channels = body
            .get("channels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            let Some(id) = ch.get("id").and_then(Value::as_str) else {
                continue;
            };
            let is_im =
                ch.get("is_im").and_then(Value::as_bool) == Some(true) || id.starts_with('D');
            let is_mpim = ch.get("is_mpim").and_then(Value::as_bool) == Some(true);
            let is_private = ch.get("is_private").and_then(Value::as_bool) == Some(true);
            let conv_id = if is_im {
                format!("dm:{id}")
            } else {
                format!("channel:{id}")
            };
            let title = ch
                .get("name")
                .or_else(|| ch.get("user"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            let kind = if is_im {
                PluginConversationKind::Direct
            } else if is_mpim || is_private {
                PluginConversationKind::Group
            } else {
                PluginConversationKind::Channel
            };
            let unread_count = ch
                .get("unread_count_display")
                .or_else(|| ch.get("unread_count"))
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            out.push(PluginConversation {
                conversation_id: conv_id,
                title,
                kind,
                unread_count,
                last_activity_ms: None,
            });
        }
        Ok(out)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let max = limit.unwrap_or(100).clamp(1, 200);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(body) = self.get_api(&format!("users.list?limit={max}")).await
            && let Some(members) = body.get("members").and_then(Value::as_array)
        {
            for m in members {
                if m.get("deleted").and_then(Value::as_bool) == Some(true)
                    || m.get("is_bot").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let Some(uid) = m.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let cid = format!("user:{uid}");
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let name = m
                    .get("real_name")
                    .or_else(|| m.pointer("/profile/display_name"))
                    .or_else(|| m.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(uid)
                    .to_owned();
                let handle = m
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|u| format!("@{u}"));
                if matches_query(&name, &cid, handle.as_deref(), needle.as_deref()) {
                    out.push(PluginContact {
                        contact_id: cid,
                        display_name: name,
                        kind: PluginContactKind::Friend,
                        handle,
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
    ) -> Result<Vec<MessageView>, String> {
        let dest = parse_destination(conversation_id)?;
        let channel_id = self.resolve_channel_id(&dest).await?;
        let max = limit.unwrap_or(20).clamp(1, 100);
        let body = self
            .get_api(&format!(
                "conversations.history?channel={channel_id}&limit={max}"
            ))
            .await?;
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for (idx, msg) in messages.into_iter().enumerate() {
            let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let ts = msg.get("ts").and_then(Value::as_str).unwrap_or("0.000000");
            let sender = msg
                .get("user")
                .or_else(|| msg.get("bot_id"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let ts_ms = ts
                .split_once('.')
                .and_then(|(s, _)| s.parse::<i64>().ok())
                .and_then(|s| s.checked_mul(1_000))
                .unwrap_or_else(now_unix_ms);
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: ts.to_owned(),
                timestamp_ms: ts_ms,
                sender_hash: hash_sender(sender),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: msg
                    .get("thread_ts")
                    .and_then(Value::as_str)
                    .filter(|t| *t != ts)
                    .map(str::to_owned),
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

    pub async fn send_text_multi(
        &self,
        destinations: &[Destination],
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        let mut sent = Vec::with_capacity(destinations.len());
        for (idx, dest) in destinations.iter().enumerate() {
            let reply = if idx == 0 && destinations.len() == 1 {
                thread_ts
            } else {
                None
            };
            let resolved_id = self.resolve_channel_id(dest).await?;
            let resolved_dest = if resolved_id.starts_with('D') {
                Destination::Dm(resolved_id)
            } else {
                Destination::Channel(resolved_id)
            };
            let ts = self.send_text(resolved_dest, text, reply).await?;
            sent.push(ts);
        }
        Ok(sent.join(","))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "reaction_add" => {
                let raw_ch = params
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "reaction_add requires channel".to_owned())?;
                let channel = strip_slack_prefix(raw_ch);
                let timestamp = params
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .filter(|s| valid_ts(s))
                    .ok_or_else(|| "reaction_add requires valid Slack timestamp".to_owned())?;
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().trim_matches(':'))
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "reaction_add requires emoji name".to_owned())?;
                self.post_api(
                    "reactions.add",
                    &json!({ "channel": channel, "timestamp": timestamp, "name": name }),
                )
                .await
            }
            "thread_reply" => {
                let conv = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "thread_reply requires conversation_id".to_owned())?;
                let thread_ts = params
                    .get("thread_ts")
                    .and_then(Value::as_str)
                    .filter(|s| valid_ts(s))
                    .ok_or_else(|| "thread_reply requires valid thread_ts".to_owned())?;
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "thread_reply requires non-empty text".to_owned())?;
                let dest = parse_destination(conv)?;
                let ch = self.resolve_channel_id(&dest).await?;
                let ts = self
                    .send_text(
                        if ch.starts_with('D') {
                            Destination::Dm(ch)
                        } else {
                            Destination::Channel(ch)
                        },
                        text,
                        Some(thread_ts),
                    )
                    .await?;
                Ok(json!({ "ts": ts, "thread_ts": thread_ts }))
            }
            "channel_members" => {
                let raw_ch = params
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "channel_members requires channel".to_owned())?;
                let channel = strip_slack_prefix(raw_ch);
                if !channel
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    return Err("invalid Slack channel id".to_owned());
                }
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 500);
                self.get_api(&format!(
                    "conversations.members?channel={channel}&limit={limit}"
                ))
                .await
            }
            other => Err(format!("unknown action `{other}`")),
        }
    }

    pub async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        if text.is_empty() {
            return Err("Slack text is empty".to_owned());
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err("Slack text exceeds the 40000-byte adapter limit".to_owned());
        }
        if thread_ts.is_some_and(|ts| !valid_ts(ts)) {
            return Err("Slack thread timestamp is invalid".to_owned());
        }

        let url = format!("{}/chat.postMessage", self.config.api_base());
        let mut attempts = 0;
        loop {
            let mut payload = json!({
                "channel": destination.as_slack_id(),
                "text": text,
            });
            if let Some(ts) = thread_ts {
                payload["thread_ts"] = json!(ts);
            }

            let response = self
                .client
                .post(&url)
                .bearer_auth(self.config.api_token())
                .json(&payload)
                .send()
                .await
                .map_err(|error| format!("Slack chat.postMessage failed: {}", http_error(error)))?;

            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(1)
                    .min(30);
                if attempts >= 1 {
                    return Err("Slack chat.postMessage rate limit persisted".to_owned());
                }
                tokio::time::sleep(Duration::from_secs(retry_after)).await;
                attempts += 1;
                continue;
            }
            if !response.status().is_success() {
                return Err(format!(
                    "Slack chat.postMessage returned HTTP status {}",
                    response.status().as_u16()
                ));
            }
            let body: Value = response
                .json()
                .await
                .map_err(|error| format!("Slack response was invalid: {}", http_error(error)))?;
            if body.get("ok").and_then(Value::as_bool) != Some(true) {
                let code = safe_api_code(body.get("error").and_then(Value::as_str));
                return Err(format!("Slack chat.postMessage failed ({code})"));
            }
            let ts = body
                .get("ts")
                .and_then(Value::as_str)
                .filter(|ts| valid_ts(ts))
                .ok_or_else(|| "Slack chat.postMessage omitted valid ts".to_owned())?;
            return Ok(ts.to_owned());
        }
    }
}

fn strip_slack_prefix(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("channel:")
        .or_else(|| raw.trim().strip_prefix("dm:"))
        .unwrap_or(raw.trim())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_destinations_fail_closed() {
        assert_eq!(
            parse_destination("channel:C12345").unwrap(),
            Destination::Channel("C12345".into())
        );
        assert_eq!(
            parse_destination("dm:D12345").unwrap(),
            Destination::Dm("D12345".into())
        );
        assert_eq!(
            parse_destination("user:U12345").unwrap(),
            Destination::User("U12345".into())
        );
        assert_eq!(
            parse_destinations("multi:channel:C123,dm:D456,user:U789").unwrap(),
            vec![
                Destination::Channel("C123".into()),
                Destination::Dm("D456".into()),
                Destination::User("U789".into()),
            ]
        );
        assert!(parse_destination("dm:C12345").is_err());
        assert!(parse_destination("#general").is_err());
        assert!(parse_destination("channel:C123/evil").is_err());
    }

    #[test]
    fn validates_slack_timestamps() {
        assert!(valid_ts("1700000000.123456"));
        assert!(!valid_ts("1700000000"));
        assert!(!valid_ts("bad.ts"));
    }
}
