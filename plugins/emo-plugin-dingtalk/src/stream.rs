use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use emo_proto::{Envelope, MessageKind};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use crate::config::{CHANNEL_ID, DingTalkConfig, is_loopback_host};
use crate::reconnect::ReconnectBudget;
use crate::transport::{now_unix_ms, read_limited};

pub const CALLBACK_TOPIC: &str = "/v1.0/im/bot/messages/get";
pub const REGISTRATION_PATH: &str = "/v1.0/gateway/connections/open";
const MAX_STREAM_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_DEDUP_IDS: usize = 4_096;

#[derive(Debug, Clone)]
pub struct InboundItem {
    pub envelope: Envelope,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum StreamStatusEvent {
    Connected,
    Disconnected { detail: String },
}

#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    endpoint: String,
    ticket: String,
}

#[derive(Debug, Deserialize)]
struct InboundFrame {
    #[serde(default)]
    data: String,
    #[serde(default)]
    headers: FrameHeaders,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Default, Deserialize)]
struct FrameHeaders {
    #[serde(default)]
    topic: String,
    #[serde(default, rename = "messageId")]
    message_id: String,
}

#[derive(Debug)]
enum DecodedFrame {
    Callback { message_id: String, data: Value },
    Disconnect { message_id: String },
    System { message_id: String, data: String },
}

