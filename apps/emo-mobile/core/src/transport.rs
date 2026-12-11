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
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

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
    #[error("no reconnect credentials in memory; pair again to reconnect")]
    NoReconnectCredentials,
}

impl TransportError {
    /// Returns true when the error represents a broken or dropped transport/session
    /// that can be recovered via a fresh E2EE re-handshake.
    pub fn is_recoverable_drop(&self) -> bool {
        matches!(
            self,
            Self::Io(_) | Self::RemoteRejected { .. } | Self::Crypto(_) | Self::Protocol(_)
        )
    }
}

/// Default initial reconnect backoff (1s).
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
/// Default maximum exponential reconnect backoff cap (30s).
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
/// Default maximum consecutive reconnect attempts before resting in `Disconnected`.
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 8;
/// Default heartbeat interval (15s).
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 15_000;
/// Default heartbeat liveness timeout (45s).
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: u64 = 45_000;

/// Exponential backoff and heartbeat liveness policy for the mobile E2EE transport.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub max_attempts: Option<u32>,
    pub heartbeat_interval_ms: u64,
    pub heartbeat_timeout_ms: u64,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_backoff_ms: DEFAULT_INITIAL_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            max_attempts: Some(DEFAULT_MAX_RECONNECT_ATTEMPTS),
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            heartbeat_timeout_ms: DEFAULT_HEARTBEAT_TIMEOUT_MS,
        }
    }
}

impl ReconnectPolicy {
    /// Compute deterministic capped exponential backoff in milliseconds for 1-based `attempt`.
    pub fn backoff_for_attempt(&self, attempt: u32) -> u64 {
        if attempt == 0 {
            return 0;
        }
        let base = self.initial_backoff_ms.max(1);
        let cap = self.max_backoff_ms.max(base);
        let shift = (attempt - 1).min(30);
        let factor = 1u64 << shift;
        base.saturating_mul(factor).min(cap)
    }
}

/// Observable E2EE transport lifecycle state exposed to mobile & HarmonyOS shells.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TransportConnectionState {
    Disconnected,
    Connecting,
    Connected {
        session_id: String,
        last_heartbeat_ms: u64,
        reconnect_count: u32,
    },
    Reconnecting {
        attempt: u32,
        backoff_ms: u64,
        next_retry_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_error: Option<String>,
    },
}

/// Pure deterministic E2EE auto-reconnect + heartbeat state machine.
///
/// Transitions:
/// `Disconnected` -> `Connecting` -> `Connected` -> `Reconnecting { attempt, backoff_ms }` -> `Connected` (on resume) or `Disconnected` (on exhaustion / explicit disconnect).
#[derive(Debug, Clone)]
pub struct TransportStateMachine {
    policy: ReconnectPolicy,
    state: TransportConnectionState,
    consecutive_failures: u32,
    total_reconnects: u32,
    has_connected_once: bool,
}

impl Default for TransportStateMachine {
    fn default() -> Self {
        Self::new(ReconnectPolicy::default())
    }
}

