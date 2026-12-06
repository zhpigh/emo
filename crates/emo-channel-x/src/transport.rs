//! Official `api.x.com` DM transport.
//!
//! Only the documented DM endpoints are reachable from here. The base URL is
//! fixed, redirects are refused so a bearer token can never be forwarded to
//! another host, and every response body is read under a hard byte cap.
//!
//! Rate-limit handling follows the official guidance: honour `retry-after`
//! and retain reset-header snapshots. Sends are never retried
//! blindly; an outcome that cannot be classified is reported as ambiguous so
//! the caller can reconcile instead of duplicating a message.

use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use emo_core::EmoError;
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

use crate::config::XConfig;
use crate::model::{
    DmEventPage, DmSendEnvelope, SendTarget, is_valid_conversation_id, is_valid_event_id,
};

/// Hard cap on a single API response body. DM pages are small; anything
/// larger is a sign of something other than the documented endpoint.
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

const USER_AGENT: &str = concat!("emo-x/", env!("CARGO_PKG_VERSION"));

/// The rate-limit snapshot X returns in response headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RateLimitSnapshot {
    pub limit: Option<u32>,
    pub remaining: Option<u32>,
    pub reset_unix_seconds: Option<i64>,
    pub user_limit_24h: Option<u32>,
    pub user_remaining_24h: Option<u32>,
    pub user_reset_24h_unix_seconds: Option<i64>,
    pub app_limit_24h: Option<u32>,
    pub app_remaining_24h: Option<u32>,
    pub app_reset_24h_unix_seconds: Option<i64>,
}

impl RateLimitSnapshot {
    /// The latest reset among exhausted windows, which is the earliest moment
    /// every exhausted quota permits another request.
    pub fn next_allowed_unix_seconds(&self, now_unix_seconds: i64) -> Option<i64> {
        let candidates = [
            (self.remaining == Some(0))
                .then_some(self.reset_unix_seconds)
                .flatten(),
            (self.user_remaining_24h == Some(0))
                .then_some(self.user_reset_24h_unix_seconds)
                .flatten(),
            (self.app_remaining_24h == Some(0))
                .then_some(self.app_reset_24h_unix_seconds)
                .flatten(),
        ];
        candidates
            .into_iter()
            .flatten()
            .filter(|reset| *reset > now_unix_seconds)
            .max()
    }

    /// True when the headers show the credential is out of budget.
    pub fn exhausted(&self) -> bool {
        self.remaining == Some(0)
            || self.user_remaining_24h == Some(0)
            || self.app_remaining_24h == Some(0)
    }
}

/// Why an API call failed, in terms the channel can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XApiError {
    /// The credential is out of quota. The request was not processed.
    RateLimited {
        retry_after_seconds: u64,
        reset_unix_seconds: Option<i64>,
    },
    /// The request was rejected. Nothing was sent.
    Rejected {
        status: u16,
        problem: Option<String>,
    },
    /// The request may or may not have been processed. The caller must
    /// reconcile before sending again.
    Ambiguous { detail: &'static str },
    /// The request never reached X. Nothing was sent.
    NotSent { detail: String },
    /// The response could not be understood.
    Malformed,
}

impl std::fmt::Display for XApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited {
                retry_after_seconds,
                reset_unix_seconds,
            } => write!(
                f,
                "X API is rate limited (retry after {retry_after_seconds}s, reset {reset_unix_seconds:?})"
            ),
            Self::Rejected { status, problem } => {
                write!(f, "X API rejected the request with HTTP {status}")?;
                if let Some(problem) = problem {
                    write!(f, " ({problem})")?;
                }
                Ok(())
            }
            Self::Ambiguous { detail } => {
                write!(f, "X send outcome is ambiguous: {detail}")
            }
            Self::NotSent { detail } => write!(f, "X request was not sent: {detail}"),
            Self::Malformed => write!(f, "X API response was malformed"),
        }
    }
}

impl From<XApiError> for EmoError {
    fn from(error: XApiError) -> Self {
        EmoError::Channel(error.to_string())
    }
}

/// Which documented read route to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventQuery {
    /// `GET /2/dm_events` - every conversation of the authenticated user.
    AllConversations,
    /// `GET /2/dm_conversations/{dm_conversation_id}/dm_events`
    Conversation(String),
    /// `GET /2/dm_conversations/with/{participant_id}/dm_events`
    Participant(String),
}

