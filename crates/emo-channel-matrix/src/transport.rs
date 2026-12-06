use std::{collections::BTreeSet, fmt, time::Duration};

use async_trait::async_trait;
use emo_core::EmoError;
use futures_util::StreamExt;
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{
    MAX_SYNC_TIMEOUT, MIN_SYNC_TIMEOUT, valid_event_id, valid_room_id, valid_user_id_for_sync,
};

pub const API_PATH: &str = "/_matrix/client/v3";
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_EVENTS_PER_SYNC: usize = 1_024;
/// Matrix limits the complete canonical event, including signatures, to 64 KiB.
pub const MAX_SEND_EVENT_BYTES: usize = 65_536;
// The send endpoint accepts content, while the server adds the event envelope,
// hashes, and signatures. Reserve a conservative 8 KiB for those server-assigned
// bytes instead of allowing content to consume the complete-event budget.
const SEND_EVENT_OVERHEAD_RESERVE_BYTES: usize = 8 * 1024;
pub(crate) const MAX_SEND_CONTENT_BYTES: usize =
    MAX_SEND_EVENT_BYTES - SEND_EVENT_OVERHEAD_RESERVE_BYTES;
const MAX_CURSOR_BYTES: usize = 4_096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const MIN_RATE_LIMIT_DELAY: Duration = Duration::from_millis(100);
pub(crate) const MAX_RATE_LIMIT_DELAY: Duration = Duration::from_secs(300);

/// Sanitized errors: never contain response bodies, request URLs, tokens, or text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
    Http { status: u16 },
    Authentication,
    Forbidden,
    InvalidCursor,
    ResponseTooLarge,
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(f, "Matrix rate limit; retry after {retry_after:?}")
            }
            Self::Http { status } => write!(f, "Matrix HTTP status {status}"),
            Self::Authentication => f.write_str("Matrix access token was not accepted"),
            Self::Forbidden => f.write_str("Matrix request was not authorized"),
            Self::InvalidCursor => f.write_str("Matrix sync cursor is no longer valid"),
            Self::ResponseTooLarge => f.write_str("Matrix response exceeds the 4 MiB safety limit"),
            Self::Malformed => f.write_str("invalid Matrix API response"),
            Self::Network => f.write_str("Matrix transport error (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for EmoError {
    fn from(error: TransportError) -> Self {
        Self::Channel(error.to_string())
    }
}

/// A supported timeline event. Content is zeroized on drop and redacted in debug.
pub struct SyncEvent {
    pub event_id: String,
    pub room_id: String,
    pub sender: String,
    pub origin_server_ts: u64,
    pub content: Value,
    pub unsigned: Option<Value>,
}

impl SyncEvent {
    pub fn text(&self) -> Option<&str> {
        if self.content.get("msgtype").and_then(Value::as_str) != Some("m.text") {
            return None;
        }
        self.content.get("body").and_then(Value::as_str)
    }
}

impl fmt::Debug for SyncEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncEvent")
            .field("event_id", &self.event_id)
            .field("room_id", &self.room_id)
            .field("sender", &self.sender)
            .field("origin_server_ts", &self.origin_server_ts)
            .field("has_text", &self.text().is_some())
            .field("has_unsigned", &self.unsigned.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for SyncEvent {
    fn drop(&mut self) {
        self.event_id.zeroize();
        self.room_id.zeroize();
        self.sender.zeroize();
        zeroize_json(&mut self.content);
        if let Some(unsigned) = &mut self.unsigned {
            zeroize_json(unsigned);
        }
    }
}

pub struct SyncBatch {
    pub next_batch: Zeroizing<String>,
    pub events: Vec<SyncEvent>,
    pub limited: bool,
}

impl fmt::Debug for SyncBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncBatch")
            .field("next_batch_len", &self.next_batch.len())
            .field("events", &self.events.len())
            .field("limited", &self.limited)
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub trait MatrixTransport: Send + Sync {
    async fn whoami(&self) -> Result<String, TransportError>;
    async fn sync(
        &self,
        since: Option<&str>,
        timeout: Duration,
        rooms: &[String],
    ) -> Result<SyncBatch, TransportError>;
    async fn send_text(
        &self,
        room_id: &str,
        transaction_id: &str,
        text: &str,
    ) -> Result<String, TransportError>;
}

pub(crate) struct ZeroizingJson(Value);

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Debug for ZeroizingJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZeroizingJson").finish_non_exhaustive()
    }
}

