//! Unified Telegram backend dispatch:
//! - Priority 1: Local zero-relogin `Telegram.app` Desktop adapter (`desktop.rs`)
//! - Priority 2: Official Personal MTProto User API (`mtproto.rs` via `grammers-client`)
//! - Loopback test transport (strictly `127.0.0.1` for offline deterministic E2E tests)

use std::sync::Arc;
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginConversation, PluginToHost,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::desktop::DesktopAdapter;
use crate::mtproto::MtprotoClient;
use crate::protocol::{CHANNEL_ID, MAX_MESSAGE_BYTES, TelegramTarget, hash_sender, now_unix_ms};

const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOOPBACK_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub enum TelegramBackend {
    Desktop(Arc<DesktopAdapter>),
    Mtproto(Arc<MtprotoClient>),
    Loopback(Arc<LoopbackBackend>),
}

impl TelegramBackend {
    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::Desktop(_) => "desktop",
            Self::Mtproto(_) => "mtproto",
            Self::Loopback(_) => "mtproto_loopback",
        }
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        match self {
            Self::Desktop(d) => Ok(d.list_conversations(limit).await),
            Self::Mtproto(m) => m.list_conversations(limit).await,
            Self::Loopback(l) => l.list_conversations(limit).await,
        }
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        match self {
            Self::Desktop(d) => Ok(d.list_contacts(query, limit).await),
            Self::Mtproto(m) => m.list_contacts(query, limit).await,
            Self::Loopback(l) => l.list_contacts(query, limit).await,
        }
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        match self {
            Self::Desktop(d) => Ok(d.fetch_messages(conversation_id, limit).await),
            Self::Mtproto(m) => m.fetch_messages(conversation_id, limit).await,
            Self::Loopback(l) => l.fetch_messages(conversation_id, limit).await,
        }
    }

    pub async fn send_text(
        &self,
        targets: &[TelegramTarget],
        text: &str,
        reply_to: Option<&str>,
        reply_msg_id: Option<i32>,
    ) -> Result<(String, i64), String> {
        match self {
            Self::Desktop(d) => {
                let ids: Vec<String> = targets.iter().map(TelegramTarget::canonical_id).collect();
                d.send_text(&ids, text, reply_to).await
            }
            Self::Mtproto(m) => m.send_text(targets, text, reply_msg_id).await,
            Self::Loopback(l) => l.send_text(targets, text, reply_to).await,
        }
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match self {
            Self::Desktop(d) => d.invoke_action(action, params).await,
            Self::Mtproto(m) => m.invoke_action(action, params).await,
            Self::Loopback(l) => l.invoke_action(action, params).await,
        }
    }

    pub async fn disconnect(&self) {
        if let Self::Mtproto(m) = self {
            m.disconnect().await;
        }
    }
}

/// Strictly `127.0.0.1` loopback HTTP/1.1 JSON client for deterministic,
/// network-free E2E testing of the compiled `emo-plugin-telegram` binary.
pub struct LoopbackBackend {
    addr: String,
}

