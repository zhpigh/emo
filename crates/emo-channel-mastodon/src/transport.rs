use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{LINK, RETRY_AFTER};
use serde_json::Value;
use url::Url;
use zeroize::Zeroize;

use crate::config::MastodonConfig;
use crate::normalize::{MAX_TEXT_BYTES, NotificationPage};

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFICATION_LIMIT: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Option<Duration> },
    ResponseTooLarge,
    Unauthorized,
    Forbidden,
    NotFound,
    Http { status: u16 },
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited {
                retry_after: Some(retry_after),
            } => write!(
                formatter,
                "Mastodon rate limited; retry after {retry_after:?}"
            ),
            Self::RateLimited { retry_after: None } => {
                formatter.write_str("Mastodon rate limited; retry with backoff")
            }
            Self::ResponseTooLarge => formatter
                .write_str("Mastodon response exceeds the 4 MiB safety limit; polling paused"),
            Self::Unauthorized => formatter.write_str("Mastodon access token is invalid"),
            Self::Forbidden => formatter.write_str("Mastodon permission denied"),
            Self::NotFound => formatter.write_str("Mastodon resource not found"),
            Self::Http { status } => write!(formatter, "Mastodon HTTP status {status}"),
            Self::Malformed => formatter.write_str("invalid Mastodon API response"),
            Self::Network => formatter.write_str("Mastodon transport error (details redacted)"),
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
pub trait MastodonTransport: Send + Sync {
    /// Fetch a bounded page of mention notifications. `max_id` is the exclusive
    /// backward cursor copied from the official `Link` header; emo never parses
    /// or orders notification ids itself.
    async fn mention_notifications(
        &self,
        max_id: Option<&str>,
    ) -> Result<NotificationPage, TransportError>;

