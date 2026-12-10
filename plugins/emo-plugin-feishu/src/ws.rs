use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use emo_proto::{Envelope, MessageKind};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message};
use url::Url;

use crate::config::{CHANNEL_ID, FeishuConfig, is_loopback_host};
use crate::frame::{self, Frame, Header};
use crate::reconnect::ReconnectBudget;
use crate::transport::{FeishuRestClient, now_unix_ms, read_limited};

const ENDPOINT_PATH: &str = "/callback/ws/endpoint";
const MAX_WS_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SPLIT_PARTS: usize = 64;
const PARTS_TTL: Duration = Duration::from_secs(5);
const MAX_DEDUP_IDS: usize = 4_096;

// Endpoint response codes
const CODE_OK: i64 = 0;
const CODE_SYSTEM_BUSY: i64 = 1;
const CODE_INTERNAL_ERROR: i64 = 1_000_040_343;

// Handshake status headers
const HANDSHAKE_FORBIDDEN: i64 = 403;
const HANDSHAKE_AUTH_FAILED: i64 = 514;
const HANDSHAKE_EXCEED_CONN_LIMIT: i64 = 1_000_040_350;

#[derive(Debug, Clone)]
pub struct InboundItem {
    pub envelope: Envelope,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum WsStatusEvent {
    Connected,
    Disconnected { detail: String },
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ClientConfig {
    ping_interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct EndpointResponse {
    code: i64,
    #[serde(default)]
    msg: String,
    data: Option<EndpointData>,
}

#[derive(Debug, Deserialize)]
struct EndpointData {
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(rename = "ClientConfig")]
    client_config: Option<ClientConfig>,
}

#[derive(Debug)]
enum ConnectError {
    Permanent(String),
    Transient(String),
}

struct SplitParts {
    pieces: Vec<Option<Vec<u8>>>,
    total_bytes: usize,
    expires: Instant,
}

#[derive(Default)]
struct DedupRing {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl DedupRing {
    fn insert(&mut self, id: &str) -> bool {
        if self.set.contains(id) {
            return false;
        }
        if self.order.len() >= MAX_DEDUP_IDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.set.remove(&oldest);
        }
        let owned = id.to_string();
        self.set.insert(owned.clone());
        self.order.push_back(owned);
        true
    }
}

pub async fn run_long_connection(
    config: FeishuConfig,
    rest: Arc<FeishuRestClient>,
    inbound_tx: mpsc::Sender<InboundItem>,
    status_tx: mpsc::Sender<WsStatusEvent>,
    mut stop: watch::Receiver<bool>,
) {
    let http = match reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("emo-plugin-feishu/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            let _ = status_tx
                .send(WsStatusEvent::Disconnected {
                    detail: "init_error: failed to build HTTP client".into(),
                })
                .await;
            return;
        }
    };

    let mut budget = ReconnectBudget::new(config.reconnect);
    let mut dedup = DedupRing::default();

    loop {
        if *stop.borrow() {
            break;
        }

        let connect_res = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
                continue;
            }
            res = open_ws_session(&http, &config) => res,
        };

        let disconnect_reason = match connect_res {
            Ok((socket, service_id, ping_interval_secs)) => {
                let _ = status_tx.send(WsStatusEvent::Connected).await;
                let (reason, received_valid_frame) = serve_ws_session(
                    socket,
                    service_id,
                    ping_interval_secs,
                    &rest,
                    &inbound_tx,
                    &mut dedup,
                    &mut stop,
                )
                .await;
                if *stop.borrow() {
                    break;
                }
                if received_valid_frame {
                    budget.reset();
                }
                reason
            }
            Err(ConnectError::Permanent(reason)) => {
                tracing::warn!(reason = %reason, "feishu permanently rejected long connection");
                let _ = status_tx
                    .send(WsStatusEvent::Disconnected {
                        detail: format!("permanent_rejected: {reason}"),
                    })
                    .await;
                break;
            }
            Err(ConnectError::Transient(reason)) => reason,
        };

        tracing::warn!(reason = %disconnect_reason, "feishu long connection interrupted");
        let Some(delay) = budget.next_delay() else {
            let _ = status_tx
                .send(WsStatusEvent::Disconnected {
                    detail: format!(
                        "reconnect_budget_exhausted after {} attempts: {disconnect_reason}",
                        budget.max_attempts()
                    ),
                })
                .await;
            break;
        };