impl EventQuery {
    /// The documented path for this query.
    pub fn path(&self) -> String {
        match self {
            Self::AllConversations => "/2/dm_events".to_owned(),
            Self::Conversation(id) => {
                format!("/2/dm_conversations/{}/dm_events", url_segment(id))
            }
            Self::Participant(id) => {
                format!("/2/dm_conversations/with/{}/dm_events", url_segment(id))
            }
        }
    }
}

/// Percent-encode one path segment. X identifiers are numeric or a numeric
/// pair, but encoding keeps a hostile identifier from reshaping the path.
fn url_segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The result of a documented send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendOutcome {
    pub dm_conversation_id: String,
    pub dm_event_id: String,
}

/// The transport seam. Tests replace it with a mock; production uses
/// [`HttpTransport`].
#[async_trait]
pub trait XTransport: Send + Sync {
    /// Read one page of DM events.
    async fn fetch_events(
        &self,
        query: &EventQuery,
        pagination_token: Option<&str>,
        max_results: usize,
    ) -> Result<(DmEventPage, RateLimitSnapshot), XApiError>;

    /// Send one text message. Implementations must never retry a send on
    /// their own.
    async fn send_text(&self, target: &SendTarget, text: &str) -> Result<SendOutcome, XApiError>;
}

pub struct HttpTransport {
    config: XConfig,
    http: reqwest::Client,
}

impl HttpTransport {
    pub fn new(config: XConfig) -> Result<Self, EmoError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(USER_AGENT)
            // Credential- and body-bearing requests must never be rerouted by
            // ambient HTTP(S)_PROXY/ALL_PROXY or OS proxy configuration.
            .no_proxy()
            // A bearer token must never be forwarded to a redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build X HTTP client".into()))?;
        Ok(Self { config, http })
    }

    fn url(&self, path: &str) -> Result<Url, XApiError> {
        let mut url = Url::parse(self.config.api_base()).map_err(|_| XApiError::Malformed)?;
        {
            let mut segments = url.path_segments_mut().map_err(|_| XApiError::Malformed)?;
            segments.pop_if_empty();
            for segment in path.split('/').filter(|part| !part.is_empty()) {
                segments.push(segment);
            }
        }
        Ok(url)
    }

    async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<(reqwest::Response, RateLimitSnapshot), XApiError> {
        let mut url = self.url(path)?;
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(k, v)| (*k, v.as_str())));
        let response = self
            .http
            .get(url)
            .bearer_auth(self.config.access_token().as_str())
            .send()
            .await
            .map_err(classify_request_error)?;
        let snapshot = rate_limit_snapshot(response.headers());
        Ok((response, snapshot))
    }

    async fn read_bounded(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, XApiError> {
        if let Some(length) = response.content_length()
            && length as usize > MAX_RESPONSE_BYTES
        {
            return Err(XApiError::Malformed);
        }
        let mut stream = response.bytes_stream();
        // Reserve the full cap once so growth cannot leave earlier plaintext
        // allocations behind when a response is assembled.
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_RESPONSE_BYTES));
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|_| XApiError::Ambiguous {
                detail: "response was truncated",
            })?;
            let mut chunk = BytesMut::from(chunk);
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                chunk.as_mut().zeroize();
                return Err(XApiError::Malformed);
            }
            bytes.extend_from_slice(&chunk);
            // reqwest yields shared byte buffers. When ownership is unique this
            // wipes the transport chunk in place; shared clones remain owned by
            // the HTTP stack, but emo never retains a non-zeroizing copy.
            chunk.as_mut().zeroize();
        }
        Ok(bytes)
    }
}

/// Classify a reqwest failure into "definitely not sent" or "ambiguous".
///
/// A connection failure means the request never reached X. A timeout or a
/// broken stream after the request was written leaves the outcome unknown,
/// and the message may or may not exist on X.
fn classify_request_error(error: reqwest::Error) -> XApiError {
    if error.is_connect() || error.is_builder() {
        return XApiError::NotSent {
            detail: "connection to api.x.com could not be established".into(),
        };
    }
    let detail = if error.is_timeout() {
        "the request timed out after it was sent"
    } else {
        "the request outcome could not be determined"
    };
    XApiError::Ambiguous { detail }
}

