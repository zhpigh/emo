//! Official WeCom transport for WeChat Customer Service (微信客服).
//!
//! Three official calls are used:
//!
//! - `GET /cgi-bin/gettoken` mints an access token that is valid for 7200
//!   seconds. The token is cached in memory, never logged, never placed in an
//!   argument vector, and never written to disk.
//! - `POST /cgi-bin/kf/sync_msg` reads the messages and events of one
//!   customer-service account.
//! - `POST /cgi-bin/kf/send_msg` sends a text message to one chosen customer.
//!
//! Every error is sanitized: it carries a stable class and, where the
//! platform supplies one, an error code. It never carries a response body, a
//! customer identifier, a message body, or an access token.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use emo_core::EmoError;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::config::{API_HOST, SEND_MSG_PATH, SYNC_MSG_PATH, TOKEN_PATH, WeChatKfConfig};

/// Upper bound on a platform response body.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// The official limit on one outbound `msgid`, in bytes.
///
/// The official parameter documentation for `kf/send_msg` states: 「不多于 32
/// 字节 字符串取值范围（正则表达式）：`[0-9a-zA-Z_-]*`」 — at most 32 bytes,
/// and the charset `[0-9a-zA-Z_-]`. A longer value is refused by the platform
/// with `errcode 40058`, `errmsg "msgid exceed max length"`.
///
/// The limit is a **byte** length, and the charset is ASCII-only, so the byte
/// length and the character length are the same number here.
///
/// `msgid` is optional in the official request: when it is omitted the
/// platform generates one and returns it. This adapter supplies its own so it
/// can correlate the request, and it stays inside the official bound.
pub const MAX_MSGID_BYTES: usize = 32;
/// The official limit on one outbound `text.content`.
///
/// The official parameter documentation for `kf/send_msg` states: 「消息内容，
/// 最长不超过 2048 个字节，超出部分截断」 — at most 2048 bytes, and the
/// excess is **truncated**.
///
/// The limit is therefore exactly the official bound, with no headroom: a body
/// of 2048 bytes is delivered whole, and a longer one is refused locally
/// rather than truncated by the platform. Truncation would mean the body the
/// owner approved, the body the confirmation hash covers, and the body the
/// customer actually receives were three different bodies.
///
/// The limit counts UTF-8 **bytes**, so a Chinese character costs about three
/// of them.
pub const MAX_TEXT_BYTES: usize = 2048;
/// The official access token is valid for 7200 seconds. emo renews it early so
/// a send never races the expiry.
pub const TOKEN_TTL: Duration = Duration::from_secs(7200);
/// Renew the token this long before it expires.
const TOKEN_RENEW_MARGIN: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The official `sync_msg` limit is at most 1000 messages per call.
pub const SYNC_LIMIT: u32 = 1000;

/// The official error codes this adapter acts on.
pub mod errcode {
    /// The platform refused the request because the access token is missing or
    /// invalid.
    pub const INVALID_ACCESS_TOKEN: i64 = 40014;
    /// The platform refused the request because the access token expired.
    pub const EXPIRED_ACCESS_TOKEN: i64 = 42001;
    /// The official "too many messages for this customer" code.
    pub const MESSAGE_COUNT_LIMIT: i64 = 95001;
    /// The official "outside the allowed time window" code.
    pub const MESSAGE_TIME_LIMIT: i64 = 95002;
    /// The official "no customer message in the last 48 hours" code.
    pub const NO_CUSTOMER_MESSAGE_IN_WINDOW: i64 = 95024;
    /// The official "the msgid is longer than 32 bytes" code.
    pub const MSGID_TOO_LONG: i64 = 40058;
}

/// A sanitized transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The access token was refused. The cached token is dropped so the next
    /// attempt mints a new one.
    Unauthorized,
    /// The platform applied its per-API rate limit.
    RateLimited,
    /// The platform reported a specific error code.
    Api { code: i64 },
    /// The outbound text exceeded the official limit. The platform would
    /// truncate it silently, so emo refuses it locally instead.
    TextTooLong { size: usize, limit: usize },
    /// The response body was not the documented shape.
    Malformed,
    /// The response exceeded the safety limit.
    ResponseTooLarge,
    /// The request could not be completed, so the outcome is unknown.
    Network,
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => {
                formatter.write_str("WeChat Customer Service access token was refused")
            }
            Self::RateLimited => formatter.write_str("WeChat Customer Service rate limited"),
            Self::Api { code } => {
                write!(formatter, "WeChat Customer Service error code {code}")
            }
            Self::TextTooLong { size, limit } => {
                write!(
                    formatter,
                    "WeChat Customer Service text is {size} bytes; the official limit is {limit} bytes"
                )
            }
            Self::Malformed => formatter.write_str("invalid WeChat Customer Service response"),
            Self::ResponseTooLarge => formatter
                .write_str("WeChat Customer Service response exceeds the 1 MiB safety limit"),
            Self::Network => formatter
                .write_str("WeChat Customer Service transport error; the outcome is unknown"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for EmoError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Network => Self::DeliveryOutcomeUnknown,
            // A local refusal, not an unknown outcome: nothing was sent, so
            // the owner must not be told the delivery state is unknown.
            TransportError::TextTooLong { size, limit } => Self::MessageTooLarge { size, limit },
            error => Self::Channel(error.to_string()),
        }
    }
}

