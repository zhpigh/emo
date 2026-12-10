//! Receive-only Matrix `/sync` over an explicitly granted private Unix socket.
//! The fixed HTTP origin never reaches DNS or TCP; there is no live transport.

use std::{
    collections::{BTreeSet, VecDeque},
    env, fs,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::PathBuf,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use emo_core::{Envelope, MessageKind};
use emo_plugin_host::zeroize_json_strings;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use zeroize::Zeroizing;

const MAX_PAGE_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 128;
const MAX_ROOMS: usize = 16;
const MAX_CURSOR_BYTES: usize = 4096;
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_WAIT_MS: u64 = 1000;
const REQUEST_DEADLINE: Duration = Duration::from_millis(1800);
const IDLE_BACKOFF: Duration = Duration::from_millis(100);
const SYNC_URL: &str = "http://matrix-fixture.invalid/_matrix/client/v3/sync";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    MissingConfig,
    InvalidConfig,
    Rejected,
    TooLarge,
    InvalidPage,
    Limited,
    Transport,
}

impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::MissingConfig => "missing_config",
            Self::InvalidConfig => "invalid_config",
            Self::Rejected => "sync_rejected",
            Self::TooLarge => "sync_too_large",
            Self::InvalidPage => "sync_invalid_page",
            Self::Limited => "sync_limited",
            Self::Transport => "connect_failed",
        }
    }
}

struct WipeJson(Value);

impl Drop for WipeJson {
    fn drop(&mut self) {
        zeroize_json_strings(&mut self.0);
    }
}

struct Event {
    envelope: Envelope,
    text: Zeroizing<String>,
}

struct Page {
    next: Zeroizing<String>,
    events: VecDeque<Event>,
}

pub(super) struct SyncFixture(Option<Result<Poller, Failure>>);

impl SyncFixture {
    pub(super) fn from_env() -> Self {
        Self(match env::var("EMO_MATRIX_PILOT_SYNC_FIXTURE").as_deref() {
            Err(&env::VarError::NotPresent) => None,
            Ok("1") => Some(Poller::from_env()),
            _ => Some(Err(Failure::InvalidConfig)),
        })
    }

    pub(super) async fn poll(&mut self, wait_ms: u64) -> Option<Result<Value, &'static str>> {
        Some(match self.0.as_mut()? {
            Ok(poller) => poller.poll(wait_ms).await.map_err(Failure::code),
            Err(error) => Err(error.code()),
        })
    }
}

struct Poller {
    client: Client,
    token: Zeroizing<String>,
    rooms: BTreeSet<String>,
    own_user: String,
    since: Option<Zeroizing<String>>,
    page: Option<Page>,
}

impl Poller {
    fn from_env() -> Result<Self, Failure> {
        let socket = PathBuf::from(required("EMO_MATRIX_PILOT_SYNC_SOCKET")?);
        let parent = socket.parent().ok_or(Failure::InvalidConfig)?;
        let parent_mode = fs::symlink_metadata(parent).map_err(|_| Failure::InvalidConfig)?;
        let socket_mode = fs::symlink_metadata(&socket).map_err(|_| Failure::InvalidConfig)?;
        if !socket.is_absolute()
            || !parent_mode.is_dir()
            || parent_mode.permissions().mode() & 0o777 != 0o700
            || !socket_mode.file_type().is_socket()
            || socket_mode.permissions().mode() & 0o777 != 0o600
        {
            return Err(Failure::InvalidConfig);
        }
        let token = Zeroizing::new(required("EMO_MATRIX_PILOT_SYNC_TOKEN")?);
        if token.len() > 256
            || !token.starts_with("matrix-fixture-")
            || token.len() == "matrix-fixture-".len()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(Failure::InvalidConfig);
        }
        let raw_rooms = required("EMO_MATRIX_PILOT_SYNC_ROOMS")?;
        let mut rooms = BTreeSet::new();
        for room in raw_rooms.split(',') {
            if rooms.len() == MAX_ROOMS || !reference(room, '!') || !rooms.insert(room.to_owned()) {
                return Err(Failure::InvalidConfig);
            }
        }
        let own_user = required("EMO_MATRIX_PILOT_SYNC_USER")?;
        if !user_id(&own_user) {
            return Err(Failure::InvalidConfig);
        }
        let client = Client::builder()
            .unix_socket(socket)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(REQUEST_DEADLINE)
            .build()
            .map_err(|_| Failure::InvalidConfig)?;
        Ok(Self {
            client,
            token,
            rooms,
            own_user,
            since: None,
            page: None,
        })
    }

    async fn poll(&mut self, wait_ms: u64) -> Result<Value, Failure> {
        if let Some(mut page) = self.page.take() {
            if let Some(event) = page.events.pop_front() {
                self.page = Some(page);
                return Ok(event_result(event));
            }
            // In the production daemon the next poll follows handling of the
            // preceding event, but v1 cannot tell this child whether it was
            // accepted. This is not a durable/acknowledged delivery cursor.
            self.since = Some(page.next);
        }
        let mut page = self.fetch(wait_ms.min(MAX_WAIT_MS)).await?;
        if self.since.as_deref().map(String::as_str) == Some(page.next.as_str()) {
            if !page.events.is_empty() {
                return Err(Failure::InvalidPage);
            }
            tokio::time::sleep(IDLE_BACKOFF).await;
            return Ok(Value::Null);
        }
        if let Some(event) = page.events.pop_front() {
            self.page = Some(page);
            Ok(event_result(event))
        } else {
            self.since = Some(page.next);
            tokio::time::sleep(IDLE_BACKOFF).await;
            Ok(Value::Null)
        }
    }

    async fn fetch(&self, timeout_ms: u64) -> Result<Page, Failure> {
        let filter = json!({"room": {"rooms": self.rooms, "timeline": {"limit": MAX_EVENTS / self.rooms.len()}}});
        let mut url = Url::parse(SYNC_URL).map_err(|_| Failure::InvalidConfig)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("timeout", &timeout_ms.to_string());
            query.append_pair("filter", &filter.to_string());
            if let Some(since) = &self.since {
                query.append_pair("since", since);
            }
        }
        let mut response = self
            .client
            .get(url)
            .bearer_auth(self.token.as_str())
            .send()
            .await
            .map_err(|_| Failure::Transport)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(Failure::Rejected);
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_PAGE_BYTES as u64)
        {
            return Err(Failure::TooLarge);
        }
        // Preallocate the hard bound so growth cannot leave copies of earlier
        // chunks in freed allocations; the owned buffer is wiped on every exit.
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_PAGE_BYTES));
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transport)? {
            if chunk.len() > MAX_PAGE_BYTES - bytes.len() {
                return Err(Failure::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        let parsed = WipeJson(serde_json::from_slice(&bytes).map_err(|_| Failure::InvalidPage)?);
        parse_page(&parsed.0, &self.rooms, &self.own_user)
    }
}

fn required(name: &str) -> Result<String, Failure> {
    env::var(name).map_err(|error| match error {
        env::VarError::NotPresent => Failure::MissingConfig,
        env::VarError::NotUnicode(_) => Failure::InvalidConfig,
    })
}

fn reference(value: &str, sigil: char) -> bool {
    value.len() <= 255
        && value
            .strip_prefix(sigil)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_graphic()))
}