/// Read the documented rate-limit headers. Missing headers are simply absent.
pub fn rate_limit_snapshot(headers: &reqwest::header::HeaderMap) -> RateLimitSnapshot {
    fn get_u32(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u32> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
    }
    fn get_i64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<i64> {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok())
    }
    RateLimitSnapshot {
        limit: get_u32(headers, "x-rate-limit-limit"),
        remaining: get_u32(headers, "x-rate-limit-remaining"),
        reset_unix_seconds: get_i64(headers, "x-rate-limit-reset"),
        user_limit_24h: get_u32(headers, "x-user-limit-24hour-limit"),
        user_remaining_24h: get_u32(headers, "x-user-limit-24hour-remaining"),
        user_reset_24h_unix_seconds: get_i64(headers, "x-user-limit-24hour-reset"),
        app_limit_24h: get_u32(headers, "x-app-limit-24hour-limit"),
        app_remaining_24h: get_u32(headers, "x-app-limit-24hour-remaining"),
        app_reset_24h_unix_seconds: get_i64(headers, "x-app-limit-24hour-reset"),
    }
}

/// Read the documented `retry-after` header, in seconds.
pub fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

#[derive(Deserialize)]
struct ProblemResponse {
    #[serde(default)]
    errors: Option<Vec<Problem>>,
}

#[derive(Deserialize)]
struct Problem {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "deserialize_optional_zeroizing_string"
    )]
    kind: Option<Zeroizing<String>>,
}

fn deserialize_optional_zeroizing_string<'de, D>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|value| value.map(Zeroizing::new))
}

/// Summarize a documented problem list without quoting message content.
fn problem_summary(bytes: &[u8]) -> Option<String> {
    let response: ProblemResponse = serde_json::from_slice(bytes).ok()?;
    let kind = response.errors?.into_iter().next()?.kind?;
    let kind = kind.rsplit('/').next().unwrap_or(kind.as_str());
    // Problem types are machine identifiers, but the response is still
    // untrusted. Permit only a bounded slug so an echoed body can never become
    // a log field.
    let safe = !kind.is_empty()
        && kind.len() <= 64
        && kind
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    Some(if safe {
        kind.to_owned()
    } else {
        "unknown".into()
    })
}

#[derive(Serialize)]
struct SendText<'a> {
    text: &'a str,
}

fn retry_after_for_snapshot(
    headers: &reqwest::header::HeaderMap,
    snapshot: RateLimitSnapshot,
    now_unix_seconds: i64,
) -> u64 {
    let mut wait = retry_after_seconds(headers).unwrap_or(DEFAULT_RETRY_AFTER_SECONDS);
    if let Some(reset) = snapshot.next_allowed_unix_seconds(now_unix_seconds) {
        wait = wait.max(reset.saturating_sub(now_unix_seconds) as u64);
    }
    wait
}

/// Documented DM event fields required by the adapter's inline event model.
/// `sender_id` and `participant_ids` are valid event fields as well as expansion
/// values; requesting them only as expansions does not populate these fields.
pub(crate) const DM_EVENT_FIELDS: &str =
    "attachments,created_at,dm_conversation_id,event_type,id,participant_ids,sender_id,text";

/// Request the corresponding User objects as documented expansions. The adapter
/// currently consumes the inline ids above and ignores expansion payloads.
pub(crate) const DM_EVENT_EXPANSIONS: &str = "participant_ids,sender_id";