    async fn create_status(
        &self,
        text: &str,
        reply_to: &str,
        visibility: &str,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    base_url: String,
    access_token: zeroize::Zeroizing<String>,
}

impl HttpTransport {
    pub fn new(config: &MastodonConfig) -> Result<Self, emo_core::EmoError> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(concat!("emo-mastodon/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| {
                emo_core::EmoError::Channel("cannot initialize Mastodon HTTP client".into())
            })?;
        Ok(Self {
            client,
            base_url: config.base_url().to_owned(),
            access_token: zeroize::Zeroizing::new(config.access_token().to_owned()),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn response_json(
        &self,
        request: reqwest::RequestBuilder,
        include_next_link: bool,
    ) -> Result<(zeroize::Zeroizing<Vec<u8>>, Option<String>), TransportError> {
        let response = request
            .bearer_auth(self.access_token.as_str())
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        if status == 429 {
            return Err(TransportError::RateLimited { retry_after });
        }
        if status == 401 {
            return Err(TransportError::Unauthorized);
        }
        if status == 403 {
            return Err(TransportError::Forbidden);
        }
        if status == 404 {
            return Err(TransportError::NotFound);
        }
        if !(200..300).contains(&status) {
            return Err(TransportError::Http { status });
        }
        let next_max_id = if include_next_link {
            next_max_id_from_headers(&self.base_url, response.headers())?
        } else {
            None
        };
        let bytes = read_limited(response).await?;
        Ok((bytes, next_max_id))
    }
}

#[async_trait]
impl MastodonTransport for HttpTransport {
    async fn mention_notifications(
        &self,
        max_id: Option<&str>,
    ) -> Result<NotificationPage, TransportError> {
        let mut query = vec![("limit", NOTIFICATION_LIMIT.to_string())];
        query.push(("types[]", "mention".to_owned()));
        if let Some(id) = max_id {
            if !valid_cursor(id) {
                return Err(TransportError::Malformed);
            }
            query.push(("max_id", id.to_owned()));
        }
        let request = self
            .client
            .get(self.url("/api/v1/notifications"))
            .query(&query);
        let (bytes, next_max_id) = self.response_json(request, true).await?;
        let mut page = parse_notifications_bytes(&bytes)?;
        page.next_max_id = next_max_id;
        Ok(page)
    }

    async fn create_status(
        &self,
        text: &str,
        reply_to: &str,
        visibility: &str,
    ) -> Result<String, TransportError> {
        if text.is_empty() || text.len() > MAX_TEXT_BYTES || !valid_cursor(reply_to) {
            return Err(TransportError::Malformed);
        }
        if !matches!(visibility, "public" | "unlisted" | "private" | "direct") {
            return Err(TransportError::Malformed);
        }
        let request = self.client.post(self.url("/api/v1/statuses")).form(&[
            ("status", text),
            ("visibility", visibility),
            ("in_reply_to_id", reply_to),
        ]);
        let (bytes, _) = self.response_json(request, false).await?;
        let mut value: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransportError::Malformed)?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| valid_cursor(id))
            .map(str::to_owned)
            .ok_or(TransportError::Malformed);
        zeroize_json(&mut value);
        id
    }
}

fn valid_cursor(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn next_max_id_from_headers(
    base_url: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<Option<String>, TransportError> {
    let mut found = None;
    for value in headers.get_all(LINK) {
        let value = value.to_str().map_err(|_| TransportError::Malformed)?;
        let next = next_max_id_from_link(base_url, value)?;
        if next.is_some() {
            if found.is_some() {
                return Err(TransportError::Malformed);
            }
            found = next;
        }
    }
    Ok(found)
}

fn next_max_id_from_link(base_url: &str, value: &str) -> Result<Option<String>, TransportError> {
    let mut found = None;
    for segment in value.split(',') {
        let mut pieces = segment.split(';');
        let target = pieces.next().unwrap_or("").trim();
        let mut rel_next = false;
        for piece in pieces {
            let piece = piece.trim();
            if piece.eq_ignore_ascii_case("rel=\"next\"") || piece.eq_ignore_ascii_case("rel=next")
            {
                if rel_next {
                    return Err(TransportError::Malformed);
                }
                rel_next = true;
            }
        }
        if !rel_next {
            continue;
        }
        if found.is_some() {
            return Err(TransportError::Malformed);
        }
        found = Some(next_link_max_id(base_url, target)?);
    }
    Ok(found)
}

fn next_link_max_id(base_url: &str, target: &str) -> Result<String, TransportError> {
    let target = target
        .strip_prefix('<')
        .and_then(|target| target.strip_suffix('>'))
        .ok_or(TransportError::Malformed)?;
    let base = Url::parse(base_url).map_err(|_| TransportError::Malformed)?;
    let next = Url::parse(target).map_err(|_| TransportError::Malformed)?;
    if next.scheme() != "https"
        || next.origin() != base.origin()
        || next.path() != "/api/v1/notifications"
        || next.username() != ""
        || next.password().is_some()
        || next.fragment().is_some()
    {
        return Err(TransportError::Malformed);
    }
    let mut ids = next
        .query_pairs()
        .filter(|(key, _)| key == "max_id")
        .map(|(_, value)| value.into_owned());
    let id = ids.next().ok_or(TransportError::Malformed)?;
    if ids.next().is_some() || !valid_cursor(&id) {
        return Err(TransportError::Malformed);
    }
    Ok(id)
}

pub async fn read_limited(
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

pub fn parse_notifications_bytes(bytes: &[u8]) -> Result<NotificationPage, TransportError> {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| TransportError::Malformed)?;
    let result = crate::normalize::parse_notifications_response(&value)
        .map_err(|_| TransportError::Malformed);
    zeroize_json(&mut value);
    result
}

fn zeroize_json(value: &mut Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(string) => string.zeroize(),
        Value::Array(values) => values.iter_mut().for_each(zeroize_json),
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                zeroize_json(&mut value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn request_uses_only_documented_mention_polling_parameters() {
        let config = MastodonConfig::new(
            "https://mastodon.example",
            "synthetic-token",
            false,
            crate::normalize::StatusVisibility::Unlisted,
            [],
            Duration::from_millis(10_000),
        );
        let transport = HttpTransport::new(&config).unwrap();
        let request = transport
            .client
            .get(transport.url("/api/v1/notifications"))
            .query(&[
                ("limit", "40"),
                ("types[]", "mention"),
                ("max_id", "opaque-41"),
            ])
            .build()
            .unwrap();
        assert_eq!(request.url().host_str(), Some("mastodon.example"));
        assert_eq!(request.url().path(), "/api/v1/notifications");
        assert_eq!(
            request.url().query_pairs().collect::<Vec<_>>(),
            vec![
                ("limit".into(), "40".into()),
                ("types[]".into(), "mention".into()),
                ("max_id".into(), "opaque-41".into()),
            ]
        );
    }

    #[test]
    fn official_next_link_is_validated_without_interpreting_ids() {
        assert_eq!(
            next_max_id_from_link(
                "https://mastodon.example",
                "<https://mastodon.example/api/v1/notifications?max_id=opaque-41&types%5B%5D=mention>; rel=\"next\"",
            )
            .unwrap(),
            Some("opaque-41".to_owned())
        );
        assert_eq!(
            next_max_id_from_link(
                "https://mastodon.example",
                "<https://mastodon.example/api/v1/notifications?max_id=40>; rel=\"prev\"",
            )
            .unwrap(),
            None
        );
        for value in [
            "<https://other.example/api/v1/notifications?max_id=41>; rel=\"next\"",
            "<https://mastodon.example/api/v1/statuses?max_id=41>; rel=\"next\"",
            "<https://mastodon.example/api/v1/notifications>; rel=\"next\"",
            "<https://mastodon.example/api/v1/notifications?max_id=41>; rel=\"next\"; rel=\"next\"",
        ] {
            assert!(next_max_id_from_link("https://mastodon.example", value).is_err());
        }
    }

    #[test]
    fn oversized_or_non_array_responses_fail_closed() {
        assert_eq!(
            parse_notifications_bytes(&vec![b'x'; MAX_RESPONSE_BYTES + 1]).unwrap_err(),
            TransportError::ResponseTooLarge
        );
        assert_eq!(
            parse_notifications_bytes(br#"{"error":"private"}"#).unwrap_err(),
            TransportError::Malformed
        );
    }

    #[test]
    fn errors_never_include_response_details() {
        assert!(!TransportError::Network.to_string().contains("http"));
        assert!(!TransportError::Malformed.to_string().contains("private"));
    }

    fn local_transport(address: std::net::SocketAddr) -> HttpTransport {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        HttpTransport {
            client,
            base_url: format!("http://{address}"),
            access_token: zeroize::Zeroizing::new("synthetic-token".to_owned()),
        }
    }

    async fn read_request(stream: &mut TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        let header_end = loop {
            let count = stream.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "mock peer closed before request headers");
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
        let content_length = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        });
        if let Some(content_length) = content_length {
            while bytes.len() < header_end + content_length {
                let count = stream.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0, "mock peer closed before request body");
                bytes.extend_from_slice(&buffer[..count]);
            }
        }
        String::from_utf8(bytes).unwrap()
    }

    async fn spawn_mock_server(
        body: &'static str,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            request
        });
        (address, task)
    }