impl TransportStateMachine {
    pub fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            state: TransportConnectionState::Disconnected,
            consecutive_failures: 0,
            total_reconnects: 0,
            has_connected_once: false,
        }
    }

    pub fn policy(&self) -> ReconnectPolicy {
        self.policy
    }

    pub fn state(&self) -> &TransportConnectionState {
        &self.state
    }

    pub fn begin_connect(&mut self) -> &TransportConnectionState {
        self.state = TransportConnectionState::Connecting;
        &self.state
    }

    pub fn on_connected(&mut self, session_id: String, now_ms: u64) -> &TransportConnectionState {
        if self.has_connected_once && self.consecutive_failures > 0 {
            self.total_reconnects = self.total_reconnects.saturating_add(1);
        }
        self.has_connected_once = true;
        self.consecutive_failures = 0;
        self.state = TransportConnectionState::Connected {
            session_id,
            last_heartbeat_ms: now_ms,
            reconnect_count: self.total_reconnects,
        };
        &self.state
    }

    pub fn on_heartbeat_ack(&mut self, now_ms: u64) -> bool {
        if let TransportConnectionState::Connected {
            ref mut last_heartbeat_ms,
            ..
        } = self.state
        {
            *last_heartbeat_ms = (*last_heartbeat_ms).max(now_ms);
            true
        } else {
            false
        }
    }

    pub fn needs_heartbeat(&self, now_ms: u64) -> bool {
        match self.state {
            TransportConnectionState::Connected {
                last_heartbeat_ms, ..
            } => now_ms.saturating_sub(last_heartbeat_ms) >= self.policy.heartbeat_interval_ms,
            _ => false,
        }
    }

    pub fn is_heartbeat_timed_out(&self, now_ms: u64) -> bool {
        match self.state {
            TransportConnectionState::Connected {
                last_heartbeat_ms, ..
            } => now_ms.saturating_sub(last_heartbeat_ms) >= self.policy.heartbeat_timeout_ms,
            _ => false,
        }
    }

    pub fn on_transport_drop(
        &mut self,
        now_ms: u64,
        reason: impl Into<String>,
    ) -> &TransportConnectionState {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if let Some(max) = self.policy.max_attempts
            && self.consecutive_failures > max
        {
            self.state = TransportConnectionState::Disconnected;
            return &self.state;
        }
        let backoff_ms = self.policy.backoff_for_attempt(self.consecutive_failures);
        self.state = TransportConnectionState::Reconnecting {
            attempt: self.consecutive_failures,
            backoff_ms,
            next_retry_at_ms: now_ms.saturating_add(backoff_ms),
            last_error: Some(reason.into()),
        };
        &self.state
    }

    pub fn should_retry_now(&self, now_ms: u64) -> bool {
        match self.state {
            TransportConnectionState::Reconnecting {
                next_retry_at_ms, ..
            } => now_ms >= next_retry_at_ms,
            _ => false,
        }
    }

    pub fn on_disconnect(&mut self) -> &TransportConnectionState {
        self.consecutive_failures = 0;
        self.state = TransportConnectionState::Disconnected;
        &self.state
    }
}

/// Strictly in-memory reconnect credentials for automatic E2EE re-handshake.
/// Never serialized or written to disk; automatically zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct ReconnectCredentials {
    endpoint: String,
    relay: Option<String>,
    desktop_device_id: Option<String>,
    #[zeroize(skip)]
    desktop_public_key: [u8; 32],
    pairing_code: String,
    device_key_id: Option<String>,
}

/// Resilient auto-reconnecting E2EE TCP transport client with heartbeat liveness
/// tracking and automatic X25519 + HKDF-SHA256 + ChaCha20-Poly1305 re-handshake.
pub struct ResilientMobileTransport {
    fsm: TransportStateMachine,
    client: Option<MobileTransportClient>,
    credentials: Option<ReconnectCredentials>,
}

impl Default for ResilientMobileTransport {
    fn default() -> Self {
        Self::new(ReconnectPolicy::default())
    }
}

impl ResilientMobileTransport {
    pub fn new(policy: ReconnectPolicy) -> Self {
        Self {
            fsm: TransportStateMachine::new(policy),
            client: None,
            credentials: None,
        }
    }

    pub fn state(&self) -> &TransportConnectionState {
        self.fsm.state()
    }

    pub fn policy(&self) -> ReconnectPolicy {
        self.fsm.policy()
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_some()
            && matches!(self.fsm.state(), TransportConnectionState::Connected { .. })
    }

    pub fn metadata(&self) -> Option<&PersistedDeviceMetadata> {
        self.client.as_ref().map(MobileTransportClient::metadata)
    }

    pub fn session_id(&self) -> Option<&str> {
        self.client.as_ref().map(MobileTransportClient::session_id)
    }

    /// Connect using a parsed `PairingPayload`, caching in-memory `ZeroizeOnDrop`
    /// reconnect parameters for transparent session re-handshake on transient drops.
    pub fn connect_payload(
        &mut self,
        payload: &PairingPayload,
        device_key_id: Option<&str>,
        now_ms: u64,
    ) -> Result<String, TransportError> {
        if let Some(old) = self.client.take() {
            old.disconnect();
        }
        self.credentials = Some(ReconnectCredentials {
            endpoint: payload.endpoint.clone(),
            relay: payload.relay.clone(),
            desktop_device_id: payload.device_id.clone(),
            desktop_public_key: payload.desktop_public_key,
            pairing_code: payload.pairing_code.clone(),
            device_key_id: device_key_id.map(str::to_string),
        });
        self.establish_fresh_session(now_ms)
    }

    /// Update strictly in-memory reconnect credentials (e.g. refreshed pairing URI)
    /// prior to triggering a re-handshake.
    pub fn update_resume_pairing(&mut self, payload: &PairingPayload, device_key_id: Option<&str>) {
        self.credentials = Some(ReconnectCredentials {
            endpoint: payload.endpoint.clone(),
            relay: payload.relay.clone(),
            desktop_device_id: payload.device_id.clone(),
            desktop_public_key: payload.desktop_public_key,
            pairing_code: payload.pairing_code.clone(),
            device_key_id: device_key_id.map(str::to_string),
        });
    }