fn user_id(value: &str) -> bool {
    reference(value, '@')
        && value[1..]
            .split_once(':')
            .is_some_and(|(local, server)| !local.is_empty() && !server.is_empty())
}

fn parse_page(value: &Value, rooms: &BTreeSet<String>, own_user: &str) -> Result<Page, Failure> {
    let next = value
        .get("next_batch")
        .and_then(Value::as_str)
        .filter(|cursor| {
            !cursor.is_empty()
                && cursor.len() <= MAX_CURSOR_BYTES
                && !cursor.chars().any(char::is_control)
        })
        .ok_or(Failure::InvalidPage)?;
    let mut page = Page {
        next: Zeroizing::new(next.to_owned()),
        events: VecDeque::new(),
    };
    let Some(rooms_value) = value.get("rooms") else {
        return Ok(page);
    };
    let room_data = rooms_value.as_object().ok_or(Failure::InvalidPage)?;
    let Some(join) = room_data.get("join") else {
        return Ok(page);
    };
    let mut total = 0;
    for (room_id, room) in join.as_object().ok_or(Failure::InvalidPage)? {
        if !reference(room_id, '!') {
            return Err(Failure::InvalidPage);
        }
        let room = room.as_object().ok_or(Failure::InvalidPage)?;
        let Some(timeline) = room.get("timeline") else {
            continue;
        };
        match timeline.get("limited").and_then(Value::as_bool) {
            Some(false) => {}
            Some(true) => return Err(Failure::Limited),
            None => return Err(Failure::InvalidPage),
        }
        let events = timeline
            .get("events")
            .and_then(Value::as_array)
            .ok_or(Failure::InvalidPage)?;
        total += events.len();
        if total > MAX_EVENTS {
            return Err(Failure::TooLarge);
        }
        if rooms.contains(room_id) {
            for event in events {
                if let Some(event) = parse_event(event, room_id, own_user)? {
                    page.events.push_back(event);
                }
            }
        }
    }
    Ok(page)
}

fn parse_event(event: &Value, room_id: &str, own_user: &str) -> Result<Option<Event>, Failure> {
    if event
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Failure::InvalidPage)?
        != "m.room.message"
    {
        return Ok(None);
    }
    // In /sync the enclosing map supplies the room. If present, an explicit
    // event room must agree; it cannot override the local exact room filter.
    if event
        .get("room_id")
        .is_some_and(|id| id.as_str() != Some(room_id))
    {
        return Err(Failure::InvalidPage);
    }
    let event_id = event
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|id| reference(id, '$'))
        .ok_or(Failure::InvalidPage)?;
    let sender = event
        .get("sender")
        .and_then(Value::as_str)
        .filter(|id| user_id(id))
        .ok_or(Failure::InvalidPage)?;
    let timestamp = event
        .get("origin_server_ts")
        .and_then(Value::as_i64)
        .filter(|ts| *ts > 0)
        .ok_or(Failure::InvalidPage)?;
    let unsigned = event
        .get("unsigned")
        .map(|value| value.as_object().ok_or(Failure::InvalidPage))
        .transpose()?;
    if sender == own_user || unsigned.is_some_and(|value| value.contains_key("redacted_because")) {
        return Ok(None);
    }
    let content = event
        .get("content")
        .and_then(Value::as_object)
        .ok_or(Failure::InvalidPage)?;
    if content.get("msgtype").and_then(Value::as_str) != Some("m.text") {
        return Ok(None);
    }
    let text = content
        .get("body")
        .and_then(Value::as_str)
        .ok_or(Failure::InvalidPage)?;
    if text.is_empty() || text.len() > MAX_TEXT_BYTES {
        return Ok(None);
    }
    let mut envelope = Envelope::new(
        "matrix-pilot",
        room_id,
        event_id,
        sender,
        MessageKind::Text,
        text.len(),
        None,
        Vec::new(),
    );
    envelope.timestamp = timestamp;
    Ok(Some(Event {
        envelope,
        text: Zeroizing::new(text.to_owned()),
    }))
}

fn event_result(event: Event) -> Value {
    json!({"envelope": event.envelope, "body_base64": STANDARD.encode(event.text.as_bytes())})
}
