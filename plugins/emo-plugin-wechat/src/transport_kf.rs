use std::sync::Mutex;
use std::time::{Duration, Instant};

use emo_proto::{Envelope, MessageKind};
use rand::Rng;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::config::{CHANNEL_ID, KfTransportConfig};
use crate::transport_default::{
    DedupRing, InboundItem, TransportError, hash_sender, now_unix_ms, read_limited,
};

pub const TOKEN_PATH: &str = "/cgi-bin/gettoken";
pub const SYNC_MSG_PATH: &str = "/cgi-bin/kf/sync_msg";
pub const SEND_MSG_PATH: &str = "/cgi-bin/kf/send_msg";

pub const SYNC_LIMIT: usize = 100;
pub const MAX_MSGID_BYTES: usize = 32;
pub const MAX_TEXT_BYTES: usize = 2_048;
const TOKEN_TTL: Duration = Duration::from_secs(7_000);
const TOKEN_RENEW_MARGIN: Duration = Duration::from_secs(300);

const ERRCODE_INVALID_TOKEN: i64 = 40_014;
const ERRCODE_EXPIRED_TOKEN: i64 = 42_001;
const ERRCODE_INVALID_CORPSECRET: i64 = 40_001;

struct CachedToken {
    value: Zeroizing<String>,
    expires_at: Instant,
}

pub struct KfWeChatTransport {
    client: reqwest::Client,
    config: KfTransportConfig,
    corp_secret: Mutex<Zeroizing<String>>,
    callback_token: Mutex<Zeroizing<String>>,
    cached_token: Mutex<Option<CachedToken>>,
    dedup: Mutex<DedupRing>,
}

