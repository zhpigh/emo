//! Live E2EE mobile-to-desktop TCP transport client for `emo-mobile-core`.
//!
//! Shared directly by iOS, Android, and HarmonyOS NEXT shells (and Rust integration tests):
//! - Parses an `emo-pair://v1?...` URI from `emo pair --listen`
//! - Connects over TCP using zero-bloat 4-byte BE length-prefixed JSON framing
//! - Executes X25519 + HKDF-SHA256 + ChaCha20-Poly1305 authenticated handshake with
//!   mutual key confirmation (`confirm_frame`)
//! - Exchanges strictly in-memory encrypted JSON-RPC frames (`ZeroizeOnDrop`) with zero
//!   disk writes of message bodies, pairing codes, or private keys.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::crypto::{
    CryptoError, EncryptedFrame, EncryptedSession, FRAME_VERSION, SessionRole, X25519Keypair,
};
use crate::pairing::{
    PairingError, PairingPayload, PersistedDeviceMetadata, compute_key_fingerprint, encode_key_b64,
    parse_pairing_uri,
};

/// Protocol AAD context bound into every authenticated mobile transport frame.
pub const MOBILE_TRANSPORT_AAD: &[u8] = b"emo-mobile-v1";
/// Maximum wire frame size (2 MiB).
pub const MAX_WIRE_FRAME_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("pairing error: {0}")]
    Pairing(#[from] PairingError),
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("invalid TCP endpoint `{0}`: {1}")]
    InvalidEndpoint(String, &'static str),
    #[error("transport I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("handshake rejected ({code}): {message}")]
    HandshakeRejected { code: String, message: String },
    #[error("remote rejected frame ({code}): {message}")]
    RemoteRejected { code: String, message: String },
    #[error("RPC error ({code}): {message}")]
    Rpc { code: String, message: String },
    #[error("protocol violation: {0}")]
    Protocol(String),
}

#[derive(Serialize)]
struct ClientHello<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    version: u8,
    mobile_public_key_b64: String,
    pairing_code: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_key_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct ServerHello {
    #[serde(rename = "type")]
    msg_type: String,
    version: u8,
    ok: bool,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    desktop_key_fingerprint: Option<String>,
    #[serde(default)]
    confirm_frame: Option<EncryptedFrame>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    error_message: Option<String>,
}

#[derive(Deserialize)]
struct TransportErrorFrame {
    #[serde(rename = "type")]
    msg_type: String,
    error_code: String,
    error_message: String,
}

#[derive(Deserialize)]
struct MobileRpcResponse {
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<Value>,
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error_code: Option<String>,
    #[serde(default)]
    error_message: Option<String>,
}

/// Live end-to-end encrypted TCP client paired with a desktop `emo-daemon`.
///
/// Dropping this struct closes the TCP socket and automatically zeroizes all
/// derived AEAD session keys (`EncryptedSession: ZeroizeOnDrop`).
pub struct MobileTransportClient {
    stream: TcpStream,
    session: EncryptedSession,
    metadata: PersistedDeviceMetadata,
    next_id: u64,
}

impl std::fmt::Debug for MobileTransportClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MobileTransportClient")
            .field("session_id", &self.session.session_id())
            .field("endpoint", &self.metadata.desktop_endpoint)
            .field("desktop_fp", &self.metadata.desktop_key_fingerprint)
            .finish()
    }
}

impl MobileTransportClient {
    /// Parse an `emo-pair://v1?...` URI, connect over TCP, and complete the live
    /// X25519 + HKDF-SHA256 + ChaCha20-Poly1305 authenticated handshake.
    pub fn connect_uri(uri: &str) -> Result<Self, TransportError> {
        let now_ms = current_unix_ms();
        let payload = parse_pairing_uri(uri, Some(now_ms))?;
        Self::connect_payload(&payload, None)
    }