#[derive(Debug)]
enum ConnectError {
    Permanent(String),
    Transient(String),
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

pub async fn run_stream(
    config: DingTalkConfig,
    inbound_tx: mpsc::Sender<InboundItem>,
    status_tx: mpsc::Sender<StreamStatusEvent>,
    mut stop: watch::Receiver<bool>,
) {
    let http = match reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(concat!("emo-plugin-dingtalk/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            let _ = status_tx
                .send(StreamStatusEvent::Disconnected {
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
            res = open_stream_session(&http, &config) => res,
        };

        let disconnect_reason = match connect_res {
            Ok(socket) => {
                let _ = status_tx.send(StreamStatusEvent::Connected).await;
                let (reason, received_valid_frame) =
                    serve_stream_session(socket, &inbound_tx, &mut dedup, &mut stop).await;
                if *stop.borrow() {
                    break;
                }
                if received_valid_frame {
                    budget.reset();
                }
                reason
            }
            Err(ConnectError::Permanent(reason)) => {
                tracing::warn!(reason = %reason, "dingtalk permanently rejected stream");
                let _ = status_tx
                    .send(StreamStatusEvent::Disconnected {
                        detail: format!("permanent_rejected: {reason}"),
                    })
                    .await;
                break;
            }
            Err(ConnectError::Transient(reason)) => reason,
        };

        tracing::warn!(reason = %disconnect_reason, "dingtalk stream interrupted");
        let Some(delay) = budget.next_delay() else {
            let _ = status_tx
                .send(StreamStatusEvent::Disconnected {
                    detail: format!(
                        "reconnect_budget_exhausted after {} attempts: {disconnect_reason}",
                        budget.max_attempts()
                    ),
                })
                .await;
            break;
        };

        let _ = status_tx
            .send(StreamStatusEvent::Disconnected {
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

async fn open_stream_session(
    http: &reqwest::Client,
    config: &DingTalkConfig,
) -> Result<WsSocket, ConnectError> {
    let response = http
        .post(format!("{}{REGISTRATION_PATH}", config.api_base_str()))
        .json(&json!({
            "clientId": config.client_id,
            "clientSecret": config.client_secret.as_str(),
            "subscriptions": [
                { "type": "CALLBACK", "topic": CALLBACK_TOPIC }
            ],
            "ua": concat!("emo-plugin-dingtalk/", env!("CARGO_PKG_VERSION")),
        }))
        .send()
        .await
        .map_err(|_| ConnectError::Transient("stream registration HTTP failed".into()))?;

    let status = response.status();
    let bytes = read_limited(response)
        .await
        .map_err(|e| ConnectError::Transient(e.to_string()))?;

    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ConnectError::Permanent(format!(
            "registration HTTP {}",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(ConnectError::Transient(format!(
            "registration HTTP {}",
            status.as_u16()
        )));
    }

    let reg: RegistrationResponse = serde_json::from_slice(&bytes)
        .map_err(|_| ConnectError::Transient("malformed stream registration response".into()))?;
    if reg.ticket.is_empty() {
        return Err(ConnectError::Transient(
            "stream registration omitted ticket".into(),
        ));
    }

    let mut endpoint = Url::parse(&reg.endpoint)
        .map_err(|_| ConnectError::Transient("invalid stream WebSocket endpoint".into()))?;
    let host = endpoint
        .host_str()
        .ok_or_else(|| ConnectError::Transient("stream endpoint missing host".into()))?;
    let scheme_ok = match endpoint.scheme() {
        "wss" => true,
        "ws" => config.is_loopback_api() && is_loopback_host(host),
        _ => false,
    };
    if !scheme_ok || !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err(ConnectError::Permanent(
            "stream endpoint violates scheme/auth policy".into(),
        ));
    }

    endpoint
        .query_pairs_mut()
        .append_pair("ticket", &reg.ticket);

    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_STREAM_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_STREAM_MESSAGE_BYTES));
    let (socket, _) = connect_async_with_config(endpoint.as_str(), Some(ws_cfg), false)
        .await
        .map_err(|_| ConnectError::Transient("stream WebSocket handshake failed".into()))?;

    Ok(socket)
}

async fn serve_stream_session(
    mut socket: WsSocket,
    inbound_tx: &mpsc::Sender<InboundItem>,
    dedup: &mut DedupRing,
    stop: &mut watch::Receiver<bool>,
) -> (String, bool) {
    let mut received_valid_frame = false;

    loop {
        let frame = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    let _ = socket.close(None).await;
                    return ("shutdown".into(), received_valid_frame);
                }
                continue;
            }
            msg = socket.next() => msg,
        };

        match frame {
            None => return ("stream closed".into(), received_valid_frame),
            Some(Err(_)) => return ("stream receive error".into(), received_valid_frame),
            Some(Ok(Message::Text(text))) => match decode_stream_frame(&text) {
                Ok(DecodedFrame::Callback { message_id, data }) => {
                    received_valid_frame = true;
                    let ack = ack_frame(&message_id, "{\"response\":null}");
                    if socket.send(Message::Text(ack.into())).await.is_err() {
                        return ("ack send failed".into(), received_valid_frame);
                    }
                    if let Some(item) = parse_callback(&data)
                        && dedup.insert(&item.envelope.message_id)
                    {
                        let _ = inbound_tx.send(item).await;
                    }
                }
                Ok(DecodedFrame::Disconnect { message_id }) => {
                    received_valid_frame = true;
                    let ack = ack_frame(&message_id, "{\"response\":null}");
                    let _ = socket.send(Message::Text(ack.into())).await;
                    return ("server requested disconnect".into(), received_valid_frame);
                }
                Ok(DecodedFrame::System { message_id, data }) => {
                    received_valid_frame = true;
                    let payload = if data.is_empty() {
                        "{\"response\":null}"
                    } else {
                        data.as_str()
                    };
                    let ack = ack_frame(&message_id, payload);
                    if socket.send(Message::Text(ack.into())).await.is_err() {
                        return ("system ack send failed".into(), received_valid_frame);
                    }
                }
                Err(_) => {
                    tracing::warn!("dropped malformed or unsupported dingtalk stream frame");
                }
            },
            Some(Ok(Message::Ping(payload))) => {
                if socket.send(Message::Pong(payload)).await.is_err() {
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

fn decode_stream_frame(text: &str) -> Result<DecodedFrame, &'static str> {
    let frame: InboundFrame = serde_json::from_str(text).map_err(|_| "malformed frame")?;
    match frame.kind.as_str() {
        "CALLBACK" | "EVENT" => {
            if frame.headers.topic != CALLBACK_TOPIC {
                return Err("unsupported topic");
            }
            if frame.headers.message_id.is_empty() {
                return Err("missing messageId");
            }
            let data: Value =
                serde_json::from_str(&frame.data).map_err(|_| "malformed callback data")?;
            Ok(DecodedFrame::Callback {
                message_id: frame.headers.message_id,
                data,
            })
        }
        "SYSTEM" => {
            if frame.headers.topic == "disconnect" {
                Ok(DecodedFrame::Disconnect {
                    message_id: frame.headers.message_id,
                })
            } else {
                Ok(DecodedFrame::System {
                    message_id: frame.headers.message_id,
                    data: frame.data,
                })
            }
        }
        _ => Err("unsupported frame type"),
    }
}

pub fn ack_frame(message_id: &str, data_str: &str) -> String {
    json!({
        "code": 200,
        "data": data_str,
        "headers": {
            "messageId": message_id,
            "contentType": "application/json"
        },
        "message": "OK"
    })
    .to_string()
}

pub fn parse_callback(data: &Value) -> Option<InboundItem> {
    let message_id = data
        .get("msgId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let conversation_type = data.get("conversationType").and_then(Value::as_str)?;
    let conversation_id = data
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let chatbot_user_id = data
        .get("chatbotUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let sender_id = data
        .get("senderStaffId")
        .or_else(|| data.get("senderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    if chatbot_user_id == Some(sender_id) {
        return None;
    }

    let channel_conversation = match conversation_type {
        "1" => format!("user:{sender_id}"),
        "2" => {
            if data.get("isInAtList").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            let bot_id = chatbot_user_id?;
            let at_users = data.get("atUsers").and_then(Value::as_array)?;
            let mentioned = at_users
                .iter()
                .any(|u| u.get("dingtalkId").and_then(Value::as_str) == Some(bot_id));
            if !mentioned {
                return None;
            }
            format!("group:{conversation_id}")
        }
        _ => return None,
    };

    let msgtype = data.get("msgtype").and_then(Value::as_str)?;
    let text = match msgtype {
        "text" => data
            .pointer("/text/content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string(),
        "richText" => {
            let items = data
                .pointer("/content/richText")
                .and_then(Value::as_array)?;
            let mut combined = String::new();
            for item in items {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    combined.push_str(t);
                }
            }
            if combined.is_empty() {
                return None;
            }
            combined
        }
        _ => return None,
    };

    if text.len() > MAX_STREAM_MESSAGE_BYTES {
        return None;
    }

    let timestamp_ms = data
        .get("createAt")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or_else(now_unix_ms);

    let mentions = data
        .get("atUsers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|u| {
            u.get("dingtalkId")
                .or_else(|| u.get("staffId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();

    let envelope = Envelope {
        source: CHANNEL_ID.to_string(),
        conversation_id: channel_conversation,
        message_id,
        timestamp_ms,
        sender_hash: hash_sender(sender_id),
        kind: MessageKind::Text,
        size: text.len(),
        reply_to: None,
        mentions,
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
    fn parses_direct_and_fail_closed_group_callbacks() {
        let direct = json!({
            "conversationId": "cid-direct",
            "conversationType": "1",
            "msgId": "msg_1",
            "senderStaffId": "staff_1",
            "chatbotUserId": "bot_1",
            "createAt": 1720000000123i64,
            "msgtype": "text",
            "text": { "content": "hello dingtalk" }
        });
        let item = parse_callback(&direct).expect("direct callback parses");
        assert_eq!(item.envelope.source, "dingtalk");
        assert_eq!(item.envelope.conversation_id, "user:staff_1");
        assert!(item.envelope.sender_hash.starts_with("sha256:"));
        assert_eq!(item.text, "hello dingtalk");

        let group_unmentioned = json!({
            "conversationId": "cid-group",
            "conversationType": "2",
            "msgId": "msg_2",
            "senderStaffId": "staff_1",
            "chatbotUserId": "bot_1",
            "msgtype": "text",
            "text": { "content": "ignored" },
            "isInAtList": false,
            "atUsers": []
        });
        assert!(parse_callback(&group_unmentioned).is_none());

        let group_mentioned = json!({
            "conversationId": "cid-group",
            "conversationType": "2",
            "msgId": "msg_3",
            "senderStaffId": "staff_1",
            "chatbotUserId": "bot_1",
            "msgtype": "text",
            "text": { "content": "@bot hello" },
            "isInAtList": true,
            "atUsers": [{"dingtalkId": "bot_1"}]
        });
        let g = parse_callback(&group_mentioned).expect("mentioned group parses");
        assert_eq!(g.envelope.conversation_id, "group:cid-group");
    }
}