impl LoopbackBackend {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }

    pub async fn post_json(&self, path: &str, body: &Value) -> Result<Value, String> {
        let payload =
            serde_json::to_vec(body).map_err(|_| "failed to encode loopback request".to_owned())?;
        let mut stream = tokio::time::timeout(LOOPBACK_TIMEOUT, TcpStream::connect(&self.addr))
            .await
            .map_err(|_| "loopback connect timed out".to_owned())?
            .map_err(|_| "loopback connect failed".to_owned())?;
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.addr,
            payload.len()
        );
        tokio::time::timeout(LOOPBACK_TIMEOUT, async {
            stream.write_all(req.as_bytes()).await?;
            stream.write_all(&payload).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| "loopback write timed out".to_owned())?
        .map_err(|_| "loopback write failed".to_owned())?;

        let mut buf = Zeroizing::new(Vec::new());
        let mut chunk = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(LOOPBACK_TIMEOUT, stream.read(&mut chunk))
                .await
                .map_err(|_| "loopback read timed out".to_owned())?
                .map_err(|_| "loopback read failed".to_owned())?;
            if n == 0 {
                break;
            }
            if buf.len() + n > MAX_LOOPBACK_RESPONSE {
                return Err("loopback response exceeded size limit".to_owned());
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let sep = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| "malformed loopback HTTP response".to_owned())?;
        let header = std::str::from_utf8(&buf[..sep])
            .map_err(|_| "non-UTF8 loopback response header".to_owned())?;
        let status: u16 = header
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| "missing loopback HTTP status".to_owned())?;
        if !(200..300).contains(&status) {
            return Err(format!("Telegram loopback status {status}"));
        }
        serde_json::from_slice(&buf[sep + 4..])
            .map_err(|_| "invalid Telegram loopback JSON".to_owned())
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let val = self
            .post_json("/mtproto/list_conversations", &json!({ "limit": limit }))
            .await?;
        serde_json::from_value(
            val.get("conversations")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        )
        .map_err(|_| "invalid conversations response".to_owned())
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let val = self
            .post_json(
                "/mtproto/list_contacts",
                &json!({ "query": query, "limit": limit }),
            )
            .await?;
        serde_json::from_value(val.get("contacts").cloned().unwrap_or(Value::Array(vec![])))
            .map_err(|_| "invalid contacts response".to_owned())
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let val = self
            .post_json(
                "/mtproto/fetch_messages",
                &json!({ "conversation_id": conversation_id, "limit": limit }),
            )
            .await?;
        let raw = val
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for (idx, item) in raw.into_iter().enumerate() {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
                continue;
            }
            let msg_id = item
                .get("message_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{conversation_id}:{}", idx + 1));
            let sender = item
                .get("sender_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let ts = item
                .get("timestamp_ms")
                .and_then(Value::as_i64)
                .unwrap_or_else(now_unix_ms);
            let envelope = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: msg_id,
                timestamp_ms: ts,
                sender_hash: hash_sender(sender),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: item
                    .get("reply_to")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                mentions: Vec::new(),
            };
            if envelope.validate().is_ok() {
                out.push(MessageView {
                    seq: (idx + 1) as u64,
                    envelope,
                    text: Some(text.to_owned()),
                });
            }
        }
        Ok(out)
    }

    pub async fn send_text(
        &self,
        targets: &[TelegramTarget],
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        let mut refs = Vec::with_capacity(targets.len());
        let mut ts = now_unix_ms();
        for target in targets {
            let resp = self
                .post_json(
                    "/mtproto/send",
                    &json!({
                        "target": target.canonical_id(),
                        "text": text,
                        "reply_to": reply_to,
                    }),
                )
                .await?;
            let msg_id = resp
                .get("message_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "loopback send omitted message_id".to_owned())?;
            if let Some(t) = resp.get("timestamp_ms").and_then(Value::as_i64) {
                ts = t;
            }
            refs.push(msg_id.to_owned());
        }
        Ok((refs.join(","), ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        let resp = self
            .post_json(
                "/mtproto/action",
                &json!({ "action": action, "params": params }),
            )
            .await?;
        if resp.get("ok").and_then(Value::as_bool) == Some(false) {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("action failed");
            return Err(err.to_owned());
        }
        Ok(resp.get("data").cloned().unwrap_or(resp))
    }

    pub async fn poll_updates(
        &self,
        cursor: u64,
        out_tx: &mpsc::Sender<PluginToHost>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<u64, String> {
        let resp = self
            .post_json("/mtproto/updates", &json!({ "cursor": cursor }))
            .await?;
        let next_cursor = resp
            .get("next_cursor")
            .and_then(Value::as_u64)
            .unwrap_or(cursor);
        if let Some(arr) = resp.get("updates").and_then(Value::as_array) {
            for item in arr {
                let Some(conv_id) = item.get("conversation_id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(text) = item.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
                    continue;
                }
                let msg_id = item
                    .get("message_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{conv_id}:{}", now_unix_ms()));
                let sender = item
                    .get("sender_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let ts = item
                    .get("timestamp_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(now_unix_ms);
                let envelope = Envelope {
                    source: CHANNEL_ID.to_owned(),
                    conversation_id: conv_id.to_owned(),
                    message_id: msg_id,
                    timestamp_ms: ts,
                    sender_hash: hash_sender(sender),
                    kind: MessageKind::Text,
                    size: text.len(),
                    reply_to: item
                        .get("reply_to")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    mentions: item
                        .get("mentions")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                };
                if envelope.validate().is_ok() {
                    tokio::select! {
                        _ = stop.changed() => return Ok(next_cursor),
                        res = out_tx.send(PluginToHost::Inbound { envelope, text: text.to_owned() }) => {
                            if res.is_err() {
                                return Ok(next_cursor);
                            }
                        }
                    }
                }
            }
        }
        Ok(next_cursor)
    }
}