/// One message returned by the official `sync_msg` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedMessage {
    pub msgid: String,
    pub open_kfid: String,
    pub external_userid: String,
    pub send_time: i64,
    /// The official origin: 3 = customer, 4 = system event, 5 = human agent.
    pub origin: i64,
    pub servicer_userid: Option<String>,
    pub msgtype: String,
    /// The message content. Only `text` carries a body in this slice.
    pub text: Option<String>,
}

impl SyncedMessage {
    /// Whether the customer wrote this message.
    pub fn is_from_customer(&self) -> bool {
        self.origin == 3
    }

    /// Whether a human agent sent this message in the WeCom client.
    pub fn is_from_human_agent(&self) -> bool {
        self.origin == 5
    }
}

/// One page of messages returned by the official `sync_msg` endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncedPage {
    pub messages: Vec<SyncedMessage>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// The result of one official send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    pub msgid: String,
}

/// The official transport surface.
#[async_trait]
pub trait WeChatKfTransport: Send + Sync {
    /// Mint or reuse an access token.
    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError>;

    /// Read one page of messages and events.
    async fn sync_msg(
        &self,
        token: &str,
        cursor: Option<&str>,
        callback_token: &str,
        open_kfid: &str,
    ) -> Result<SyncedPage, TransportError>;

    /// Send one text message to one chosen customer.
    async fn send_msg(
        &self,
        token: &str,
        open_kfid: &str,
        external_userid: &str,
        msgid: &str,
        text: &str,
    ) -> Result<SendResult, TransportError>;
}

/// The production transport over the official HTTPS API.
pub struct HttpTransport {
    client: reqwest::Client,
    corp_id: String,
    corp_secret: Zeroizing<String>,
    cached_token: Mutex<Option<CachedToken>>,
}

struct CachedToken {
    value: Zeroizing<String>,
    expires_at: std::time::Instant,
}

impl HttpTransport {
    pub fn new(config: &WeChatKfConfig) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|_| TransportError::Network)?;
        Ok(Self {
            client,
            corp_id: config.corp_id().to_owned(),
            corp_secret: config.corp_secret().clone(),
            cached_token: Mutex::new(None),
        })
    }

    /// The official `gettoken` call. The secret travels in the query string
    /// because that is the documented official shape; the URL is never logged,
    /// never stored, and never placed in an error message.
    async fn mint_token(&self) -> Result<Zeroizing<String>, TransportError> {
        let url = format!(
            "https://{API_HOST}{TOKEN_PATH}?corpid={}&corpsecret={}",
            urlencode(&self.corp_id),
            urlencode(self.corp_secret.as_str()),
        );
        let response = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(TransportError::RateLimited);
        }
        let body = read_bounded(response).await?;
        let value: Value = serde_json::from_slice(&body).map_err(|_| TransportError::Malformed)?;
        let code = value.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            return Err(
                if code == errcode::INVALID_ACCESS_TOKEN || code == errcode::EXPIRED_ACCESS_TOKEN {
                    TransportError::Unauthorized
                } else {
                    TransportError::Api { code }
                },
            );
        }
        let token = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 4 * 1024)
            .ok_or(TransportError::Malformed)?;
        Ok(Zeroizing::new(token.to_owned()))
    }

    /// Send one official request and decode the documented envelope.
    async fn post(
        &self,
        path: &str,
        token: &str,
        payload: &Value,
    ) -> Result<Value, TransportError> {
        let url = format!("https://{API_HOST}{path}?access_token={token}");
        let response = self
            .client
            .post(&url)
            .json(payload)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(TransportError::RateLimited);
        }
        let body = read_bounded(response).await?;
        let value: Value = serde_json::from_slice(&body).map_err(|_| TransportError::Malformed)?;
        let code = value.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
        if code != 0 {
            return Err(match code {
                errcode::INVALID_ACCESS_TOKEN | errcode::EXPIRED_ACCESS_TOKEN => {
                    TransportError::Unauthorized
                }
                _ => TransportError::Api { code },
            });
        }
        Ok(value)
    }
}

