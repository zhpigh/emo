use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{InstagramConfig, normalize_page_id, normalize_recipient_id};

pub const API_BASE: &str = "https://graph.facebook.com";
pub const API_VERSION: &str = "v27.0";
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Current Instagram Messaging send documentation limits text to 1,000 bytes.
pub const MAX_TEXT_BYTES: usize = 1_000;
/// Meta documents a smaller 8 MB limit for image uploads than the 25 MB limit
/// used by audio, video, and file attachments.
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Sanitized transport errors. Request URLs, access tokens, response bodies,
/// and provider error messages are never included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
    Permission,
    NotFound,
    Http { status: u16 },
    ResponseTooLarge,
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(
                    formatter,
                    "Instagram rate limited; retry after {retry_after:?}"
                )
            }
            Self::Permission => formatter.write_str("Instagram permission denied"),
            Self::NotFound => formatter.write_str("Instagram resource not found"),
            Self::Http { status } => write!(formatter, "Instagram HTTP status {status}"),
            Self::ResponseTooLarge => {
                formatter.write_str("Instagram response exceeds the 64 KiB safety limit")
            }
            Self::Malformed => formatter.write_str("invalid Instagram Messaging API response"),
            Self::Network => formatter.write_str("Instagram transport error (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for emo_core::EmoError {
    fn from(error: TransportError) -> Self {
        Self::Channel(error.to_string())
    }
}