    /// Trigger an immediate E2EE re-handshake deriving fresh X25519 + ChaCha20-Poly1305 keys.
    pub fn reconnect_now(&mut self, now_ms: u64) -> Result<String, TransportError> {
        if let Some(old) = self.client.take() {
            old.disconnect();
        }
        self.establish_fresh_session(now_ms)
    }

    /// Check heartbeat liveness and send an encrypted `status` heartbeat probe.
    /// If the connection dropped or timed out and `auto_reconnect` is true, performs
    /// an automatic E2EE re-handshake and verifies liveness on the fresh session.
    pub fn heartbeat(
        &mut self,
        now_ms: u64,
        auto_reconnect: bool,
    ) -> Result<Value, TransportError> {
        if self.fsm.is_heartbeat_timed_out(now_ms) {
            if let Some(old) = self.client.take() {
                old.disconnect();
            }
            self.fsm.on_transport_drop(now_ms, "heartbeat_timeout");
        }

        if self.client.is_none() {
            if auto_reconnect && self.credentials.is_some() {
                self.establish_fresh_session(now_ms)?;
            } else {
                return Err(TransportError::RemoteRejected {
                    code: "not_connected".into(),
                    message: "no active E2EE transport connection".into(),
                });
            }
        }

        let res = self.client.as_mut().expect("client present").status();
        match res {
            Ok(val) => {
                self.fsm.on_heartbeat_ack(now_ms);
                Ok(val)
            }
            Err(err) if err.is_recoverable_drop() => {
                if let Some(old) = self.client.take() {
                    old.disconnect();
                }
                self.fsm.on_transport_drop(now_ms, err.to_string());
                if auto_reconnect && self.credentials.is_some() {
                    self.establish_fresh_session(now_ms)?;
                    let retry = self.client.as_mut().expect("reconnected client").status()?;
                    self.fsm.on_heartbeat_ack(now_ms);
                    Ok(retry)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Execute an encrypted JSON-RPC call with optional automatic E2EE re-handshake
    /// and single transparent retry when the underlying TCP transport drops.
    pub fn call_with_reconnect(
        &mut self,
        method: &str,
        params: Value,
        now_ms: u64,
        auto_reconnect: bool,
    ) -> Result<Value, TransportError> {
        if self.client.is_none() {
            if auto_reconnect && self.credentials.is_some() {
                self.establish_fresh_session(now_ms)?;
            } else {
                return Err(TransportError::RemoteRejected {
                    code: "not_connected".into(),
                    message: "no active E2EE transport connection".into(),
                });
            }
        }

        let first = self
            .client
            .as_mut()
            .expect("client present")
            .call(method, params.clone());
        match first {
            Ok(val) => {
                self.fsm.on_heartbeat_ack(now_ms);
                Ok(val)
            }
            Err(err) if err.is_recoverable_drop() => {
                if let Some(old) = self.client.take() {
                    old.disconnect();
                }
                self.fsm.on_transport_drop(now_ms, err.to_string());
                if auto_reconnect && self.credentials.is_some() {
                    self.establish_fresh_session(now_ms)?;
                    let retry = self
                        .client
                        .as_mut()
                        .expect("reconnected client")
                        .call(method, params)?;
                    self.fsm.on_heartbeat_ack(now_ms);
                    Ok(retry)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Gracefully disconnect, zeroize all session keys and in-memory reconnect credentials,
    /// and transition to `Disconnected`.
    pub fn disconnect(&mut self) -> bool {
        let was_connected = if let Some(client) = self.client.take() {
            client.disconnect();
            true
        } else {
            false
        };
        self.credentials = None;
        self.fsm.on_disconnect();
        was_connected
    }

    fn establish_fresh_session(&mut self, now_ms: u64) -> Result<String, TransportError> {
        let Some(creds) = self.credentials.as_ref() else {
            self.fsm.on_disconnect();
            return Err(TransportError::NoReconnectCredentials);
        };
        self.fsm.begin_connect();
        match MobileTransportClient::connect_internal(
            &creds.endpoint,
            creds.relay.as_deref(),
            creds.desktop_device_id.as_deref(),
            creds.desktop_public_key,
            &creds.pairing_code,
            creds.device_key_id.as_deref(),
        ) {
            Ok(client) => {
                let session_id = client.session_id().to_string();
                self.client = Some(client);
                self.fsm.on_connected(session_id.clone(), now_ms);
                Ok(session_id)
            }
            Err(err) => {
                self.fsm.on_transport_drop(now_ms, err.to_string());
                Err(err)
            }
        }
    }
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

    #[test]
    fn reconnect_state_machine_exponential_backoff_cap_and_heartbeat_transitions() {
        let policy = ReconnectPolicy {
            initial_backoff_ms: 1_000,
            max_backoff_ms: 8_000,
            max_attempts: Some(5),
            heartbeat_interval_ms: 10_000,
            heartbeat_timeout_ms: 30_000,
        };
        let mut fsm = TransportStateMachine::new(policy);
        assert_eq!(*fsm.state(), TransportConnectionState::Disconnected);

        // Connecting -> Connected
        assert_eq!(*fsm.begin_connect(), TransportConnectionState::Connecting);
        fsm.on_connected("sess-1".into(), 100_000);
        assert_eq!(
            *fsm.state(),
            TransportConnectionState::Connected {
                session_id: "sess-1".into(),
                last_heartbeat_ms: 100_000,
                reconnect_count: 0,
            }
        );

        // Heartbeat interval & timeout checks
        assert!(!fsm.needs_heartbeat(109_999));
        assert!(fsm.needs_heartbeat(110_000));
        assert!(!fsm.is_heartbeat_timed_out(129_999));
        assert!(fsm.is_heartbeat_timed_out(130_000));
        assert!(fsm.on_heartbeat_ack(115_000));
        assert!(!fsm.is_heartbeat_timed_out(144_999));

        // Drops advance exponential backoff: 1s -> 2s -> 4s -> 8s (cap) -> 8s (cap) -> Disconnected
        let expected = [(1, 1_000), (2, 2_000), (3, 4_000), (4, 8_000), (5, 8_000)];
        let mut now = 200_000;
        for (attempt, backoff_ms) in expected {
            let st = fsm
                .on_transport_drop(now, format!("drop-{attempt}"))
                .clone();
            assert_eq!(
                st,
                TransportConnectionState::Reconnecting {
                    attempt,
                    backoff_ms,
                    next_retry_at_ms: now + backoff_ms,
                    last_error: Some(format!("drop-{attempt}")),
                }
            );
            assert!(!fsm.should_retry_now(now + backoff_ms - 1));
            assert!(fsm.should_retry_now(now + backoff_ms));
            now += backoff_ms;
        }

        // Attempt 6 exceeds max_attempts (5) -> transitions cleanly to Disconnected
        assert_eq!(
            *fsm.on_transport_drop(now, "drop-6"),
            TransportConnectionState::Disconnected
        );

        // Recovering after a failure increments reconnect_count and resets failure counter
        fsm.on_transport_drop(300_000, "transient");
        fsm.begin_connect();
        fsm.on_connected("sess-2".into(), 302_000);
        assert_eq!(
            *fsm.state(),
            TransportConnectionState::Connected {
                session_id: "sess-2".into(),
                last_heartbeat_ms: 302_000,
                reconnect_count: 1,
            }
        );

        fsm.on_disconnect();
        assert_eq!(*fsm.state(), TransportConnectionState::Disconnected);
    }

    #[test]
    fn resilient_transport_auto_rehandshakes_fresh_e2ee_session_on_drop() {
        use std::net::TcpListener;
        use std::thread;

        let desktop_kp = X25519Keypair::generate();
        let desktop_pub = desktop_kp.public_bytes();
        let desktop_fp = compute_key_fingerprint(&desktop_pub);
        let pairing_code = "RECON-E2EE-4242";

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("tcp://127.0.0.1:{port}");

        // Mock desktop E2EE server:
        // - Connection #1: completes handshake, serves 1 status heartbeat, then abruptly drops socket
        //   on the next request.
        // - Connection #2: completes fresh X25519 re-handshake and serves the retried RPC cleanly.
        let server_handle = thread::spawn(move || {
            for conn_idx in 0..2 {
                let (mut sock, _) = listener.accept().expect("accept client");
                let hello_raw = read_wire_frame(&mut sock)
                    .expect("read client_hello")
                    .expect("non-eof");
                let hello: Value = serde_json::from_slice(&hello_raw).unwrap();
                let mob_pub = crate::pairing::decode_public_key(
                    hello["mobile_public_key_b64"].as_str().unwrap(),
                )
                .unwrap();
                assert_eq!(hello["pairing_code"].as_str().unwrap(), pairing_code);

                let mut srv_sess = EncryptedSession::derive(
                    &desktop_kp,
                    mob_pub,
                    pairing_code,
                    SessionRole::Desktop,
                )
                .unwrap();

                let confirm_pt = serde_json::to_vec(&json!({
                    "ok": true,
                    "session_id": srv_sess.session_id(),
                }))
                .unwrap();
                let confirm_frame = srv_sess.encrypt(&confirm_pt, MOBILE_TRANSPORT_AAD).unwrap();
                let server_hello = serde_json::to_vec(&json!({
                    "type": "server_hello",
                    "version": FRAME_VERSION,
                    "ok": true,
                    "session_id": srv_sess.session_id(),
                    "desktop_key_fingerprint": desktop_fp,
                    "confirm_frame": confirm_frame,
                }))
                .unwrap();
                write_wire_frame(&mut sock, &server_hello).unwrap();

                if conn_idx == 0 {
                    // Handle heartbeat #1 cleanly.
                    let req_raw = read_wire_frame(&mut sock).unwrap().unwrap();
                    let req_frame: EncryptedFrame = serde_json::from_slice(&req_raw).unwrap();
                    let pt = srv_sess.decrypt(&req_frame, MOBILE_TRANSPORT_AAD).unwrap();
                    let req: Value = serde_json::from_slice(&pt).unwrap();
                    assert_eq!(req["method"], "status");
                    let resp_pt = serde_json::to_vec(&json!({
                        "id": req["id"],
                        "ok": true,
                        "result": { "running": true, "conn": 1 }
                    }))
                    .unwrap();
                    let resp_frame = srv_sess.encrypt(&resp_pt, MOBILE_TRANSPORT_AAD).unwrap();
                    write_wire_frame(&mut sock, &serde_json::to_vec(&resp_frame).unwrap()).unwrap();

                    // Read next request then drop the socket abruptly without responding!
                    let _dropped = read_wire_frame(&mut sock);
                    drop(sock);
                } else {
                    // Handle retried call after automatic X25519 re-handshake.
                    let req_raw = read_wire_frame(&mut sock).unwrap().unwrap();
                    let req_frame: EncryptedFrame = serde_json::from_slice(&req_raw).unwrap();
                    let pt = srv_sess.decrypt(&req_frame, MOBILE_TRANSPORT_AAD).unwrap();
                    let req: Value = serde_json::from_slice(&pt).unwrap();
                    assert_eq!(req["method"], "roster_list");
                    let resp_pt = serde_json::to_vec(&json!({
                        "id": req["id"],
                        "ok": true,
                        "result": { "recovered": true, "conn": 2 }
                    }))
                    .unwrap();
                    let resp_frame = srv_sess.encrypt(&resp_pt, MOBILE_TRANSPORT_AAD).unwrap();
                    write_wire_frame(&mut sock, &serde_json::to_vec(&resp_frame).unwrap()).unwrap();
                }
            }
        });

        let uri = crate::pairing::format_pairing_uri(
            &endpoint,
            &desktop_pub,
            pairing_code,
            None,
            Some("desk-recon"),
            None,
        )
        .unwrap();
        let payload = parse_pairing_uri(&uri, None).unwrap();

        let mut transport = ResilientMobileTransport::default();
        let sess1 = transport
            .connect_payload(&payload, Some("ios-recon-1"), 1_000)
            .expect("initial E2EE connect");
        assert!(transport.is_connected());

        // Heartbeat #1 succeeds on connection #1.
        let hb = transport.heartbeat(2_000, true).expect("heartbeat 1 ok");
        assert_eq!(hb["conn"], 1);

        // Next call hits abrupt socket drop -> auto-reconnect derives brand-new E2EE session keys -> succeeds!
        let res = transport
            .call_with_reconnect("roster_list", json!({}), 3_000, true)
            .expect("transparent auto-reconnect succeeds");
        assert_eq!(res["recovered"], true);
        assert_eq!(res["conn"], 2);

        let sess2 = transport.session_id().expect("active session").to_string();
        assert_ne!(
            sess1, sess2,
            "re-handshake must negotiate fresh ephemeral X25519 session keys"
        );
        assert_eq!(
            *transport.state(),
            TransportConnectionState::Connected {
                session_id: sess2,
                last_heartbeat_ms: 3_000,
                reconnect_count: 1,
            }
        );

        assert!(transport.disconnect());
        assert_eq!(*transport.state(), TransportConnectionState::Disconnected);
        server_handle
            .join()
            .expect("server thread cleanly finished");
    }
}