    /// Connect using an already-parsed `PairingPayload` and optional `device_key_id`.
    pub fn connect_payload(
        payload: &PairingPayload,
        device_key_id: Option<&str>,
    ) -> Result<Self, TransportError> {
        Self::connect_internal(
            &payload.endpoint,
            payload.relay.as_deref(),
            payload.device_id.as_deref(),
            payload.desktop_public_key,
            &payload.pairing_code,
            device_key_id,
        )
    }

    /// Low-level connect with explicit endpoint, desktop X25519 public key, and pairing code.
    pub fn connect_raw(
        endpoint: &str,
        desktop_public_key: [u8; 32],
        pairing_code: &str,
        device_key_id: Option<&str>,
    ) -> Result<Self, TransportError> {
        Self::connect_internal(
            endpoint,
            None,
            None,
            desktop_public_key,
            pairing_code,
            device_key_id,
        )
    }

    fn connect_internal(
        endpoint: &str,
        relay: Option<&str>,
        desktop_device_id: Option<&str>,
        desktop_public_key: [u8; 32],
        pairing_code: &str,
        device_key_id: Option<&str>,
    ) -> Result<Self, TransportError> {
        let addr = extract_tcp_authority(endpoint)?;
        let mut stream = TcpStream::connect(&addr)?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(DEFAULT_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(DEFAULT_IO_TIMEOUT));

        // Ephemeral X25519 keypair strictly in RAM (zeroized on drop).
        let mobile_kp = X25519Keypair::generate();
        let mobile_fp = compute_key_fingerprint(&mobile_kp.public_bytes());
        let resolved_device_key_id = device_key_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("mob_{}", &mobile_fp.replace('-', "")[..12]));

        let mut session = EncryptedSession::derive(
            &mobile_kp,
            desktop_public_key,
            pairing_code,
            SessionRole::Mobile,
        )?;

        let hello = ClientHello {
            msg_type: "client_hello",
            version: FRAME_VERSION,
            mobile_public_key_b64: mobile_kp.public_b64(),
            pairing_code,
            device_key_id: Some(resolved_device_key_id.as_str()),
        };
        let hello_bytes = Zeroizing::new(serde_json::to_vec(&hello)?);
        write_wire_frame(&mut stream, &hello_bytes)?;
        drop(hello_bytes);
        drop(mobile_kp);

        let reply_raw = read_wire_frame(&mut stream)?.ok_or_else(|| {
            TransportError::Protocol("daemon closed connection during handshake".into())
        })?;
        let server_hello: ServerHello = serde_json::from_slice(&reply_raw)?;
        drop(reply_raw);

        if server_hello.msg_type != "server_hello" || server_hello.version != FRAME_VERSION {
            return Err(TransportError::Protocol(
                "unexpected server_hello message or version".into(),
            ));
        }
        if !server_hello.ok {
            return Err(TransportError::HandshakeRejected {
                code: server_hello
                    .error_code
                    .unwrap_or_else(|| "handshake_rejected".into()),
                message: server_hello
                    .error_message
                    .unwrap_or_else(|| "desktop rejected pairing handshake".into()),
            });
        }

        if server_hello.session_id.as_deref() != Some(session.session_id()) {
            return Err(TransportError::Protocol(
                "server_hello session_id mismatch".into(),
            ));
        }

        // Mutual key confirmation: decrypt desktop's confirm_frame via ChaCha20-Poly1305.
        let confirm_frame = server_hello
            .confirm_frame
            .ok_or_else(|| TransportError::Protocol("missing server confirm_frame".into()))?;
        let confirm_pt = session.decrypt(&confirm_frame, MOBILE_TRANSPORT_AAD)?;
        let confirm_val: Value = serde_json::from_slice(&confirm_pt)?;
        drop(confirm_pt);
        if confirm_val["ok"] != json!(true)
            || confirm_val["session_id"].as_str() != Some(session.session_id())
        {
            return Err(TransportError::Protocol(
                "server key-confirmation payload invalid".into(),
            ));
        }

        let desktop_fp = compute_key_fingerprint(&desktop_public_key);
        if let Some(ref srv_fp) = server_hello.desktop_key_fingerprint
            && srv_fp != &desktop_fp
        {
            return Err(TransportError::Protocol(
                "server_hello desktop_key_fingerprint mismatch".into(),
            ));
        }