#[async_trait]
impl XTransport for HttpTransport {
    async fn fetch_events(
        &self,
        query: &EventQuery,
        pagination_token: Option<&str>,
        max_results: usize,
    ) -> Result<(DmEventPage, RateLimitSnapshot), XApiError> {
        let mut params: Vec<(&str, String)> = vec![
            ("max_results", max_results.to_string()),
            ("dm_event.fields", DM_EVENT_FIELDS.into()),
            ("expansions", DM_EVENT_EXPANSIONS.into()),
        ];
        if let Some(token) = pagination_token {
            params.push(("pagination_token", token.to_owned()));
        }
        let (response, snapshot) = self.get(&query.path(), &params).await?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = retry_after_for_snapshot(
                response.headers(),
                snapshot,
                emo_core::now_unix_ms() / 1_000,
            );
            return Err(XApiError::RateLimited {
                retry_after_seconds: retry_after,
                reset_unix_seconds: snapshot.reset_unix_seconds,
            });
        }
        if !status.is_success() {
            return Err(XApiError::Rejected {
                status: status.as_u16(),
                problem: None,
            });
        }
        let bytes = Self::read_bounded(response).await?;
        if let Some(problem) = problem_summary(&bytes) {
            return Err(XApiError::Rejected {
                status: status.as_u16(),
                problem: Some(problem),
            });
        }
        // Deserialize directly from the zeroizing response buffer. Individual
        // MessageCreate routing validity is deliberately classified by the
        // poller so one malformed event cannot reject an otherwise readable
        // page, while an undecodable item still rejects the whole page.
        let page: DmEventPage = serde_json::from_slice(&bytes).map_err(|_| XApiError::Malformed)?;
        Ok((page, snapshot))
    }

    async fn send_text(&self, target: &SendTarget, text: &str) -> Result<SendOutcome, XApiError> {
        let path = match target {
            SendTarget::Participant(id) => {
                format!("/2/dm_conversations/with/{}/messages", url_segment(id))
            }
            SendTarget::Conversation(id) => {
                format!("/2/dm_conversations/{}/messages", url_segment(id))
            }
        };
        // Serialize straight into a zeroizing buffer. json! would first build
        // an ordinary String containing the body. Bytes::from_owner transfers
        // the zeroizing allocation to reqwest so it is wiped when the request
        // body is dropped.
        let mut body = Zeroizing::new(Vec::with_capacity(
            text.len().saturating_mul(6).saturating_add(32),
        ));
        serde_json::to_writer(&mut *body, &SendText { text }).map_err(|_| XApiError::Malformed)?;
        let response = self
            .http
            .post(self.url(&path).map_err(|_| XApiError::Malformed)?)
            .bearer_auth(self.config.access_token().as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(Bytes::from_owner(body))
            .send()
            .await
            .map_err(classify_request_error)?;
        let snapshot = rate_limit_snapshot(response.headers());
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = retry_after_for_snapshot(
                response.headers(),
                snapshot,
                emo_core::now_unix_ms() / 1_000,
            );
            return Err(XApiError::RateLimited {
                retry_after_seconds: retry_after,
                reset_unix_seconds: snapshot.reset_unix_seconds,
            });
        }
        if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
            // X may have accepted the DM before a server-side failure or timeout.
            // Do not inspect or trust the error body here: even an unreadable 5xx
            // body leaves the send outcome ambiguous and must never invite a retry.
            return Err(XApiError::Ambiguous {
                detail: "X returned an ambiguous error after the send request",
            });
        }
        if !status.is_success() {
            let problem = match Self::read_bounded(response).await {
                Ok(bytes) => problem_summary(&bytes),
                Err(_) => None,
            };
            return Err(XApiError::Rejected {
                status: status.as_u16(),
                problem,
            });
        }
        let bytes = Self::read_bounded(response)
            .await
            .map_err(|error| match error {
                XApiError::Malformed => XApiError::Ambiguous {
                    detail: "X accepted the send but returned a malformed response",
                },
                other => other,
            })?;
        let envelope: DmSendEnvelope =
            serde_json::from_slice(&bytes).map_err(|_| XApiError::Ambiguous {
                detail: "X accepted the send but returned an invalid response",
            })?;
        let data = envelope.data.ok_or(XApiError::Ambiguous {
            detail: "X accepted the send but returned no event data",
        })?;
        if data.dm_conversation_id.is_empty() || data.dm_event_id.is_empty() {
            return Err(XApiError::Ambiguous {
                detail: "X accepted the send but returned incomplete event data",
            });
        }
        if !is_valid_conversation_id(&data.dm_conversation_id)
            || !is_valid_event_id(&data.dm_event_id)
        {
            return Err(XApiError::Ambiguous {
                detail: "X accepted the send but returned invalid event data",
            });
        }
        Ok(SendOutcome {
            dm_conversation_id: data.dm_conversation_id,
            dm_event_id: data.dm_event_id,
        })
    }
}