impl KfWeChatTransport {
    pub fn new(config: KfTransportConfig) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(concat!("emo-plugin-wechat/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| TransportError::Network)?;
        let corp_secret = config.corp_secret.clone();
        let callback_token = config.callback_token.clone();
        Ok(Self {
            client,
            config,
            corp_secret: Mutex::new(corp_secret),
            callback_token: Mutex::new(callback_token),
            cached_token: Mutex::new(None),
            dedup: Mutex::new(DedupRing::default()),
        })
    }

    pub fn poll_interval(&self) -> Duration {
        self.config.poll_interval
    }

    pub fn clear_secrets(&self) {
        if let Ok(mut s) = self.corp_secret.lock() {
            *s = Zeroizing::new(String::new());
        }
        if let Ok(mut t) = self.callback_token.lock() {
            *t = Zeroizing::new(String::new());
        }
        if let Ok(mut c) = self.cached_token.lock() {
            *c = None;
        }
    }

    fn invalidate_token(&self) {
        if let Ok(mut c) = self.cached_token.lock() {
            *c = None;
        }
    }

    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
        {
            let guard = self
                .cached_token
                .lock()
                .map_err(|_| TransportError::Revoked)?;
            if let Some(cached) = guard.as_ref()
                && cached.expires_at > Instant::now() + TOKEN_RENEW_MARGIN
            {
                return Ok(cached.value.clone());
            }
        }
        let corp_secret = self
            .corp_secret
            .lock()
            .map_err(|_| TransportError::Revoked)?
            .clone();
        if corp_secret.is_empty() {
            return Err(TransportError::Revoked);
        }
        let mut url = self
            .config
            .api_base
            .join(TOKEN_PATH)
            .map_err(|_| TransportError::Malformed)?;
        url.query_pairs_mut()
            .append_pair("corpid", &self.config.corp_id)
            .append_pair("corpsecret", corp_secret.as_str());

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(TransportError::Unauthorized);
        }
        if !status.is_success() {
            return Err(TransportError::Http(status.as_u16()));
        }
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| TransportError::Malformed)?;
        let errcode = value.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
        if errcode != 0 {
            return Err(match errcode {
                ERRCODE_INVALID_CORPSECRET => TransportError::Unauthorized,
                code => TransportError::Application(code),
            });
        }
        let token = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty() && t.len() <= 4_096)
            .ok_or(TransportError::Malformed)?;
        let expires_in = value
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(Duration::from_secs)
            .unwrap_or(TOKEN_TTL)
            .min(TOKEN_TTL);
        let token = Zeroizing::new(token.to_string());
        if let Ok(mut guard) = self.cached_token.lock() {
            *guard = Some(CachedToken {
                value: token.clone(),
                expires_at: Instant::now() + expires_in,
            });
        }
        Ok(token)
    }

    async fn post_kf(&self, path: &str, payload: &Value) -> Result<Value, TransportError> {
        let mut refreshed = false;
        loop {
            let token = self.access_token().await?;
            let mut url = self
                .config
                .api_base
                .join(path)
                .map_err(|_| TransportError::Malformed)?;
            url.query_pairs_mut()
                .append_pair("access_token", token.as_str());
            let response = self
                .client
                .post(url)
                .json(payload)
                .send()
                .await
                .map_err(|_| TransportError::Network)?;
            let status = response.status();
            let bytes = read_limited(response).await?;
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(TransportError::Unauthorized);
            }
            if !status.is_success() {
                return Err(TransportError::Http(status.as_u16()));
            }
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| TransportError::Malformed)?;
            let errcode = value.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
            if errcode == 0 {
                return Ok(value);
            }
            if (errcode == ERRCODE_INVALID_TOKEN || errcode == ERRCODE_EXPIRED_TOKEN) && !refreshed
            {
                self.invalidate_token();
                refreshed = true;
                continue;
            }
            return Err(match errcode {
                ERRCODE_INVALID_TOKEN | ERRCODE_EXPIRED_TOKEN | ERRCODE_INVALID_CORPSECRET => {
                    TransportError::Unauthorized
                }
                code => TransportError::Application(code),
            });
        }
    }

    pub async fn sync_once(
        &self,
        cursor: &mut Option<String>,
    ) -> Result<(Vec<InboundItem>, bool), TransportError> {
        let callback_token = self
            .callback_token
            .lock()
            .map_err(|_| TransportError::Revoked)?
            .clone();
        if callback_token.is_empty() {
            return Err(TransportError::Revoked);
        }

        let mut payload = json!({
            "token": callback_token.as_str(),
            "limit": SYNC_LIMIT,
            "voice_format": 0,
            "open_kfid": self.config.open_kfid,
        });
        if let Some(ref cur) = *cursor {
            payload["cursor"] = Value::String(cur.clone());
        }

        let value = self.post_kf(SYNC_MSG_PATH, &payload).await?;
        let msg_list = value
            .get("msg_list")
            .and_then(Value::as_array)
            .ok_or(TransportError::Malformed)?;

        if let Some(next_cursor) = value
            .get("next_cursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            *cursor = Some(next_cursor.to_string());
        }
        let has_more = value.get("has_more").and_then(Value::as_i64).unwrap_or(0) != 0;

        let mut inbound = Vec::new();
        for entry in msg_list {
            if let Some(item) = self.parse_kf_message(entry) {
                inbound.push(item);
            }
        }
        Ok((inbound, has_more))
    }

    fn parse_kf_message(&self, entry: &Value) -> Option<InboundItem> {
        // origin == 3 is an inbound WeChat customer message.
        if entry.get("origin").and_then(Value::as_i64) != Some(3) {
            return None;
        }
        if entry.get("msgtype").and_then(Value::as_str) != Some("text") {
            return None;
        }
        let msgid = entry
            .get("msgid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let external_userid = entry
            .get("external_userid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let text = entry
            .pointer("/text/content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;

        if let Ok(mut dedup) = self.dedup.lock()
            && !dedup.insert(msgid)
        {
            return None;
        }

        let timestamp_ms = entry
            .get("send_time")
            .and_then(Value::as_i64)
            .filter(|t| *t > 0)
            .map(|secs| secs.saturating_mul(1_000))
            .unwrap_or_else(now_unix_ms);

        let envelope = Envelope {
            source: CHANNEL_ID.to_string(),
            conversation_id: external_userid.to_string(),
            message_id: msgid.to_string(),
            timestamp_ms,
            sender_hash: hash_sender(external_userid),
            kind: MessageKind::Text,
            size: text.len(),
            reply_to: None,
            mentions: Vec::new(),
        };
        envelope.validate().ok()?;
        Some(InboundItem {
            envelope,
            text: text.to_string(),
        })
    }

    pub async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), TransportError> {
        if text.len() > MAX_TEXT_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        let msgid = generate_kf_msgid();
        if !valid_kf_msgid(&msgid) {
            return Err(TransportError::Malformed);
        }
        let payload = json!({
            "touser": conversation_id,
            "open_kfid": self.config.open_kfid,
            "msgid": msgid,
            "msgtype": "text",
            "text": { "content": text },
        });
        let value = self.post_kf(SEND_MSG_PATH, &payload).await?;
        let returned_id = value
            .get("msgid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&msgid)
            .to_string();
        Ok((returned_id, now_unix_ms()))
    }
}

pub fn valid_kf_msgid(msgid: &str) -> bool {
    !msgid.is_empty()
        && msgid.len() <= MAX_MSGID_BYTES
        && msgid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn generate_kf_msgid() -> String {
    let mut rng = rand::rng();
    let suffix: u64 = rng.random();
    let ts = (now_unix_ms() as u64) & 0xffff_ffff;
    format!("emo_{ts:08x}_{suffix:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_kf_msgid_satisfies_official_32_byte_bound() {
        let id = generate_kf_msgid();
        assert!(id.len() <= MAX_MSGID_BYTES);
        assert!(valid_kf_msgid(&id));
        assert!(!valid_kf_msgid(""));
        assert!(!valid_kf_msgid(&"a".repeat(33)));
        assert!(!valid_kf_msgid("bad/id"));
    }
}