#[async_trait]
pub trait InstagramTransport: Send + Sync {
    /// `page_id` must equal the configured Facebook Page id; implementations
    /// must reject a different Page before using the configured Page token.
    async fn send_text(
        &self,
        page_id: &str,
        recipient_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError>;

    /// Upload and send one attachment directly from memory. Implementations
    /// must not create temporary files or retry an ambiguous send.
    async fn send_attachment(
        &self,
        page_id: &str,
        recipient_id: &str,
        file_name: &str,
        bytes: &[u8],
        attachment_type: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    config: InstagramConfig,
    api_base: String,
}

impl HttpTransport {
    /// Construct the production client. The only accepted base is Meta's fixed
    /// official Graph API origin; there is no environment endpoint override.
    pub fn new(config: InstagramConfig) -> emo_core::EmoResult<Self> {
        Self::build(config, API_BASE, false)
    }

    /// Hermetic loopback-only seam for mock-server tests. It cannot select a
    /// remote host and is not read from configuration or environment variables.
    #[doc(hidden)]
    pub fn with_base_for_tests(config: InstagramConfig, base: &str) -> emo_core::EmoResult<Self> {
        Self::build(config, base, true)
    }

    fn build(
        config: InstagramConfig,
        base: &str,
        allow_loopback: bool,
    ) -> emo_core::EmoResult<Self> {
        let url = reqwest::Url::parse(base)
            .map_err(|_| emo_core::EmoError::Channel("invalid Instagram API base".into()))?;
        if allow_loopback {
            let valid_loopback = url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && matches!(url.path(), "" | "/");
            if !valid_loopback {
                return Err(emo_core::EmoError::InvalidInput(
                    "Instagram test transport requires a plain loopback HTTP origin".into(),
                ));
            }
        } else if url.as_str().trim_end_matches('/') != API_BASE {
            return Err(emo_core::EmoError::InvalidInput(
                "Instagram transport must use the fixed official Graph API origin".into(),
            ));
        }

        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(concat!("emo-instagram/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| {
                emo_core::EmoError::Channel("cannot initialize Instagram HTTP client".into())
            })?;
        Ok(Self {
            client,
            config,
            api_base: url.as_str().trim_end_matches('/').to_owned(),
        })
    }

    /// Build the official Graph API bearer header without placing the page
    /// access token in URL/query storage. Query credentials can be retained by
    /// proxy logs, caches, and request error reporting.
    ///
    /// reqwest owns a header copy for the duration of the request; the
    /// zeroizing staging buffer is cleared immediately after that copy is made.
    fn authorization_header(&self) -> Result<reqwest::header::HeaderValue, TransportError> {
        let mut value = Zeroizing::new(format!("Bearer {}", self.config.access_token()));
        let header = reqwest::header::HeaderValue::from_str(value.as_str())
            .map_err(|_| TransportError::Malformed)?;
        value.zeroize();
        Ok(header)
    }
}

/// Owned request bytes whose backing buffer is overwritten when released.
struct ZeroizingBytes(Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for ZeroizingBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[async_trait]
impl InstagramTransport for HttpTransport {
    async fn send_text(
        &self,
        page_id: &str,
        recipient_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError> {
        if !self.config.send_authorized() {
            return Err(TransportError::Permission);
        }
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(TransportError::Malformed);
        }
        normalize_page_id(page_id).map_err(|_| TransportError::Malformed)?;
        if page_id != self.config.page_id() {
            return Err(TransportError::Permission);
        }
        let recipient_id =
            normalize_recipient_id(recipient_id).map_err(|_| TransportError::Malformed)?;
        if !self.config.allows_recipient(&recipient_id) {
            return Err(TransportError::Permission);
        }
        if let Some(reply_to) = reply_to {
            validate_message_id(reply_to)?;
        }
        let url = reqwest::Url::parse(&format!(
            "{}/{API_VERSION}/{page_id}/messages",
            self.api_base
        ))
        .map_err(|_| TransportError::Malformed)?;
        let authorization = self.authorization_header()?;
        let mut message = json!({ "text": text });
        if let Some(reply_to) = reply_to {
            message["reply_to"] = json!({ "mid": reply_to });
        }
        let body = ZeroizingJson(json!({
            "recipient": { "id": recipient_id.as_str() },
            "messaging_type": "RESPONSE",
            "message": message
        }));
        let bytes =
            Zeroizing::new(serde_json::to_vec(&*body).map_err(|_| TransportError::Malformed)?);
        let response = self
            .client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(reqwest::Body::from(bytes::Bytes::from_owner(
                ZeroizingBytes(bytes),
            )))
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        let bytes = read_limited(response).await?;
        if status == 429 || (status == 400 && is_graph_rate_limit_response(&bytes)) {
            return Err(TransportError::RateLimited {
                retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
            });
        }
        if status == 401 || status == 403 {
            return Err(TransportError::Permission);
        }
        if status == 404 {
            return Err(TransportError::NotFound);
        }
        if !(200..300).contains(&status) {
            return Err(TransportError::Http { status });
        }
        parse_send_response(&bytes, &recipient_id)
    }

    async fn send_attachment(
        &self,
        page_id: &str,
        recipient_id: &str,
        file_name: &str,
        bytes: &[u8],
        attachment_type: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError> {
        if !self.config.send_authorized() || !self.config.attachment_send_authorized() {
            return Err(TransportError::Permission);
        }
        normalize_page_id(page_id).map_err(|_| TransportError::Malformed)?;
        if page_id != self.config.page_id() {
            return Err(TransportError::Permission);
        }
        let recipient_id =
            normalize_recipient_id(recipient_id).map_err(|_| TransportError::Malformed)?;
        if !self.config.allows_recipient(&recipient_id) {
            return Err(TransportError::Permission);
        }
        let (expected_type, mime) = attachment_metadata(file_name)?;
        if attachment_type != expected_type {
            return Err(TransportError::Malformed);
        }
        let provider_limit = if attachment_type == "image" {
            MAX_IMAGE_ATTACHMENT_BYTES
        } else {
            crate::config::MAX_ATTACHMENT_BYTES
        };
        let max_bytes = self.config.max_attachment_bytes().min(provider_limit);
        if bytes.is_empty() || bytes.len() > max_bytes {
            return Err(TransportError::Malformed);
        }
        if let Some(reply_to) = reply_to {
            validate_message_id(reply_to)?;
        }

        let upload_url = reqwest::Url::parse(&format!(
            "{}/{API_VERSION}/{page_id}/message_attachments",
            self.api_base
        ))
        .map_err(|_| TransportError::Malformed)?;
        let upload_authorization = self.authorization_header()?;
        let upload_message = upload_attachment_message(attachment_type);
        let upload_message_bytes = Zeroizing::new(
            serde_json::to_vec(&*upload_message).map_err(|_| TransportError::Malformed)?,
        );
        let upload_message_len = upload_message_bytes.len() as u64;
        let owned_bytes = Zeroizing::new(bytes.to_vec());
        let owned_bytes_len = owned_bytes.len() as u64;
        let form = reqwest::multipart::Form::new()
            .text("platform", "instagram")
            .part(
                "message",
                reqwest::multipart::Part::stream_with_length(
                    bytes::Bytes::from_owner(ZeroizingBytes(upload_message_bytes)),
                    upload_message_len,
                )
                .mime_str("application/json")
                .map_err(|_| TransportError::Malformed)?,
            )
            .part(
                "filedata",
                reqwest::multipart::Part::stream_with_length(
                    bytes::Bytes::from_owner(ZeroizingBytes(owned_bytes)),
                    owned_bytes_len,
                )
                .file_name(file_name.to_owned())
                .mime_str(mime)
                .map_err(|_| TransportError::Malformed)?,
            );
        let response = self
            .client
            .post(upload_url)
            .header(reqwest::header::AUTHORIZATION, upload_authorization)
            .multipart(form)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        let response_bytes = read_limited(response).await?;
        ensure_success(status, retry_after, &response_bytes)?;
        let attachment_id = parse_attachment_response(&response_bytes)?;

        let url = reqwest::Url::parse(&format!(
            "{}/{API_VERSION}/{page_id}/messages",
            self.api_base
        ))
        .map_err(|_| TransportError::Malformed)?;
        let authorization = self.authorization_header()?;
        let mut message = send_attachment_message(&attachment_id);
        if let Some(reply_to) = reply_to {
            message["reply_to"] = json!({ "mid": reply_to });
        }
        let body = ZeroizingJson(json!({
            "recipient": { "id": recipient_id.as_str() },
            "messaging_type": "RESPONSE",
            "message": message
        }));
        let body_bytes =
            Zeroizing::new(serde_json::to_vec(&*body).map_err(|_| TransportError::Malformed)?);
        let response = self
            .client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(reqwest::Body::from(bytes::Bytes::from_owner(
                ZeroizingBytes(body_bytes),
            )))
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        let response_bytes = read_limited(response).await?;
        ensure_success(status, retry_after, &response_bytes)?;
        parse_send_response(&response_bytes, &recipient_id)
    }
}

fn ensure_success(
    status: u16,
    retry_after: Option<Duration>,
    bytes: &[u8],
) -> Result<(), TransportError> {
    if status == 429 || (status == 400 && is_graph_rate_limit_response(bytes)) {
        return Err(TransportError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        });
    }
    if status == 401 || status == 403 {
        return Err(TransportError::Permission);
    }
    if status == 404 {
        return Err(TransportError::NotFound);
    }
    if !(200..300).contains(&status) {
        return Err(TransportError::Http { status });
    }
    Ok(())
}

/// The attachment type Meta's send-message contract uses for an attachment
/// that was uploaded first.
///
/// The upload endpoint names the media type (`image`, `video`, `audio`,
/// `file`); the send endpoint names the shared `MEDIA_SHARE` type and refers
/// to the uploaded resource by its `attachment_id`.
const MEDIA_SHARE_ATTACHMENT_TYPE: &str = "MEDIA_SHARE";

/// The `message` part of an official attachment-upload request.
///
/// Meta's documented upload example places `is_reusable` next to `payload`
/// inside `attachment`, not inside `payload` itself.
fn upload_attachment_message(attachment_type: &str) -> ZeroizingJson {
    ZeroizingJson(json!({
        "attachment": {
            "type": attachment_type,
            "is_reusable": false,
            "payload": {}
        }
    }))
}

/// The message of an official send request for an uploaded attachment.
///
/// The uploaded resource is referenced by `attachment_id` inside `payload`,
/// and the attachment type is Meta's `MEDIA_SHARE` type.
fn send_attachment_message(attachment_id: &str) -> Value {
    json!({
        "attachment": {
            "type": MEDIA_SHARE_ATTACHMENT_TYPE,
            "payload": { "attachment_id": attachment_id }
        }
    })
}

pub(crate) fn attachment_metadata(
    file_name: &str,
) -> Result<(&'static str, &'static str), TransportError> {
    if file_name.is_empty()
        || file_name.len() > 255
        || !file_name.is_ascii()
        || file_name
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        || file_name.contains('/')
        || file_name.contains('\\')
    {
        return Err(TransportError::Malformed);
    }
    let extension = file_name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("aac") => Ok(("audio", "audio/aac")),
        Some("m4a") => Ok(("audio", "audio/mp4")),
        Some("wav") => Ok(("audio", "audio/wav")),
        Some("png") => Ok(("image", "image/png")),
        Some("jpg" | "jpeg") => Ok(("image", "image/jpeg")),
        Some("gif") => Ok(("image", "image/gif")),
        Some("mp4") => Ok(("video", "video/mp4")),
        Some("ogg") => Ok(("video", "video/ogg")),
        Some("avi") => Ok(("video", "video/x-msvideo")),
        Some("mov") => Ok(("video", "video/quicktime")),
        Some("webm") => Ok(("video", "video/webm")),
        Some("pdf") => Ok(("file", "application/pdf")),
        _ => Err(TransportError::Malformed),
    }
}

fn validate_message_id(message_id: &str) -> Result<(), TransportError> {
    if message_id.is_empty()
        || message_id.len() > 512
        || message_id
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(TransportError::Malformed);
    }
    Ok(())
}

fn parse_attachment_response(body: &[u8]) -> Result<String, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    let value = ZeroizingJson(
        serde_json::from_slice::<Value>(body).map_err(|_| TransportError::Malformed)?,
    );
    let attachment_id = value
        .get("attachment_id")
        .and_then(Value::as_str)
        .filter(|attachment_id| {
            !attachment_id.is_empty()
                && attachment_id.len() <= 512
                && attachment_id
                    .bytes()
                    .all(|byte| !byte.is_ascii_control() && !byte.is_ascii_whitespace())
        })
        .ok_or(TransportError::Malformed)?;
    Ok(attachment_id.to_owned())
}