impl Drop for ZeroizingJson {
    fn drop(&mut self) {
        zeroize_json(&mut self.0);
    }
}

pub(crate) fn zeroize_json(value: &mut Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(value) => value.zeroize(),
        Value::Array(values) => values.iter_mut().for_each(zeroize_json),
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                zeroize_json(&mut value);
            }
        }
    }
}

pub(crate) fn validate_send_text(text: &str) -> Result<(), TransportError> {
    if text.is_empty() {
        return Err(TransportError::Malformed);
    }
    let mut body = json!({"msgtype":"m.text","body":text});
    let encoded = match serde_json::to_vec(&body) {
        Ok(encoded) => Zeroizing::new(encoded),
        Err(_) => {
            zeroize_json(&mut body);
            return Err(TransportError::Malformed);
        }
    };
    let within_limit = encoded.len() <= MAX_SEND_CONTENT_BYTES;
    zeroize_json(&mut body);
    if within_limit {
        Ok(())
    } else {
        Err(TransportError::Malformed)
    }
}

pub struct HttpTransport {
    client: reqwest::Client,
    homeserver: reqwest::Url,
    access_token: Zeroizing<String>,
}

impl HttpTransport {
    pub(crate) fn new(
        homeserver: reqwest::Url,
        access_token: impl Into<String>,
    ) -> Result<Self, EmoError> {
        let homeserver = crate::config::validate_homeserver(homeserver.as_str())?;
        Ok(Self {
            client: build_client()?,
            homeserver,
            access_token: Zeroizing::new(access_token.into()),
        })
    }

    #[cfg(test)]
    fn for_test(homeserver: reqwest::Url, access_token: &str) -> Self {
        Self {
            client: build_client().expect("test HTTP client"),
            homeserver,
            access_token: Zeroizing::new(access_token.to_owned()),
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!(
            "{}{API_PATH}{path}",
            self.homeserver.as_str().trim_end_matches('/')
        )
    }

    async fn response_json(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<ZeroizingJson, TransportError> {
        let response = request
            .bearer_auth(self.access_token.as_str())
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = retry_after_from_header(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
        );
        let bytes = read_limited(response).await?;
        parse_json_response(status, retry_after, &bytes)
    }
}

fn build_client() -> Result<reqwest::Client, EmoError> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("emo-matrix/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| EmoError::Channel("cannot initialize Matrix HTTP client".into()))
}

#[async_trait]
impl MatrixTransport for HttpTransport {
    async fn whoami(&self) -> Result<String, TransportError> {
        let response = self
            .response_json(self.client.get(self.endpoint("/account/whoami")))
            .await?;
        response
            .get("user_id")
            .and_then(Value::as_str)
            .filter(|id| valid_user_id_for_sync(id))
            .map(str::to_owned)
            .ok_or(TransportError::Malformed)
    }

    async fn sync(
        &self,
        since: Option<&str>,
        timeout: Duration,
        rooms: &[String],
    ) -> Result<SyncBatch, TransportError> {
        if !(MIN_SYNC_TIMEOUT..=MAX_SYNC_TIMEOUT).contains(&timeout)
            || since.is_some_and(|cursor| cursor.is_empty() || cursor.len() > MAX_CURSOR_BYTES)
            || rooms.is_empty()
            || rooms.len() > crate::config::MAX_ROOMS
            || rooms.iter().any(|room| !valid_room_id(room))
            || rooms.iter().collect::<BTreeSet<_>>().len() != rooms.len()
        {
            return Err(TransportError::Malformed);
        }
        let per_room_limit = MAX_EVENTS_PER_SYNC / rooms.len();
        let filter = json!({
            "room": {
                "rooms": rooms,
                "timeline": {"limit": per_room_limit},
            }
        });
        let mut request = self.client.get(self.endpoint("/sync"));
        request = request.query(&[
            ("timeout", timeout.as_millis().to_string()),
            ("filter", filter.to_string()),
        ]);
        if let Some(since) = since {
            request = request.query(&[("since", since)]);
        }
        let response = self.response_json(request).await?;
        parse_sync_batch(&response)
    }

    async fn send_text(
        &self,
        room_id: &str,
        transaction_id: &str,
        text: &str,
    ) -> Result<String, TransportError> {
        if !valid_room_id(room_id)
            || transaction_id.is_empty()
            || transaction_id.len() > 255
            || !transaction_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(TransportError::Malformed);
        }
        validate_send_text(text)?;
        let room_id = percent_encoding_component(room_id);
        let transaction_id = percent_encoding_component(transaction_id);
        let path = format!("/rooms/{room_id}/send/m.room.message/{transaction_id}");
        let mut body = json!({"msgtype":"m.text", "body":text});
        let request = self.client.put(self.endpoint(&path)).json(&body);
        zeroize_json(&mut body);
        let response = self.response_json(request).await?;
        response
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|id| valid_event_id(id))
            .map(str::to_owned)
            .ok_or(TransportError::Malformed)
    }
}