#[async_trait]
impl WeChatKfTransport for HttpTransport {
    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
        {
            let cached = self.cached_token.lock().unwrap();
            if let Some(token) = cached.as_ref()
                && token.expires_at > std::time::Instant::now() + TOKEN_RENEW_MARGIN
            {
                return Ok(token.value.clone());
            }
        }
        let token = self.mint_token().await?;
        let expires_at = std::time::Instant::now() + TOKEN_TTL;
        *self.cached_token.lock().unwrap() = Some(CachedToken {
            value: token.clone(),
            expires_at,
        });
        Ok(token)
    }

    async fn sync_msg(
        &self,
        token: &str,
        cursor: Option<&str>,
        callback_token: &str,
        open_kfid: &str,
    ) -> Result<SyncedPage, TransportError> {
        let mut payload = json!({
            "token": callback_token,
            "limit": SYNC_LIMIT,
            "voice_format": 0,
            "open_kfid": open_kfid,
        });
        if let Some(cursor) = cursor {
            payload["cursor"] = Value::String(cursor.to_owned());
        }
        let value = self.post(SYNC_MSG_PATH, token, &payload).await?;
        let messages = value
            .get("msg_list")
            .and_then(Value::as_array)
            .ok_or(TransportError::Malformed)?
            .iter()
            .map(parse_synced_message)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SyncedPage {
            messages,
            next_cursor: value
                .get("next_cursor")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            has_more: value.get("has_more").and_then(Value::as_i64).unwrap_or(0) != 0,
        })
    }

    async fn send_msg(
        &self,
        token: &str,
        open_kfid: &str,
        external_userid: &str,
        msgid: &str,
        text: &str,
    ) -> Result<SendResult, TransportError> {
        // The official `msgid` bound is enforced locally, before the request.
        // The platform refuses a longer value with `errcode 40058`, so an
        // over-long identifier would fail every single outbound message.
        if !valid_msgid(msgid) {
            return Err(TransportError::Api {
                code: errcode::MSGID_TOO_LONG,
            });
        }
        // The official text bound is enforced locally, before the request.
        // The platform **silently truncates** an over-long body, so a send
        // that went out would deliver a different body than the one the
        // owner approved.
        if text.len() > MAX_TEXT_BYTES {
            return Err(TransportError::TextTooLong {
                size: text.len(),
                limit: MAX_TEXT_BYTES,
            });
        }
        let payload = json!({
            "touser": external_userid,
            "open_kfid": open_kfid,
            "msgid": msgid,
            "msgtype": "text",
            "text": { "content": text },
        });
        let value = self.post(SEND_MSG_PATH, token, &payload).await?;
        Ok(SendResult {
            msgid: value
                .get("msgid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(msgid)
                .to_owned(),
        })
    }
}