async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    use futures_util::StreamExt;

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

struct ZeroizingJson(Value);

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ZeroizingJson {
    fn drop(&mut self) {
        zeroize_json(&mut self.0);
    }
}

fn zeroize_json(value: &mut Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(string) => string.zeroize(),
        Value::Array(values) => {
            for value in values {
                zeroize_json(value);
            }
        }
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                zeroize_json(&mut value);
            }
        }
    }
}

fn is_graph_rate_limit_response(body: &[u8]) -> bool {
    if body.len() > MAX_RESPONSE_BYTES {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let value = ZeroizingJson(value);
    value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_u64)
        .is_some_and(|code| matches!(code, 4 | 17 | 613))
}

pub(crate) fn parse_send_response(
    body: &[u8],
    expected_recipient: &str,
) -> Result<String, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    let value = ZeroizingJson(
        serde_json::from_slice::<Value>(body).map_err(|_| TransportError::Malformed)?,
    );
    let recipient_id = value
        .get("recipient_id")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    if recipient_id != expected_recipient {
        return Err(TransportError::Malformed);
    }
    let message_id = value
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|message_id| {
            !message_id.is_empty()
                && message_id.len() <= 512
                && message_id
                    .bytes()
                    .all(|byte| !byte.is_ascii_control() && !byte.is_ascii_whitespace())
        })
        .ok_or(TransportError::Malformed)?;
    Ok(message_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_success_fixture_and_checks_recipient() {
        let fixture = include_str!("../tests/fixtures/send_success.json");
        assert_eq!(
            parse_send_response(fixture.as_bytes(), "igsid-1").unwrap(),
            "mid.1"
        );
        assert_eq!(
            parse_send_response(fixture.as_bytes(), "igsid-other"),
            Err(TransportError::Malformed)
        );
    }

    #[test]
    fn rejects_malformed_or_unbounded_responses() {
        assert_eq!(
            parse_send_response(br#"{"recipient_id":"igsid-1"}"#, "igsid-1"),
            Err(TransportError::Malformed)
        );
        assert_eq!(
            parse_send_response(&vec![b'x'; MAX_RESPONSE_BYTES + 1], "igsid-1"),
            Err(TransportError::ResponseTooLarge)
        );
    }

    #[test]
    fn graph_rate_limit_codes_are_recognized_without_exposing_error_details() {
        for code in [4, 17, 613] {
            let body =
                format!(r#"{{"error":{{"message":"synthetic provider detail","code":{code}}}}}"#);
            assert!(is_graph_rate_limit_response(body.as_bytes()));
        }
        for body in [
            br#"{"error":{"message":"synthetic provider detail","code":190}}"#.as_slice(),
            br#"{"error":{"message":"synthetic provider detail"}}"#.as_slice(),
            br#"{"message":"not a Graph error"}"#.as_slice(),
            br#"not json"#.as_slice(),
        ] {
            assert!(!is_graph_rate_limit_response(body));
        }
    }

    #[test]
    fn attachment_metadata_uses_documented_types_and_mime_labels() {
        assert_eq!(
            attachment_metadata("fixture.m4a"),
            Ok(("audio", "audio/mp4"))
        );
        assert_eq!(
            attachment_metadata("fixture.png"),
            Ok(("image", "image/png"))
        );
        assert_eq!(
            attachment_metadata("fixture.mp4"),
            Ok(("video", "video/mp4"))
        );
        assert_eq!(
            attachment_metadata("fixture.ogg"),
            Ok(("video", "video/ogg"))
        );
        assert_eq!(
            attachment_metadata("fixture.avi"),
            Ok(("video", "video/x-msvideo"))
        );
        assert_eq!(
            attachment_metadata("fixture.mov"),
            Ok(("video", "video/quicktime"))
        );
        assert_eq!(
            attachment_metadata("fixture.webm"),
            Ok(("video", "video/webm"))
        );
        assert_eq!(
            attachment_metadata("fixture.pdf"),
            Ok(("file", "application/pdf"))
        );
        assert_eq!(
            attachment_metadata("fixture.txt"),
            Err(TransportError::Malformed)
        );
    }

    #[test]
    fn the_upload_message_keeps_is_reusable_next_to_payload() {
        let message = upload_attachment_message("file");
        assert_eq!(message["attachment"]["type"], "file");
        assert_eq!(message["attachment"]["is_reusable"].as_bool(), Some(false));
        assert!(message["attachment"]["payload"].is_object());
        assert!(
            message["attachment"]["payload"]
                .get("is_reusable")
                .is_none(),
            "is_reusable belongs to the attachment, not to the payload"
        );
    }

    #[test]
    fn the_send_message_uses_the_documented_media_share_attachment_type() {
        let message = send_attachment_message("attachment-1");
        assert_eq!(message["attachment"]["type"], "MEDIA_SHARE");
        assert_eq!(
            message["attachment"]["payload"]["attachment_id"],
            "attachment-1"
        );
    }

    #[tokio::test]
    async fn transport_enforces_image_size_limit_before_network() {
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_attachment_send_authorized(true);
        let transport = HttpTransport::with_base_for_tests(config, "http://127.0.0.1:9").unwrap();
        let oversized = vec![0; MAX_IMAGE_ATTACHMENT_BYTES + 1];
        assert_eq!(
            transport
                .send_attachment(
                    "page-1",
                    "igsid-1",
                    "fixture.png",
                    &oversized,
                    "image",
                    None,
                )
                .await,
            Err(TransportError::Malformed)
        );
    }

    #[test]
    fn production_transport_rejects_remote_test_origins() {
        let config =
            InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true).unwrap();
        assert!(HttpTransport::with_base_for_tests(config, "https://graph.facebook.com").is_err());
    }

    #[tokio::test]
    async fn transport_requires_send_authorization_before_network() {
        let config =
            InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], false).unwrap();
        let transport = HttpTransport::with_base_for_tests(config, "http://127.0.0.1:9").unwrap();
        assert_eq!(
            transport
                .send_text("page-1", "igsid-1", "synthetic body", None)
                .await,
            Err(TransportError::Permission)
        );
    }

    #[tokio::test]
    async fn transport_rejects_an_unconfigured_page_before_network() {
        let config =
            InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true).unwrap();
        let transport = HttpTransport::with_base_for_tests(config, "http://127.0.0.1:9").unwrap();
        assert_eq!(
            transport
                .send_text("page-2", "igsid-1", "synthetic body", None)
                .await,
            Err(TransportError::Permission)
        );
    }

    #[tokio::test]
    async fn transport_rejects_graph_me_page_alias_before_network() {
        let config = InstagramConfig::new(
            "opaque-Page_9",
            "fixture-token",
            vec!["igsid-1".into()],
            true,
        )
        .unwrap();
        let transport = HttpTransport::with_base_for_tests(config, "http://127.0.0.1:9").unwrap();
        assert_eq!(
            transport
                .send_text("me", "igsid-1", "synthetic body", None)
                .await,
            Err(TransportError::Malformed)
        );
    }

    #[tokio::test]
    async fn transport_enforces_identifiers_and_allowlist_before_network() {
        let config =
            InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true).unwrap();
        let transport = HttpTransport::with_base_for_tests(config, "http://127.0.0.1:9").unwrap();
        assert_eq!(
            transport
                .send_text("../page", "igsid-1", "synthetic body", None)
                .await,
            Err(TransportError::Malformed)
        );
        assert_eq!(
            transport
                .send_text("page-1", "../recipient", "synthetic body", None)
                .await,
            Err(TransportError::Malformed)
        );
        assert_eq!(
            transport
                .send_text("page-1", "igsid-other", "synthetic body", None)
                .await,
            Err(TransportError::Permission)
        );
        assert_eq!(
            transport.send_text("page-1", "igsid-1", "", None).await,
            Err(TransportError::Malformed)
        );
    }
}