        let _ = status_tx
            .send(WsStatusEvent::Disconnected {
                detail: format!(
                    "reconnecting (attempt {}/{}): {disconnect_reason}",
                    budget.attempts(),
                    budget.max_attempts()
                ),
            })
            .await;

        tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
            }
            () = tokio::time::sleep(delay) => {}
        }
    }
}

type WsSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open_ws_session(
    http: &reqwest::Client,
    config: &FeishuConfig,
) -> Result<(WsSocket, i32, u64), ConnectError> {
    let response = http
        .post(format!("{}{ENDPOINT_PATH}", config.domain_str()))
        .header("locale", "zh")
        .json(&json!({
            "AppID": config.app_id,
            "AppSecret": config.app_secret.as_str(),
        }))
        .send()
        .await
        .map_err(|_| ConnectError::Transient("endpoint HTTP request failed".into()))?;

    let status = response.status();
    let bytes = read_limited(response)
        .await
        .map_err(|e| ConnectError::Transient(e.to_string()))?;

    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ConnectError::Permanent(format!(
            "endpoint HTTP {}",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(ConnectError::Transient(format!(
            "endpoint HTTP {}",
            status.as_u16()
        )));
    }

    let body: EndpointResponse = serde_json::from_slice(&bytes)
        .map_err(|_| ConnectError::Transient("malformed endpoint response".into()))?;
    match body.code {
        CODE_OK => {}
        CODE_SYSTEM_BUSY | CODE_INTERNAL_ERROR => {
            return Err(ConnectError::Transient(format!(
                "endpoint code {}: {}",
                body.code, body.msg
            )));
        }
        code => {
            return Err(ConnectError::Permanent(format!(
                "endpoint code {code}: {}",
                body.msg
            )));
        }
    }

    let data = body
        .data
        .ok_or_else(|| ConnectError::Transient("endpoint response missing data".into()))?;
    let ws_url_raw = data
        .url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| ConnectError::Transient("endpoint response missing URL".into()))?;
    let ws_url = Url::parse(&ws_url_raw)
        .map_err(|_| ConnectError::Transient("invalid WebSocket endpoint URL".into()))?;

    let host = ws_url
        .host_str()
        .ok_or_else(|| ConnectError::Transient("WebSocket URL missing host".into()))?;
    let scheme_ok = match ws_url.scheme() {
        "wss" => true,
        "ws" => config.is_loopback_domain() && is_loopback_host(host),
        _ => false,
    };
    if !scheme_ok || !ws_url.username().is_empty() || ws_url.password().is_some() {
        return Err(ConnectError::Permanent(
            "WebSocket endpoint URL violates scheme/auth policy".into(),
        ));
    }

    let service_id = ws_url
        .query_pairs()
        .find(|(k, _)| k == "service_id")
        .and_then(|(_, v)| v.parse::<i32>().ok())
        .ok_or_else(|| ConnectError::Transient("WebSocket URL missing service_id".into()))?;

    let ping_interval = data
        .client_config
        .and_then(|c| c.ping_interval)
        .unwrap_or(120)
        .clamp(5, 300);

    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
    let (socket, _) = connect_async_with_config(ws_url.as_str(), Some(ws_cfg), false)
        .await
        .map_err(classify_ws_handshake_error)?;

    Ok((socket, service_id, ping_interval))
}

fn classify_ws_handshake_error(err: tungstenite::Error) -> ConnectError {
    if let tungstenite::Error::Http(resp) = &err {
        let header = |key: &str| resp.headers().get(key).and_then(|v| v.to_str().ok());
        if let Some(status_raw) = header("handshake-status")
            && let Ok(code) = status_raw.parse::<i64>()
        {
            let auth = header("handshake-autherrcode").and_then(|v| v.parse::<i64>().ok());
            if code == HANDSHAKE_FORBIDDEN
                || (code == HANDSHAKE_AUTH_FAILED && auth == Some(HANDSHAKE_EXCEED_CONN_LIMIT))
            {
                return ConnectError::Permanent(format!("handshake rejected ({code})"));
            }
            return ConnectError::Transient(format!("handshake status {code}"));
        }
    }
    ConnectError::Transient("WebSocket handshake failed".into())
}

