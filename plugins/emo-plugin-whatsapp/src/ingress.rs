//! Signed loopback-only local HTTP ingress seam for WhatsApp Cloud events.
//!
//! Strictly binds ONLY to a loopback address (`127.0.0.1` or `[::1]`) and
//! verifies `X-Hub-Signature-256: sha256=<hex>` in constant time against
//! `EMO_WHATSAPP_APP_SECRET`. Raw phone numbers are converted immediately to
//! opaque per-contact refs and never leave the memory-only `ContactRegistry`.

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{Envelope, MessageKind};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};

use crate::config::{WhatsAppConfig, valid_phone_digits};
use crate::contacts::{ContactRegistry, derive_opaque_contact_ref};

type HmacSha256 = Hmac<Sha256>;

pub const CHANNEL_ID: &str = "whatsapp";
pub const MAX_INGRESS_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_TIMESTAMP_SKEW_MS: i64 = 5 * 60 * 1_000;
const MAX_ENTRIES: usize = 32;
const MAX_CHANGES_PER_ENTRY: usize = 32;
const MAX_ITEMS_PER_BATCH: usize = 256;
const SEEN_CAPACITY: usize = 2_048;

pub struct SeenMessages {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl Default for SeenMessages {
    fn default() -> Self {
        Self::new()
    }
}

impl SeenMessages {
    pub fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    pub fn insert(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.to_owned()) {
            return true;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > SEEN_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        false
    }
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn hash_sender(sender_digits: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sender_digits.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn sign_payload(app_secret: &[u8], body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(app_secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

pub fn verify_signature(app_secret: &[u8], signature_header: &str, body: &[u8]) -> bool {
    let Some(provided_hex) = signature_header.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Ok(provided_bytes) = hex::decode(provided_hex) else {
        return false;
    };
    let mut mac =
        HmacSha256::new_from_slice(app_secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    provided_bytes.len() == expected.len() && bool::from(provided_bytes.ct_eq(&expected))
}

/// Verify signature, validate WhatsApp Cloud webhook structure & phone-number
/// binding, update memory-only `ContactRegistry`, and return normalized
/// `(Envelope, text)` items.
pub fn verify_and_parse_webhook(
    config: &WhatsAppConfig,
    contacts: &ContactRegistry,
    seen: &mut SeenMessages,
    signature_header: Option<&str>,
    raw_body: &[u8],
    now_ms: i64,
) -> Result<Vec<(Envelope, String)>, (u16, &'static str)> {
    if raw_body.is_empty() || raw_body.len() > MAX_INGRESS_BODY_BYTES {
        return Err((400, "invalid_body_size"));
    }
    let sig = signature_header.ok_or((401, "missing_signature"))?;
    if !verify_signature(config.app_secret().as_bytes(), sig, raw_body) {
        return Err((401, "invalid_signature"));
    }

    let payload: Value = serde_json::from_slice(raw_body).map_err(|_| (400, "invalid_json"))?;
    if payload.get("object").and_then(Value::as_str) != Some("whatsapp_business_account") {
        return Err((400, "unexpected_object"));
    }
    let entries = payload
        .get("entry")
        .and_then(Value::as_array)
        .filter(|e| !e.is_empty() && e.len() <= MAX_ENTRIES)
        .ok_or((400, "invalid_entries"))?;

    let mut out = Vec::new();
    let mut item_count = 0usize;

    for entry in entries {
        let changes = entry
            .get("changes")
            .and_then(Value::as_array)
            .filter(|c| !c.is_empty() && c.len() <= MAX_CHANGES_PER_ENTRY)
            .ok_or((400, "invalid_changes"))?;
        for change in changes {
            let field = change
                .get("field")
                .and_then(Value::as_str)
                .ok_or((400, "missing_field"))?;
            let value = change
                .get("value")
                .filter(|v| v.is_object())
                .ok_or((400, "invalid_value"))?;
            if field != "messages" {
                item_count += 1;
                if item_count > MAX_ITEMS_PER_BATCH {
                    return Err((400, "batch_too_large"));
                }
                continue;
            }
            if value.get("messaging_product").and_then(Value::as_str) != Some("whatsapp") {
                return Err((400, "unexpected_product"));
            }
            let phone_number_id = value
                .pointer("/metadata/phone_number_id")
                .and_then(Value::as_str)
                .ok_or((400, "missing_phone_number_id"))?;
            if phone_number_id != config.phone_number_id() {
                return Err((403, "phone_number_id_mismatch"));
            }

            let messages = match value.get("messages") {
                None => &[][..],
                Some(Value::Array(arr)) => arr.as_slice(),
                Some(_) => return Err((400, "invalid_messages")),
            };

            for msg in messages {
                item_count += 1;
                if item_count > MAX_ITEMS_PER_BATCH {
                    return Err((400, "batch_too_large"));
                }
                let kind = msg
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or((400, "missing_message_type"))?;
                if kind != "text" {
                    continue;
                }
                let msg_id = msg
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or((400, "invalid_message_id"))?;
                let from_digits = msg
                    .get("from")
                    .and_then(Value::as_str)
                    .filter(|s| valid_phone_digits(s))
                    .ok_or((400, "invalid_sender"))?;
                let ts_secs = msg
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<i64>().ok())
                    .ok_or((400, "invalid_timestamp"))?;
                let ts_ms = ts_secs
                    .checked_mul(1_000)
                    .ok_or((400, "invalid_timestamp"))?;
                if (now_ms - ts_ms).abs() > MAX_TIMESTAMP_SKEW_MS {
                    // Drop stale/replayed item without failing valid siblings.
                    continue;
                }
                let text = msg
                    .pointer("/text/body")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= MAX_MESSAGE_BYTES)
                    .ok_or((400, "invalid_text_body"))?;

                if seen.insert(msg_id) {
                    continue;
                }

                let opaque_ref = derive_opaque_contact_ref(
                    config.app_secret().as_bytes(),
                    phone_number_id,
                    from_digits,
                );
                let _ = contacts.remember(phone_number_id, &opaque_ref, from_digits, ts_ms);

                let reply_to = msg
                    .pointer("/context/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .map(str::to_owned);

                let envelope = Envelope {
                    source: CHANNEL_ID.to_owned(),
                    conversation_id: opaque_ref,
                    message_id: msg_id.to_owned(),
                    timestamp_ms: ts_ms,
                    sender_hash: hash_sender(from_digits),
                    kind: MessageKind::Text,
                    size: text.len(),
                    reply_to,
                    mentions: Vec::new(),
                };
                if envelope.validate().is_ok() {
                    out.push((envelope, text.to_owned()));
                }
            }
        }
    }

    Ok(out)
}

pub fn handle_verify_get(config: &WhatsAppConfig, query: &str) -> Result<String, u16> {
    let expected_token = config.verify_token().ok_or(403u16)?;
    let mut mode = None;
    let mut token = None;
    let mut challenge = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "hub.mode" => mode = Some(v),
                "hub.verify_token" => token = Some(v),
                "hub.challenge" => challenge = Some(v),
                _ => {}
            }
        }
    }
    if mode != Some("subscribe") {
        return Err(403);
    }
    let provided = token.ok_or(403u16)?;
    let matches = provided.len() == expected_token.len()
        && bool::from(provided.as_bytes().ct_eq(expected_token.as_bytes()));
    if !matches {
        return Err(403);
    }
    let challenge = challenge
        .filter(|c| !c.is_empty() && c.len() <= 128 && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or(400u16)?;
    Ok(challenge.to_owned())
}

pub async fn start_loopback_ingress(
    addr: SocketAddr,
    config: WhatsAppConfig,
    contacts: Arc<ContactRegistry>,
    on_inbound: Arc<dyn Fn(Envelope, String) + Send + Sync>,
    mut stop: watch::Receiver<bool>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), String> {
    if !addr.ip().is_loopback() {
        return Err("WhatsApp ingress must strictly bind to loopback only".to_owned());
    }
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|_| "failed to bind WhatsApp loopback ingress socket".to_owned())?;
    let bound_addr = listener
        .local_addr()
        .map_err(|_| "failed to read WhatsApp loopback ingress address".to_owned())?;
    let seen = Arc::new(Mutex::new(SeenMessages::new()));

    let handle = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                _ = stop.changed() => break,
                res = listener.accept() => res,
            };
            let Ok((stream, _peer)) = accept_res else {
                break;
            };
            let config = config.clone();
            let contacts = Arc::clone(&contacts);
            let seen = Arc::clone(&seen);
            let on_inbound = Arc::clone(&on_inbound);
            tokio::spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    handle_connection(stream, config, contacts, seen, on_inbound),
                )
                .await;
            });
        }
    });

    Ok((bound_addr, handle))
}