/// Whether one `msgid` satisfies the official bound.
///
/// The official limit is 32 bytes with the charset `[0-9a-zA-Z_-]`. A value
/// that breaks either rule would be refused by the platform with
/// `errcode 40058`.
pub fn valid_msgid(msgid: &str) -> bool {
    !msgid.is_empty()
        && msgid.len() <= MAX_MSGID_BYTES
        && msgid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// How far ahead of emo's clock a platform `send_time` may be.
///
/// The platform's clock may be slightly ahead of emo's, so the bound is
/// generous. It exists to stop an implausible value from becoming a
/// saturating window anchor.
pub const MAX_SEND_TIME_SKEW_SECONDS: i64 = 24 * 60 * 60;

/// Whether one platform `send_time` is usable as the official window anchor.
///
/// The official `send_time` is a Unix timestamp in **seconds**. It is the
/// instant the official 48-hour window is measured from, so a value that
/// cannot be a real timestamp must never reach the window check: an
/// implausibly large value would saturate the seconds-to-milliseconds
/// conversion and turn "now minus the last write" negative, which reads as
/// "the window is still open" — a fail-*open* direction on a platform hard
/// limit.
///
/// A value more than a day ahead of emo's clock is not a real timestamp and
/// is refused. The bound is generous because the platform's clock may be
/// slightly ahead of emo's.
///
/// An **old** timestamp is not refused. A message from last month is a
/// legitimate message that must still reach the AI; it is only the *reply*
/// that the 48-hour window refuses, and that check happens in the state, not
/// here.
pub fn valid_send_time(send_time: i64) -> bool {
    if send_time <= 0 {
        return false;
    }
    let now_seconds = emo_core::now_unix_ms() / 1_000;
    let newest_plausible = now_seconds.saturating_add(MAX_SEND_TIME_SKEW_SECONDS);
    send_time <= newest_plausible
}

/// Parse one `msg_list` entry. A malformed entry is a structural error: the
/// platform's documented shape must be honoured rather than guessed at.
fn parse_synced_message(value: &Value) -> Result<SyncedMessage, TransportError> {
    let msgid = value
        .get("msgid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or(TransportError::Malformed)?
        .to_owned();
    let open_kfid = value
        .get("open_kfid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(TransportError::Malformed)?
        .to_owned();
    let external_userid = value
        .get("external_userid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(TransportError::Malformed)?
        .to_owned();
    let send_time = value
        .get("send_time")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0 && valid_send_time(*value))
        .ok_or(TransportError::Malformed)?;
    let origin = value
        .get("origin")
        .and_then(Value::as_i64)
        .ok_or(TransportError::Malformed)?;
    let servicer_userid = value
        .get("servicer_userid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let msgtype = value
        .get("msgtype")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= 64)
        .ok_or(TransportError::Malformed)?
        .to_owned();
    let text = match msgtype.as_str() {
        "text" => value
            .pointer("/text/content")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    };
    Ok(SyncedMessage {
        msgid,
        open_kfid,
        external_userid,
        send_time,
        origin,
        servicer_userid,
        msgtype,
        text,
    })
}

/// Read a bounded response body.
async fn read_bounded(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(TransportError::ResponseTooLarge);
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| TransportError::Network)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    Ok(Zeroizing::new(bytes.to_vec()))
}

/// Percent-encode one query value.
///
/// The CorpID and the CorpSecret are opaque platform values. Encoding them
/// keeps the official URL shape valid without changing the value.
fn urlencode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_error_codes_are_named() {
        assert_eq!(errcode::MESSAGE_COUNT_LIMIT, 95001);
        assert_eq!(errcode::MESSAGE_TIME_LIMIT, 95002);
        assert_eq!(errcode::NO_CUSTOMER_MESSAGE_IN_WINDOW, 95024);
    }

    #[test]
    fn a_documented_text_entry_parses() {
        let value = json!({
            "msgid": "from_msgid_1",
            "open_kfid": "wk1",
            "external_userid": "wm1",
            "send_time": 1615478585,
            "origin": 3,
            "servicer_userid": "Zhangsan",
            "msgtype": "text",
            "text": { "content": "hello" }
        });
        let message = parse_synced_message(&value).unwrap();
        assert_eq!(message.msgid, "from_msgid_1");
        assert_eq!(message.open_kfid, "wk1");
        assert_eq!(message.external_userid, "wm1");
        assert_eq!(message.send_time, 1615478585);
        assert_eq!(message.origin, 3);
        assert_eq!(message.servicer_userid.as_deref(), Some("Zhangsan"));
        assert_eq!(message.text.as_deref(), Some("hello"));
        assert!(message.is_from_customer());
        assert!(!message.is_from_human_agent());
    }

    #[test]
    fn a_human_agent_entry_is_recognised() {
        let value = json!({
            "msgid": "from_msgid_2",
            "open_kfid": "wk1",
            "external_userid": "wm1",
            "send_time": 1615478585,
            "origin": 5,
            "servicer_userid": "Zhangsan",
            "msgtype": "text",
            "text": { "content": "hi" }
        });
        let message = parse_synced_message(&value).unwrap();
        assert!(message.is_from_human_agent());
        assert!(!message.is_from_customer());
    }

    #[test]
    fn a_malformed_entry_is_refused_rather_than_guessed() {
        for value in [
            json!({}),
            json!({"msgid": "m"}),
            json!({"msgid": "m", "open_kfid": "wk1"}),
            json!({"msgid": "m", "open_kfid": "wk1", "external_userid": "wm1"}),
            json!({"msgid": "m", "open_kfid": "wk1", "external_userid": "wm1", "send_time": 0}),
            json!({"msgid": "m", "open_kfid": "wk1", "external_userid": "wm1", "send_time": 1}),
        ] {
            assert!(parse_synced_message(&value).is_err(), "accepted {value}");
        }
    }

    #[test]
    fn a_non_text_entry_carries_no_body() {
        let value = json!({
            "msgid": "m",
            "open_kfid": "wk1",
            "external_userid": "wm1",
            "send_time": 1,
            "origin": 3,
            "msgtype": "image",
            "image": { "url": "https://example.invalid/x" }
        });
        let message = parse_synced_message(&value).unwrap();
        assert!(message.text.is_none());
    }

    #[test]
    fn query_encoding_keeps_the_official_value() {
        assert_eq!(urlencode("ww-abc_123"), "ww-abc_123");
        assert_eq!(urlencode("a/b+c"), "a%2Fb%2Bc");
    }

    #[test]
    fn transport_errors_never_carry_a_platform_value() {
        for error in [
            TransportError::Unauthorized,
            TransportError::RateLimited,
            TransportError::Api { code: 95001 },
            TransportError::Malformed,
            TransportError::ResponseTooLarge,
            TransportError::Network,
        ] {
            let rendered = error.to_string();
            assert!(!rendered.contains("wm"));
            assert!(!rendered.contains("access_token="));
        }
    }

    #[test]
    fn the_official_text_bound_is_the_documented_limit() {
        // The platform silently truncates a longer body, so emo must refuse it
        // locally rather than deliver a body the owner did not approve.
        assert_eq!(MAX_TEXT_BYTES, 2048);
    }

    /// An implausible `send_time` must not become a window anchor.
    ///
    /// A value that saturates the seconds-to-milliseconds conversion makes
    /// "now minus the last write" negative, which reads as "the window is
    /// still open" — a fail-open direction on the platform's 48-hour limit.
    /// An implausible `send_time` must be refused at the parse boundary.
    ///
    /// The unit test below checks `valid_send_time` directly; this one
    /// checks that the parsed entry is refused, so a future or saturating
    /// timestamp can never become a window anchor.
    #[test]
    fn an_entry_with_an_implausible_send_time_is_refused_at_the_parse_boundary() {
        let now_seconds = emo_core::now_unix_ms() / 1_000;
        for send_time in [
            now_seconds + MAX_SEND_TIME_SKEW_SECONDS + 1,
            i64::MAX,
            u64::MAX as i64,
        ] {
            let value = json!({
                "msgid": "m",
                "open_kfid": "wk1",
                "external_userid": "wm1",
                "send_time": send_time,
                "origin": 3,
                "msgtype": "text",
                "text": {"content": "hello"},
            });
            assert!(
                parse_synced_message(&value).is_err(),
                "accepted an implausible send_time {send_time}"
            );
        }
        // A timestamp within the skew bound still parses.
        let ok = json!({
            "msgid": "m",
            "open_kfid": "wk1",
            "external_userid": "wm1",
            "send_time": now_seconds,
            "origin": 3,
            "msgtype": "text",
            "text": {"content": "hello"},
        });
        assert!(parse_synced_message(&ok).is_ok());
    }

    #[test]
    fn an_implausible_send_time_is_refused() {
        let now_seconds = emo_core::now_unix_ms() / 1_000;
        // A normal timestamp is usable.
        assert!(valid_send_time(now_seconds));
        // A timestamp from last month is usable: the message must still reach
        // the AI, and only the *reply* is window-gated.
        assert!(valid_send_time(now_seconds - 30 * 24 * 60 * 60));
        // Zero and negatives are not timestamps.
        assert!(!valid_send_time(0));
        assert!(!valid_send_time(-1));
        // A value more than a day ahead of emo's clock is not a real
        // timestamp.
        assert!(!valid_send_time(
            now_seconds + MAX_SEND_TIME_SKEW_SECONDS + 1
        ));
        // The saturating value that used to defeat the window check.
        assert!(!valid_send_time(i64::MAX));
    }

    #[test]
    fn the_official_msgid_bound_is_enforced() {
        // The platform refuses a longer msgid with `errcode 40058`.
        assert_eq!(MAX_MSGID_BYTES, 32);
        assert!(valid_msgid("kf_0123456789abcdef0123456789ab"));
        // 32 bytes exactly is still valid.
        let exact = "k".repeat(MAX_MSGID_BYTES);
        assert!(valid_msgid(&exact));
        // 33 bytes is not.
        let too_long = "k".repeat(MAX_MSGID_BYTES + 1);
        assert!(!valid_msgid(&too_long));
        // The official charset is `[0-9a-zA-Z_-]`.
        assert!(valid_msgid("abc-DEF_123"));
        assert!(!valid_msgid("abc.def"));
        assert!(!valid_msgid("abc def"));
        assert!(!valid_msgid("abc/def"));
        assert!(!valid_msgid(""));
    }
}