    #[tokio::test]
    async fn mock_server_receives_official_bearer_notification_request() {
        let (address, server) = spawn_mock_server(
            r#"[{"id":"43","type":"mention","created_at":"2026-12-06T12:35:00.000Z","account":{"id":"7"},"status":{"id":"99","account":{"id":"7"},"mentions":[],"content":"<p>synthetic</p>"}}]"#,
        )
        .await;
        let page = local_transport(address)
            .mention_notifications(None)
            .await
            .unwrap();
        assert_eq!(page.notifications.len(), 1);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /api/v1/notifications?"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer synthetic-token")
        );
        assert!(request.contains("types%5B%5D=mention") || request.contains("types[]=mention"));
        assert!(request.contains("limit=40"));
    }

    #[tokio::test]
    async fn mock_server_receives_official_status_form() {
        let (address, server) = spawn_mock_server(r#"{"id":"1000"}"#).await;
        let id = local_transport(address)
            .create_status("synthetic outbound", "99", "unlisted")
            .await
            .unwrap();
        assert_eq!(id, "1000");
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /api/v1/statuses HTTP/1.1"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer synthetic-token")
        );
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("content-type: application/x-www-form-urlencoded")
        );
        let form = url::form_urlencoded::parse(body.as_bytes())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            form.get("status").map(String::as_str),
            Some("synthetic outbound")
        );
        assert_eq!(form.get("visibility").map(String::as_str), Some("unlisted"));
        assert_eq!(form.get("in_reply_to_id").map(String::as_str), Some("99"));
    }
}