async fn handle_connection(
    mut stream: TcpStream,
    config: WhatsAppConfig,
    contacts: Arc<ContactRegistry>,
    seen: Arc<Mutex<SeenMessages>>,
    on_inbound: Arc<dyn Fn(Envelope, String) + Send + Sync>,
) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let Ok(n) = stream.read(&mut buf).await else {
            return;
        };
        if n == 0 {
            return;
        }
        if raw.len() + n > MAX_INGRESS_BODY_BYTES + 16 * 1024 {
            write_response(
                &mut stream,
                413,
                r#"{"ok":false,"error":"payload_too_large"}"#,
            )
            .await;
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let Some(first_line) = header_str.lines().next() else {
        write_response(&mut stream, 400, r#"{"ok":false}"#).await;
        return;
    };
    let mut parts = first_line.split_whitespace();
    let Some(method) = parts.next() else {
        write_response(&mut stream, 400, r#"{"ok":false}"#).await;
        return;
    };
    let Some(target) = parts.next() else {
        write_response(&mut stream, 400, r#"{"ok":false}"#).await;
        return;
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/webhook" {
        write_response(&mut stream, 404, r#"{"ok":false,"error":"not_found"}"#).await;
        return;
    }

    if method == "GET" {
        match handle_verify_get(&config, query) {
            Ok(challenge) => {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{challenge}",
                    challenge.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            }
            Err(code) => {
                write_response(&mut stream, code, r#"{"ok":false}"#).await;
            }
        }
        return;
    }

    if method != "POST" {
        write_response(&mut stream, 405, r#"{"ok":false}"#).await;
        return;
    }

    let mut content_length = 0usize;
    let mut signature: Option<String> = None;
    for line in header_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("x-hub-signature-256") {
                signature = Some(v.trim().to_owned());
            }
        }
    }
    if content_length > MAX_INGRESS_BODY_BYTES {
        write_response(
            &mut stream,
            413,
            r#"{"ok":false,"error":"payload_too_large"}"#,
        )
        .await;
        return;
    }

    while raw.len() < header_end + content_length {
        let Ok(n) = stream.read(&mut buf).await else {
            return;
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = &raw[header_end..raw.len().min(header_end + content_length)];

    let parsed = {
        let mut seen_guard = seen.lock().await;
        verify_and_parse_webhook(
            &config,
            &contacts,
            &mut seen_guard,
            signature.as_deref(),
            body,
            now_unix_ms(),
        )
    };

    match parsed {
        Ok(events) => {
            for (env, text) in events {
                (on_inbound)(env, text);
            }
            write_response(&mut stream, 200, r#"{"ok":true}"#).await;
        }
        Err((code, err)) => {
            let body = format!(r#"{{"ok":false,"error":"{err}"}}"#);
            write_response(&mut stream, code, &body).await;
        }
    }
}

async fn write_response(stream: &mut TcpStream, code: u16, body: &str) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn verifies_signature_and_converts_sender_to_opaque_ref() {
        let cfg = WhatsAppConfig::new("EAA_TOKEN", "106540352242922", "super-secret-app-key");
        let contacts = ContactRegistry::new();
        let mut seen = SeenMessages::new();
        let now_secs = 1_710_000_000_i64;
        let payload = json!({
            "object": "whatsapp_business_account",
            "entry": [{
                "changes": [{
                    "field": "messages",
                    "value": {
                        "messaging_product": "whatsapp",
                        "metadata": {"phone_number_id": "106540352242922"},
                        "messages": [{
                            "id": "wamid.HBgM123",
                            "from": "8613812345678",
                            "timestamp": now_secs.to_string(),
                            "type": "text",
                            "text": {"body": "hello whatsapp"}
                        }]
                    }
                }]
            }]
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        let sig = sign_payload(cfg.app_secret().as_bytes(), &raw);

        // Tampered signature fails closed.
        assert_eq!(
            verify_and_parse_webhook(
                &cfg,
                &contacts,
                &mut seen,
                Some("sha256=0000"),
                &raw,
                now_secs * 1_000
            )
            .unwrap_err()
            .0,
            401
        );

        let events = verify_and_parse_webhook(
            &cfg,
            &contacts,
            &mut seen,
            Some(&sig),
            &raw,
            now_secs * 1_000,
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        let (env, text) = &events[0];
        assert_eq!(env.source, "whatsapp");
        assert!(env.conversation_id.starts_with("contact:"));
        assert!(!env.conversation_id.contains("8613812345678"));
        assert!(!env.sender_hash.contains("8613812345678"));
        assert_eq!(text, "hello whatsapp");

        // Duplicate message id is ignored.
        let dup = verify_and_parse_webhook(
            &cfg,
            &contacts,
            &mut seen,
            Some(&sig),
            &raw,
            now_secs * 1_000,
        )
        .unwrap();
        assert!(dup.is_empty());
    }
}