fn percent_encoding_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'!' | b':' | b'@' | b'$')
        {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, TransportError> {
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

pub(crate) fn retry_after_from_header(value: Option<&str>) -> Option<Duration> {
    value
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
}

pub(crate) fn parse_json_response(
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> Result<ZeroizingJson, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    if status == 429 {
        let retry_after = retry_after
            .or_else(|| retry_after_ms_from_body(body))
            .unwrap_or(Duration::from_secs(1))
            .max(MIN_RATE_LIMIT_DELAY)
            .min(MAX_RATE_LIMIT_DELAY);
        return Err(TransportError::RateLimited { retry_after });
    }
    if status == 401 {
        return Err(TransportError::Authentication);
    }
    if status == 403 {
        return Err(TransportError::Forbidden);
    }
    if status == 400 && invalid_cursor_response(body) {
        return Err(TransportError::InvalidCursor);
    }
    if !(200..300).contains(&status) {
        return Err(TransportError::Http { status });
    }
    serde_json::from_slice(body)
        .map(ZeroizingJson)
        .map_err(|_| TransportError::Malformed)
}

fn retry_after_ms_from_body(body: &[u8]) -> Option<Duration> {
    let value = serde_json::from_slice::<Value>(body)
        .map(ZeroizingJson)
        .ok()?;
    value
        .get("retry_after_ms")
        .and_then(Value::as_u64)
        .map(Duration::from_millis)
}

fn invalid_cursor_response(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body).map(ZeroizingJson) else {
        return false;
    };
    if value.get("errcode").and_then(Value::as_str) != Some("M_UNKNOWN") {
        return false;
    }
    let mut error = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let invalid = error.contains("sync") && error.contains("token");
    error.zeroize();
    invalid
}

pub(crate) fn parse_sync_batch(value: &Value) -> Result<SyncBatch, TransportError> {
    let next_batch = value
        .get("next_batch")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty() && cursor.len() <= MAX_CURSOR_BYTES)
        .ok_or(TransportError::Malformed)?
        .to_owned();
    let mut events = Vec::new();
    let mut total_events = 0_usize;
    let mut limited = false;
    if let Some(rooms) = value.get("rooms") {
        let rooms = rooms.as_object().ok_or(TransportError::Malformed)?;
        if let Some(joined_rooms) = rooms.get("join") {
            let joined_rooms = joined_rooms.as_object().ok_or(TransportError::Malformed)?;
            for (room_id, room) in joined_rooms {
                if !valid_room_id(room_id) {
                    return Err(TransportError::Malformed);
                }
                let room = room.as_object().ok_or(TransportError::Malformed)?;
                let Some(timeline) = room.get("timeline") else {
                    continue;
                };
                let timeline = timeline.as_object().ok_or(TransportError::Malformed)?;
                let timeline_limited = timeline
                    .get("limited")
                    .and_then(Value::as_bool)
                    .ok_or(TransportError::Malformed)?;
                limited |= timeline_limited;
                let events_array = timeline
                    .get("events")
                    .and_then(Value::as_array)
                    .ok_or(TransportError::Malformed)?;
                total_events = total_events.saturating_add(events_array.len());
                if total_events > MAX_EVENTS_PER_SYNC {
                    return Err(TransportError::ResponseTooLarge);
                }
                for event in events_array {
                    let parsed = parse_sync_event(event)?;
                    if let Some(event) = &parsed
                        && event.room_id != *room_id
                    {
                        return Err(TransportError::Malformed);
                    }
                    if let Some(event) = parsed {
                        events.push(event);
                    }
                }
            }
        }
    }
    Ok(SyncBatch {
        next_batch: Zeroizing::new(next_batch),
        events,
        limited,
    })
}