        let metadata = PersistedDeviceMetadata {
            schema_version: 1,
            device_key_id: resolved_device_key_id,
            desktop_endpoint: endpoint.trim().to_string(),
            relay_endpoint: relay.map(str::to_string),
            desktop_public_key_b64: encode_key_b64(&desktop_public_key),
            desktop_key_fingerprint: desktop_fp,
            desktop_device_id: desktop_device_id.map(str::to_string),
            paired_at_ms: current_unix_ms(),
        };

        Ok(Self {
            stream,
            session,
            metadata,
            next_id: 1,
        })
    }

    pub fn session_id(&self) -> &str {
        self.session.session_id()
    }

    pub fn desktop_key_fingerprint(&self) -> &str {
        &self.metadata.desktop_key_fingerprint
    }

    pub fn metadata(&self) -> &PersistedDeviceMetadata {
        &self.metadata
    }

    /// Encrypt a JSON-RPC request frame without transmitting it (useful for custom transport or tamper tests).
    pub fn encrypt_rpc_frame(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<EncryptedFrame, TransportError> {
        let req_id = format!("mob-{}", self.next_id);
        self.next_id += 1;
        let req = json!({
            "id": req_id,
            "method": method,
            "params": params,
        });
        let plaintext = Zeroizing::new(serde_json::to_vec(&req)?);
        let frame = self.session.encrypt(&plaintext, MOBILE_TRANSPORT_AAD)?;
        Ok(frame)
    }

    /// Transmit an `EncryptedFrame` and read/decrypt the daemon's response frame.
    pub fn send_encrypted_frame_raw(
        &mut self,
        frame: &EncryptedFrame,
    ) -> Result<Value, TransportError> {
        let wire_out = serde_json::to_vec(frame)?;
        write_wire_frame(&mut self.stream, &wire_out)?;

        let reply_raw =
            read_wire_frame(&mut self.stream)?.ok_or_else(|| TransportError::RemoteRejected {
                code: "disconnected".into(),
                message: "daemon closed encrypted session".into(),
            })?;

        if let Ok(err_frame) = serde_json::from_slice::<TransportErrorFrame>(&reply_raw)
            && err_frame.msg_type == "transport_error"
        {
            return Err(TransportError::RemoteRejected {
                code: err_frame.error_code,
                message: err_frame.error_message,
            });
        }

        let resp_frame: EncryptedFrame = serde_json::from_slice(&reply_raw)?;
        drop(reply_raw);

        let plaintext = self.session.decrypt(&resp_frame, MOBILE_TRANSPORT_AAD)?;
        let rpc_resp: MobileRpcResponse = serde_json::from_slice(&plaintext)?;
        drop(plaintext);

        if rpc_resp.ok {
            Ok(rpc_resp.result.unwrap_or(Value::Null))
        } else {
            Err(TransportError::Rpc {
                code: rpc_resp.error_code.unwrap_or_else(|| "rpc_error".into()),
                message: rpc_resp
                    .error_message
                    .unwrap_or_else(|| "remote RPC failed".into()),
            })
        }
    }

    /// Execute an end-to-end encrypted JSON-RPC call against the paired desktop `emo-daemon`.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, TransportError> {
        let frame = self.encrypt_rpc_frame(method, params)?;
        self.send_encrypted_frame_raw(&frame)
    }

    pub fn status(&mut self) -> Result<Value, TransportError> {
        self.call("status", json!({}))
    }

    pub fn roster_list(
        &mut self,
        channel: Option<&str>,
        group_tag: Option<&str>,
        ai_only: bool,
    ) -> Result<Value, TransportError> {
        self.call(
            "roster_list",
            json!({
                "channel": channel,
                "group_tag": group_tag,
                "ai_only": ai_only,
            }),
        )
    }

    pub fn conversations_list(&mut self, channel: Option<&str>) -> Result<Value, TransportError> {
        self.call("conversations_list", json!({ "channel": channel }))
    }

    pub fn messages_fetch(
        &mut self,
        channel: &str,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Value, TransportError> {
        self.call(
            "messages_fetch",
            json!({
                "channel": channel,
                "conversation_id": conversation_id,
                "limit": limit,
            }),
        )
    }

    pub fn pending_list(&mut self, pending_only: bool) -> Result<Value, TransportError> {
        self.call("pending_list", json!({ "pending_only": pending_only }))
    }

    pub fn approval_decide(
        &mut self,
        approval_id: &str,
        decision: &str,
        expected_body_sha256: Option<&str>,
    ) -> Result<Value, TransportError> {
        self.call(
            "approval_decide",
            json!({
                "approval_id": approval_id,
                "decision": decision,
                "expected_body_sha256": expected_body_sha256,
            }),
        )
    }

    pub fn responder_get(
        &mut self,
        channel: Option<&str>,
        conversation_id: Option<&str>,
        contact_id: Option<&str>,
        group_id: Option<&str>,
    ) -> Result<Value, TransportError> {
        self.call(
            "responder_get",
            json!({
                "channel": channel,
                "conversation_id": conversation_id,
                "contact_id": contact_id,
                "group_id": group_id,
            }),
        )
    }

    pub fn responder_set(&mut self, params: Value) -> Result<Value, TransportError> {
        self.call("responder_set", params)
    }

    pub fn send_stage(
        &mut self,
        channel: &str,
        target: &str,
        text: &str,
    ) -> Result<Value, TransportError> {
        self.call(
            "send_stage",
            json!({
                "channel": channel,
                "target": target,
                "text": text,
            }),
        )
    }

    /// Gracefully close the TCP connection and zeroize all session keys.
    pub fn disconnect(self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn extract_tcp_authority(endpoint: &str) -> Result<String, TransportError> {
    let trimmed = endpoint.trim();
    let (_, rest) = trimmed.split_once("://").ok_or_else(|| {
        TransportError::InvalidEndpoint(endpoint.to_string(), "missing URI scheme")
    })?;
    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() || authority.contains('@') {
        return Err(TransportError::InvalidEndpoint(
            endpoint.to_string(),
            "missing host:port authority",
        ));
    }
    // Ensure a port is specified for raw TCP connection.
    let has_port = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket
            .split_once("]:")
            .is_some_and(|(_, port)| !port.is_empty())
    } else {
        authority
            .rsplit_once(':')
            .is_some_and(|(_, port)| !port.is_empty())
    };
    if !has_port {
        return Err(TransportError::InvalidEndpoint(
            endpoint.to_string(),
            "endpoint must include explicit :port",
        ));
    }
    Ok(authority.to_string())
}

fn read_wire_frame(stream: &mut TcpStream) -> Result<Option<Zeroizing<Vec<u8>>>, TransportError> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(TransportError::Io(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_FRAME_BYTES {
        return Err(TransportError::Protocol(format!(
            "wire frame length {len} outside 1..={MAX_WIRE_FRAME_BYTES}"
        )));
    }
    let mut buf = Zeroizing::new(vec![0u8; len]);
    stream.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_wire_frame(stream: &mut TcpStream, payload: &[u8]) -> Result<(), TransportError> {
    if payload.is_empty() || payload.len() > MAX_WIRE_FRAME_BYTES {
        return Err(TransportError::Protocol(format!(
            "wire frame length {} outside 1..={MAX_WIRE_FRAME_BYTES}",
            payload.len()
        )));
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    stream.write_all(&len_bytes)?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ipv4_and_ipv6_tcp_authorities() {
        assert_eq!(
            extract_tcp_authority("tcp://127.0.0.1:8787").unwrap(),
            "127.0.0.1:8787"
        );
        assert_eq!(
            extract_tcp_authority("wss://192.168.1.42:9443/ws").unwrap(),
            "192.168.1.42:9443"
        );
        assert_eq!(
            extract_tcp_authority("tcp://[::1]:8787/pair").unwrap(),
            "[::1]:8787"
        );
        assert!(extract_tcp_authority("tcp://127.0.0.1").is_err());
    }
}