async fn serve_ws_session(
    mut socket: WsSocket,
    service_id: i32,
    mut ping_interval_secs: u64,
    rest: &Arc<FeishuRestClient>,
    inbound_tx: &mpsc::Sender<InboundItem>,
    dedup: &mut DedupRing,
    stop: &mut watch::Receiver<bool>,
) -> (String, bool) {
    let mut parts: HashMap<String, SplitParts> = HashMap::new();
    let mut next_ping = Instant::now() + Duration::from_secs(ping_interval_secs);
    let mut received_valid_frame = false;

    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    let _ = socket.close(None).await;
                    return ("shutdown".into(), received_valid_frame);
                }
            }
            () = sleep_until(next_ping) => {
                let ping = Frame::ping(service_id).encode_to_vec();
                if socket.send(Message::Binary(ping.into())).await.is_err() {
                    return ("ping send failed".into(), received_valid_frame);
                }
                next_ping = Instant::now() + Duration::from_secs(ping_interval_secs);
            }
            msg = socket.next() => {
                match msg {
                    None => return ("stream closed".into(), received_valid_frame),
                    Some(Err(_)) => return ("stream receive error".into(), received_valid_frame),
                    Some(Ok(Message::Binary(data))) => {
                        let Ok(mut frame) = Frame::decode(data.as_ref()) else {
                            tracing::warn!("dropped undecodable feishu binary frame");
                            continue;
                        };
                        received_valid_frame = true;
                        match frame.method {
                            frame::CONTROL => {
                                if frame.header(frame::TYPE) == Some("pong")
                                    && let Some(payload) = frame.payload.as_deref().filter(|p| !p.is_empty())
                                    && let Ok(cfg) = serde_json::from_slice::<ClientConfig>(payload)
                                    && let Some(pi) = cfg.ping_interval
                                {
                                    ping_interval_secs = pi.clamp(5, 300);
                                }
                            }
                            frame::DATA => {
                                if let Some((ack_frame, event_payload)) = handle_data_frame(&mut parts, &mut frame) {
                                    let encoded = ack_frame.encode_to_vec();
                                    if socket.send(Message::Binary(encoded.into())).await.is_err() {
                                        return ("ack send failed".into(), received_valid_frame);
                                    }
                                    if let Some(payload) = event_payload {
                                        let is_group = payload
                                            .pointer("/event/message/chat_type")
                                            .and_then(Value::as_str)
                                            == Some("group");
                                        let bot_open_id = if is_group {
                                            rest.bot_open_id().await
                                        } else {
                                            None
                                        };
                                        if let Some(item) = parse_feishu_event(&payload, bot_open_id.as_deref())
                                            && dedup.insert(&item.envelope.message_id)
                                        {
                                            let _ = inbound_tx.send(item).await;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            return ("pong send failed".into(), received_valid_frame);
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        return ("closed by server".into(), received_valid_frame);
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

fn handle_data_frame(
    parts: &mut HashMap<String, SplitParts>,
    frame: &mut Frame,
) -> Option<(Frame, Option<Value>)> {
    let message_id = frame.header(frame::MESSAGE_ID)?.to_string();
    let kind = frame.header(frame::TYPE)?.to_string();
    let sum = frame
        .header(frame::SUM)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    let seq = frame
        .header(frame::SEQ)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let piece = frame.payload.take().unwrap_or_default();

    let payload_bytes = if sum > 1 {
        combine_parts(parts, &message_id, sum, seq, piece)?
    } else {
        piece
    };

    if kind != "event" {
        return None;
    }

    let started = std::time::Instant::now();
    let (code, parsed) = match serde_json::from_slice::<Value>(&payload_bytes) {
        Ok(val) => (200, Some(val)),
        Err(_) => (500, None),
    };

    let mut ack = frame.clone();
    ack.headers.push(Header {
        key: frame::BIZ_RT.into(),
        value: started.elapsed().as_millis().to_string(),
    });
    ack.payload = Some(json!({ "code": code }).to_string().into_bytes());
    Some((ack, parsed))
}

fn combine_parts(
    parts: &mut HashMap<String, SplitParts>,
    message_id: &str,
    sum: usize,
    seq: usize,
    piece: Vec<u8>,
) -> Option<Vec<u8>> {
    let now = Instant::now();
    parts.retain(|_, p| p.expires > now);
    if sum == 0 || sum > MAX_SPLIT_PARTS || seq >= sum {
        return None;
    }
    let entry = parts
        .entry(message_id.to_string())
        .or_insert_with(|| SplitParts {
            pieces: vec![None; sum],
            total_bytes: 0,
            expires: now + PARTS_TTL,
        });
    if entry.pieces.len() != sum {
        entry.pieces = vec![None; sum];
        entry.total_bytes = 0;
    }
    if entry.total_bytes.saturating_add(piece.len()) > MAX_WS_MESSAGE_BYTES {
        parts.remove(message_id);
        return None;
    }
    entry.total_bytes = entry.total_bytes.saturating_add(piece.len());
    entry.pieces[seq] = Some(piece);
    entry.expires = now + PARTS_TTL;
    if entry.pieces.iter().any(Option::is_none) {
        return None;
    }
    let completed = parts.remove(message_id)?;
    Some(completed.pieces.into_iter().flatten().flatten().collect())
}

pub fn parse_feishu_event(payload: &Value, bot_open_id: Option<&str>) -> Option<InboundItem> {
    if payload
        .pointer("/header/event_type")
        .and_then(Value::as_str)
        != Some("im.message.receive_v1")
    {
        return None;
    }
    let event = payload.get("event")?;
    let message = event.get("message")?;
    let chat_type = message.get("chat_type").and_then(Value::as_str)?;
    if chat_type != "p2p" && chat_type != "group" {
        return None;
    }

    let mentions = message
        .get("mentions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if chat_type == "group" {
        let bot_id = bot_open_id?;
        let mentioned = mentions
            .iter()
            .any(|m| m.pointer("/id/open_id").and_then(Value::as_str) == Some(bot_id));
        if !mentioned {
            return None;
        }
    }

    let message_id = message
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let chat_id = message
        .get("chat_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();

    if message.get("message_type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let content_raw = message.get("content").and_then(Value::as_str)?;
    if content_raw.len() > MAX_WS_MESSAGE_BYTES {
        return None;
    }
    let content_json: Value = serde_json::from_str(content_raw).ok()?;
    let text = content_json
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();

    let sender = event
        .pointer("/sender/sender_id/open_id")
        .or_else(|| event.pointer("/sender/sender_id/user_id"))
        .or_else(|| event.pointer("/sender/sender_id/union_id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown-sender");

    let timestamp_ms = message
        .get("create_time")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| v.as_i64())
        })
        .unwrap_or_else(now_unix_ms);

    let reply_to = message
        .get("parent_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            message
                .get("root_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);

    let mention_ids = mentions
        .iter()
        .filter_map(|m| {
            m.pointer("/id/open_id")
                .or_else(|| m.pointer("/id/user_id"))
                .or_else(|| m.pointer("/id/union_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();

    let envelope = Envelope {
        source: CHANNEL_ID.to_string(),
        conversation_id: chat_id,
        message_id,
        timestamp_ms,
        sender_hash: hash_sender(sender),
        kind: MessageKind::Text,
        size: text.len(),
        reply_to,
        mentions: mention_ids,
    };
    envelope.validate().ok()?;
    Some(InboundItem { envelope, text })
}

fn hash_sender(sender: &str) -> String {
    let digest = Sha256::digest(sender.as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_p2p_and_enforces_group_mention_fail_closed() {
        let p2p = json!({
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_sender" } },
                "message": {
                    "message_id": "om_1",
                    "chat_id": "oc_direct",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "create_time": "1720000000123",
                    "content": "{\"text\":\"hello feishu\"}"
                }
            }
        });
        let parsed = parse_feishu_event(&p2p, None).expect("p2p text parses");
        assert_eq!(parsed.envelope.source, "feishu");
        assert_eq!(parsed.envelope.conversation_id, "oc_direct");
        assert!(parsed.envelope.sender_hash.starts_with("sha256:"));
        assert_eq!(parsed.text, "hello feishu");

        let group_unmentioned = json!({
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_sender" } },
                "message": {
                    "message_id": "om_2",
                    "chat_id": "oc_group",
                    "chat_type": "group",
                    "message_type": "text",
                    "content": "{\"text\":\"chatting\"}",
                    "mentions": []
                }
            }
        });
        assert!(parse_feishu_event(&group_unmentioned, Some("ou_bot")).is_none());

        let group_mentioned = json!({
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_sender" } },
                "message": {
                    "message_id": "om_3",
                    "chat_id": "oc_group",
                    "chat_type": "group",
                    "message_type": "text",
                    "content": "{\"text\":\"@bot hi\"}",
                    "mentions": [{"id": {"open_id": "ou_bot"}}]
                }
            }
        });
        assert!(parse_feishu_event(&group_mentioned, None).is_none());
        assert!(parse_feishu_event(&group_mentioned, Some("ou_bot")).is_some());
    }
}