pub fn parse_sync_event(value: &Value) -> Result<Option<SyncEvent>, TransportError> {
    let object = value.as_object().ok_or(TransportError::Malformed)?;
    let event_type = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    if event_type != "m.room.message" {
        return Ok(None);
    }
    let event_id = object
        .get("event_id")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    let room_id = object
        .get("room_id")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    let sender = object
        .get("sender")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    let origin_server_ts = object
        .get("origin_server_ts")
        .and_then(Value::as_u64)
        .ok_or(TransportError::Malformed)?;
    if !valid_event_id(event_id)
        || !valid_room_id(room_id)
        || !valid_user_id_for_sync(sender)
        || origin_server_ts > i64::MAX as u64
    {
        return Err(TransportError::Malformed);
    }
    let content = object
        .get("content")
        .filter(|content| content.is_object())
        .cloned()
        .ok_or(TransportError::Malformed)?;
    let unsigned = object
        .get("unsigned")
        .map(|unsigned| {
            unsigned
                .as_object()
                .cloned()
                .map(Value::Object)
                .ok_or(TransportError::Malformed)
        })
        .transpose()?;
    Ok(Some(SyncEvent {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        origin_server_ts,
        content,
        unsigned,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::SYNC_TIMEOUT;
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn synthetic_canary() -> String {
        format!("synthetic-{}-{}", std::process::id(), 0x5EED)
    }

    #[test]
    fn parses_only_supported_bounded_events_and_keeps_debug_content_redacted() {
        let canary = synthetic_canary();
        let event = parse_sync_event(&json!({
            "type":"m.room.message",
            "event_id":"$event:example.org",
            "room_id":"!room:example.org",
            "sender":"@user:example.org",
            "origin_server_ts":1_700_000_000_000_u64,
            "content":{"msgtype":"m.text","body":canary}
        }))
        .unwrap()
        .unwrap();
        assert_eq!(event.text(), Some(canary.as_str()));
        assert!(!format!("{event:?}").contains(&canary));
        assert!(
            parse_sync_event(&json!({"type":"m.room.member"}))
                .unwrap()
                .is_none()
        );
        assert!(parse_sync_event(&json!({"type":"m.room.message"})).is_err());
    }

    #[test]
    fn matrix_error_codes_and_response_bodies_are_not_leaked() {
        let canary = synthetic_canary();
        let body = json!({"errcode":"M_FORBIDDEN","error":canary}).to_string();
        let error = parse_json_response(403, None, body.as_bytes()).unwrap_err();
        assert_eq!(error, TransportError::Forbidden);
        assert!(!error.to_string().contains(&canary));
        let error = parse_json_response(
            400,
            None,
            br#"{"errcode":"M_UNKNOWN","error":"Invalid sync token"}"#,
        )
        .unwrap_err();
        assert_eq!(error, TransportError::InvalidCursor);
        assert!(!error.to_string().contains("Invalid sync token"));
    }

    #[test]
    fn rate_limit_uses_matrix_milliseconds_and_is_bounded() {
        let error = parse_json_response(429, None, br#"{"retry_after_ms":2500}"#).unwrap_err();
        assert_eq!(
            error,
            TransportError::RateLimited {
                retry_after: Duration::from_millis(2_500)
            }
        );
        let error = parse_json_response(429, None, br#"{"retry_after_ms":18446744073709551615}"#)
            .unwrap_err();
        assert_eq!(
            error,
            TransportError::RateLimited {
                retry_after: MAX_RATE_LIMIT_DELAY
            }
        );
    }

    #[test]
    fn rate_limit_zero_from_header_or_body_is_clamped_positive() {
        let header_error =
            parse_json_response(429, Some(Duration::ZERO), br#"{"retry_after_ms":2500}"#)
                .unwrap_err();
        assert_eq!(
            header_error,
            TransportError::RateLimited {
                retry_after: MIN_RATE_LIMIT_DELAY
            }
        );

        let body_error = parse_json_response(429, None, br#"{"retry_after_ms":0}"#).unwrap_err();
        assert_eq!(
            body_error,
            TransportError::RateLimited {
                retry_after: MIN_RATE_LIMIT_DELAY
            }
        );
    }

    #[test]
    fn rate_limit_malformed_or_absent_metadata_uses_positive_fallback() {
        for (header, body) in [
            (Some("not-a-number"), br#"{}"# as &[u8]),
            (None, br#"{"retry_after_ms":"not-a-number"}"# as &[u8]),
            (None, br#"{"retry_after_ms":null}"# as &[u8]),
            (None, br#"{}"# as &[u8]),
        ] {
            let error =
                parse_json_response(429, retry_after_from_header(header), body).unwrap_err();
            assert_eq!(
                error,
                TransportError::RateLimited {
                    retry_after: Duration::from_secs(1)
                }
            );
            assert!(
                matches!(error, TransportError::RateLimited { retry_after } if retry_after >= MIN_RATE_LIMIT_DELAY)
            );
        }
    }

    #[test]
    fn send_size_bound_counts_serialized_content_and_reserves_event_envelope() {
        let empty_content = json!({"msgtype":"m.text","body":""});
        let content_overhead = serde_json::to_vec(&empty_content).unwrap().len();
        let exact_text_len = MAX_SEND_CONTENT_BYTES - content_overhead;
        let exact = "x".repeat(exact_text_len);
        assert!(validate_send_text(&exact).is_ok());

        let too_large = format!("{exact}x");
        assert_eq!(
            validate_send_text(&too_large).unwrap_err(),
            TransportError::Malformed
        );

        let escaped_text_len = (MAX_SEND_CONTENT_BYTES - content_overhead) / 2 + 1;
        let escaped = "\"".repeat(escaped_text_len);
        assert_eq!(
            validate_send_text(&escaped).unwrap_err(),
            TransportError::Malformed
        );
    }

    #[test]
    fn percent_encoding_preserves_room_id_path_structure() {
        assert_eq!(
            percent_encoding_component("!abc:example.org"),
            "!abc:example.org"
        );
        assert_eq!(
            percent_encoding_component("$event:example.org"),
            "$event:example.org"
        );
        assert_eq!(percent_encoding_component("a/b?c"), "a%2Fb%3Fc");
    }

    #[test]
    fn fixture_is_body_free_and_parses_after_runtime_canary_injection() {
        let fixture = include_str!("../tests/fixtures/sync_page.json");
        assert!(!fixture.contains("\"body\""));
        let mut value: Value = serde_json::from_str(fixture).unwrap();
        let canary = synthetic_canary();
        value["rooms"]["join"]["!room:example.org"]["timeline"]["events"][0]["content"]["body"] =
            Value::String(canary.clone());
        let batch = parse_sync_batch(&value).unwrap();
        assert_eq!(batch.events.len(), 3);
        assert_eq!(batch.events[0].text(), Some(canary.as_str()));
        assert!(!format!("{batch:?}").contains(&canary));
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut request = Zeroizing::new(Vec::new());
        let mut chunk = [0_u8; 1024];
        loop {
            let count = stream.read(&mut chunk).await.unwrap();
            if count == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..count]);
            if let Some(position) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let header_end = position + 4;
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.split_once(':')
                            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if request.len() >= header_end + content_length {
                    break;
                }
            }
            assert!(request.len() < 64 * 1024, "unbounded mock request");
        }
        String::from_utf8(request.to_vec()).unwrap()
    }

    async fn write_response(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    }

    async fn loopback_transport() -> (HttpTransport, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let token = synthetic_canary();
        let transport = HttpTransport::for_test(
            reqwest::Url::parse(&format!("http://{address}")).unwrap(),
            &token,
        );
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            assert!(request.starts_with("GET /_matrix/client/v3/account/whoami "));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {token}"))
            );
            write_response(&mut stream, "200 OK", r#"{"user_id":"@bot:example.org"}"#).await;
            request
        });
        (transport, task)
    }

    #[tokio::test]
    async fn mock_server_covers_whoami_sync_cursor_auth_and_send_transaction() {
        let (transport, whoami_task) = loopback_transport().await;
        let own_user = transport.whoami().await.unwrap();
        assert_eq!(own_user, "@bot:example.org");
        let request = whoami_task.await.unwrap();
        assert!(!request.contains("synthetic-body"));

        let token = synthetic_canary();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let transport = HttpTransport::for_test(
            reqwest::Url::parse(&format!("http://{address}")).unwrap(),
            &token,
        );
        let expected_filter = json!({
            "room": {
                "rooms": ["!room:example.org"],
                "timeline": {"limit": MAX_EVENTS_PER_SYNC},
            }
        });
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (method, path, since, response) in [
                (
                    "GET",
                    "/_matrix/client/v3/sync",
                    None,
                    r#"{"next_batch":"cursor-1","rooms":{"join":{"!room:example.org":{"timeline":{"limited":false,"events":[{"type":"m.room.message","event_id":"$event:example.org","room_id":"!room:example.org","sender":"@user:example.org","origin_server_ts":1700000000000,"content":{"msgtype":"m.text","body":"synthetic-body"}}]}}}}}"#,
                ),
                (
                    "GET",
                    "/_matrix/client/v3/sync",
                    Some("cursor-1"),
                    r#"{"next_batch":"cursor-2","rooms":{"join":{}}}"#,
                ),
                (
                    "PUT",
                    "/_matrix/client/v3/rooms/!room:example.org/send/m.room.message/txn-1",
                    None,
                    r#"{"event_id":"$sent:example.org"}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                let mut parts = request.split_whitespace();
                assert_eq!(parts.next(), Some(method));
                let target = parts.next().unwrap();
                let url = reqwest::Url::parse(&format!("https://mock.invalid{target}")).unwrap();
                assert_eq!(url.path(), path);
                if path == "/_matrix/client/v3/sync" {
                    let query: BTreeMap<String, String> = url
                        .query_pairs()
                        .map(|(name, value)| (name.into_owned(), value.into_owned()))
                        .collect();
                    assert_eq!(query.get("timeout").map(String::as_str), Some("30000"));
                    let filter: Value = serde_json::from_str(query.get("filter").unwrap()).unwrap();
                    assert_eq!(&filter, &expected_filter);
                    assert_eq!(query.get("since").map(String::as_str), since);
                    assert_eq!(query.len(), if since.is_some() { 3 } else { 2 });
                } else {
                    assert!(url.query().is_none());
                }
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains(&format!("authorization: bearer {token}"))
                );
                requests.push(request);
                write_response(&mut stream, "200 OK", response).await;
            }
            requests
        });
        let rooms = ["!room:example.org".to_owned()];
        let first = transport.sync(None, SYNC_TIMEOUT, &rooms).await.unwrap();
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.next_batch.as_str(), "cursor-1");
        let second = transport
            .sync(Some("cursor-1"), SYNC_TIMEOUT, &rooms)
            .await
            .unwrap();
        assert_eq!(second.next_batch.as_str(), "cursor-2");
        let sent = transport
            .send_text("!room:example.org", "txn-1", "synthetic-send")
            .await
            .unwrap();
        assert_eq!(sent, "$sent:example.org");
        let requests = server.await.unwrap();
        assert!(requests[2].contains("synthetic-send"));
        assert!(!format!("{first:?}").contains("synthetic-body"));
    }

    #[tokio::test]
    async fn mock_server_rejects_oversized_response_without_leaking_content() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let transport = HttpTransport::for_test(
            reqwest::Url::parse(&format!("http://{address}")).unwrap(),
            "synthetic-token",
        );
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _request = read_request(&mut stream).await;
            let oversized = "x".repeat(MAX_RESPONSE_BYTES + 1);
            write_response(&mut stream, "200 OK", &oversized).await;
        });
        let error = transport.whoami().await.unwrap_err();
        assert_eq!(error, TransportError::ResponseTooLarge);
        server.await.unwrap();
    }

    #[test]
    fn sync_batch_accepts_missing_timelines_and_explicit_limited_flags() {
        let value = json!({
            "next_batch": "cursor",
            "rooms": {
                "join": {
                    "!empty:example.org": {},
                    "!unlimited:example.org": {
                        "timeline": {"limited": false, "events": []}
                    },
                    "!limited:example.org": {"timeline": {"limited": true, "events": []}}
                }
            }
        });
        let batch = parse_sync_batch(&value).unwrap();
        assert!(batch.events.is_empty());
        assert!(batch.limited);
    }

    #[test]
    fn sync_batch_accepts_absent_optional_room_containers() {
        for value in [
            json!({"next_batch": "cursor"}),
            json!({"next_batch": "cursor", "rooms": {}}),
            json!({"next_batch": "cursor", "rooms": {"join": {}}}),
        ] {
            let batch = parse_sync_batch(&value).unwrap();
            assert_eq!(batch.next_batch.as_str(), "cursor");
            assert!(batch.events.is_empty());
            assert!(!batch.limited);
        }
    }

    #[test]
    fn sync_batch_rejects_malformed_room_containers() {
        for rooms in [
            json!(null),
            json!([]),
            json!("rooms"),
            json!(1),
            json!(true),
        ] {
            let value = json!({"next_batch": "cursor", "rooms": rooms});
            assert_eq!(
                parse_sync_batch(&value).unwrap_err(),
                TransportError::Malformed
            );
        }
        for join in [json!(null), json!([]), json!("join"), json!(1), json!(true)] {
            let value = json!({"next_batch": "cursor", "rooms": {"join": join}});
            assert_eq!(
                parse_sync_batch(&value).unwrap_err(),
                TransportError::Malformed
            );
        }
    }

    #[test]
    fn sync_batch_rejects_malformed_joined_room_values() {
        for room in [json!(null), json!([]), json!("room"), json!(1), json!(true)] {
            let value = json!({
                "next_batch": "cursor",
                "rooms": {"join": {"!room:example.org": room}}
            });
            assert_eq!(
                parse_sync_batch(&value).unwrap_err(),
                TransportError::Malformed
            );
        }
    }

    #[test]
    fn sync_batch_rejects_later_malformed_room_before_returning_events() {
        let value = json!({
            "next_batch": "cursor",
            "rooms": {
                "join": {
                    "!first:example.org": {
                        "timeline": {
                            "limited": false,
                            "events": [{
                                "type": "m.room.message",
                                "event_id": "$event:example.org",
                                "room_id": "!first:example.org",
                                "sender": "@user:example.org",
                                "origin_server_ts": 1_700_000_000_000_u64,
                                "content": {"msgtype": "m.text"}
                            }]
                        }
                    },
                    "!second:example.org": null
                }
            }
        });
        assert_eq!(
            parse_sync_batch(&value).unwrap_err(),
            TransportError::Malformed
        );
    }

    #[test]
    fn sync_batch_rejects_missing_limited_flags() {
        let value = json!({
            "next_batch": "cursor",
            "rooms": {
                "join": {
                    "!room:example.org": {"timeline": {"events": []}}
                }
            }
        });
        assert_eq!(
            parse_sync_batch(&value).unwrap_err(),
            TransportError::Malformed
        );
    }

    #[test]
    fn sync_batch_rejects_non_boolean_limited_flags() {
        for limited in [
            json!(null),
            json!("false"),
            json!(0),
            json!(1),
            json!([]),
            json!({}),
        ] {
            let value = json!({
                "next_batch": "cursor",
                "rooms": {
                    "join": {
                        "!room:example.org": {
                            "timeline": {"limited": limited, "events": []}
                        }
                    }
                }
            });
            assert_eq!(
                parse_sync_batch(&value).unwrap_err(),
                TransportError::Malformed
            );
        }
    }

    #[test]
    fn sync_batch_rejects_present_timeline_without_events() {
        for timeline in [
            json!({"limited": false}),
            json!({"limited": false, "events": {}}),
        ] {
            let value = json!({
                "next_batch": "cursor",
                "rooms": {
                    "join": {
                        "!room:example.org": {"timeline": timeline}
                    }
                }
            });
            assert_eq!(
                parse_sync_batch(&value).unwrap_err(),
                TransportError::Malformed
            );
        }
    }

    #[test]
    fn sync_batch_rejects_room_key_mismatch() {
        let value = json!({
            "next_batch": "cursor",
            "rooms": {
                "join": {
                    "!outer:example.org": {
                        "timeline": {
                            "limited": false,
                            "events": [{
                                "type": "m.room.message",
                                "event_id": "$event:example.org",
                                "room_id": "!inner:example.org",
                                "sender": "@user:example.org",
                                "origin_server_ts": 1_700_000_000_000_u64,
                                "content": {"msgtype": "m.text"}
                            }]
                        }
                    }
                }
            }
        });
        assert_eq!(
            parse_sync_batch(&value).unwrap_err(),
            TransportError::Malformed
        );
    }
}