/// Fallback wait when a 429 arrives without a `retry-after` header.
pub const DEFAULT_RETRY_AFTER_SECONDS: u64 = 60;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn query_paths_match_the_documented_routes() {
        assert_eq!(EventQuery::AllConversations.path(), "/2/dm_events");
        assert_eq!(
            EventQuery::Conversation("123456789012345".into()).path(),
            "/2/dm_conversations/123456789012345/dm_events"
        );
        assert_eq!(
            EventQuery::Participant("42".into()).path(),
            "/2/dm_conversations/with/42/dm_events"
        );
    }

    #[test]
    fn path_segments_cannot_reshape_the_route() {
        assert_eq!(
            EventQuery::Conversation("../../users".into()).path(),
            "/2/dm_conversations/..%2F..%2Fusers/dm_events"
        );
    }

    #[test]
    fn rate_limit_headers_are_read_when_present() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-rate-limit-limit", "15".parse().unwrap());
        headers.insert("x-rate-limit-remaining", "0".parse().unwrap());
        headers.insert("x-rate-limit-reset", "1700000000".parse().unwrap());
        headers.insert("x-user-limit-24hour-limit", "1440".parse().unwrap());
        headers.insert("x-user-limit-24hour-remaining", "1439".parse().unwrap());
        headers.insert("retry-after", "42".parse().unwrap());
        let snapshot = rate_limit_snapshot(&headers);
        assert_eq!(snapshot.limit, Some(15));
        assert_eq!(snapshot.remaining, Some(0));
        assert_eq!(snapshot.reset_unix_seconds, Some(1_700_000_000));
        assert_eq!(snapshot.user_limit_24h, Some(1440));
        assert_eq!(snapshot.user_remaining_24h, Some(1439));
        assert!(snapshot.exhausted());
        assert_eq!(
            snapshot.next_allowed_unix_seconds(1_699_000_000),
            Some(1_700_000_000)
        );
        assert_eq!(retry_after_seconds(&headers), Some(42));
    }

    #[test]
    fn missing_rate_limit_headers_are_absent_not_zero() {
        let headers = reqwest::header::HeaderMap::new();
        let snapshot = rate_limit_snapshot(&headers);
        assert_eq!(snapshot.limit, None);
        assert_eq!(snapshot.remaining, None);
        assert!(!snapshot.exhausted());
        assert_eq!(snapshot.next_allowed_unix_seconds(1), None);
    }

    #[test]
    fn latest_exhausted_window_reset_controls_the_next_allowed_time() {
        let snapshot = RateLimitSnapshot {
            remaining: Some(0),
            reset_unix_seconds: Some(300),
            user_remaining_24h: Some(10),
            user_reset_24h_unix_seconds: Some(200),
            app_remaining_24h: Some(0),
            app_reset_24h_unix_seconds: Some(400),
            ..RateLimitSnapshot::default()
        };
        // The short window resets first, but the app window remains exhausted
        // until 400, so issuing a request at 300 would still be rate limited.
        assert_eq!(snapshot.next_allowed_unix_seconds(100), Some(400));

        let all_exhausted = RateLimitSnapshot {
            remaining: Some(0),
            reset_unix_seconds: Some(300),
            user_remaining_24h: Some(0),
            user_reset_24h_unix_seconds: Some(500),
            app_remaining_24h: Some(0),
            app_reset_24h_unix_seconds: Some(400),
            ..RateLimitSnapshot::default()
        };
        assert_eq!(all_exhausted.next_allowed_unix_seconds(100), Some(500));

        let non_exhausted = RateLimitSnapshot {
            remaining: Some(5),
            reset_unix_seconds: Some(150),
            user_remaining_24h: Some(1),
            user_reset_24h_unix_seconds: Some(200),
            ..RateLimitSnapshot::default()
        };
        assert_eq!(non_exhausted.next_allowed_unix_seconds(100), None);
    }

    #[test]
    fn problem_summaries_name_the_problem_not_the_content() {
        let value = json!({
            "errors": [{
                "type": "https://api.x.com/2/problems/dm-duplicate-problem",
                "title": "message mentions  it was a duplicate",
                "status": 409
            }]
        });
        assert_eq!(
            problem_summary(&value.to_string()).as_deref(),
            Some("dm-duplicate-problem")
        );
        assert!(
            !problem_summary(&value.to_string())
                .unwrap()
                .contains("message text")
        );
        let hostile = json!({"errors": [{"type": "private message text"}]});
        assert_eq!(
            problem_summary(&hostile.to_string()).as_deref(),
            Some("unknown")
        );
    }
}
