//! Opt-in live E2EE mobile transport server for `emo-daemon`.
//!
//! Security invariants:
//! - Disabled by default: `emo-daemon` opens ZERO network ports until the human owner
//!   explicitly runs `emo pair --listen` or `IpcCommand::PairStartListener`.
//! - Handshake verifies the short-lived one-time pairing code in constant time against
//!   in-memory `PairingManager`, consumes it immediately (single-use), and derives
//!   bidirectional ChaCha20-Poly1305 keys via X25519 + HKDF-SHA256 matching
//!   `apps/emo-mobile/core/src/crypto.rs` byte-for-byte.
//! - All session keys and plaintext RPC frames live strictly in RAM (`ZeroizeOnDrop` /
//!   `Zeroizing`) and are never logged or written to disk.
//! - Wrong/expired pairing codes and tampered/replayed ciphertexts fail closed and
//!   disconnect immediately.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use emo_core::now_unix_ms;
use emo_proto::{Actor, IpcCommand, ResponderPolicy, ResponderScope};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, watch};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::DaemonError;
use crate::pairing::{compute_key_fingerprint, decode_base64url_nopad, encode_base64url_nopad};
use crate::server::{DaemonRuntime, dispatch_authenticated_command};

/// Wire protocol version matching `apps/emo-mobile/core/src/crypto.rs::FRAME_VERSION`.
pub const MOBILE_FRAME_VERSION: u8 = 1;
/// Protocol AAD context bound into every authenticated mobile transport frame.
pub const MOBILE_TRANSPORT_AAD: &[u8] = b"emo-mobile-v1";
/// Maximum plaintext frame size (1 MiB), matching `apps/emo-mobile/core`.
pub const MAX_FRAME_PLAINTEXT_BYTES: usize = 1024 * 1024;
/// Maximum raw TCP length-prefixed wire frame size (2 MiB, covers base64url + JSON envelope).
pub const MAX_WIRE_FRAME_BYTES: usize = 2 * 1024 * 1024;
/// Default opt-in bind address (loopback ephemeral port).
pub const DEFAULT_MOBILE_BIND: &str = "127.0.0.1:0";
/// Maximum concurrent active mobile TCP sessions per daemon.
const MAX_CONCURRENT_MOBILE_CONNS: usize = 16;
/// Handshake read/write timeout to prevent stalled connections holding resources.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Sliding replay window width matching `apps/emo-mobile/core/src/crypto.rs`.
const REPLAY_WINDOW_SIZE: u64 = 64;

const DOMAIN_SALT_LABEL: &[u8] = b"emo-mobile-e2ee-v1";
const INFO_M2D_KEY: &[u8] = b"emo-v1/m2d/chacha20poly1305-key";
const INFO_D2M_KEY: &[u8] = b"emo-v1/d2m/chacha20poly1305-key";
const INFO_M2D_NONCE: &[u8] = b"emo-v1/m2d/nonce-prefix";
const INFO_D2M_NONCE: &[u8] = b"emo-v1/d2m/nonce-prefix";
const INFO_SESSION_ID: &[u8] = b"emo-v1/session-id";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameDirection {
    MobileToDesktop,
    DesktopToMobile,
}

impl FrameDirection {
    fn as_aad_tag(self) -> &'static [u8] {
        match self {
            Self::MobileToDesktop => b"m2d",
            Self::DesktopToMobile => b"d2m",
        }
    }
}

/// Wire-format authenticated envelope matching `apps/emo-mobile/core/src/crypto.rs::EncryptedFrame`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EncryptedFrame {
    pub version: u8,
    pub session_id: String,
    pub direction: FrameDirection,
    pub seq: u64,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

#[derive(Debug, Default, Clone)]
struct ReplayWindow {
    initialized: bool,
    max_seq: u64,
    bitmap: u64,
}

impl ReplayWindow {
    fn check(&self, seq: u64) -> Result<(), &'static str> {
        if !self.initialized || seq > self.max_seq {
            return Ok(());
        }
        let delta = self.max_seq - seq;
        if delta >= REPLAY_WINDOW_SIZE || (self.bitmap & (1u64 << delta)) != 0 {
            return Err("replayed_frame");
        }
        Ok(())
    }

    fn record(&mut self, seq: u64) {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.bitmap = 1;
            return;
        }
        if seq > self.max_seq {
            let shift = seq - self.max_seq;
            if shift >= REPLAY_WINDOW_SIZE {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << shift) | 1;
            }
            self.max_seq = seq;
        } else {
            let delta = self.max_seq - seq;
            if delta < REPLAY_WINDOW_SIZE {
                self.bitmap |= 1u64 << delta;
            }
        }
    }
}

/// Desktop-side bidirectional E2EE session state (`ZeroizeOnDrop`).
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct DesktopEncryptedSession {
    session_id: String,
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_nonce_prefix: [u8; 4],
    rx_nonce_prefix: [u8; 4],
    #[zeroize(skip)]
    tx_seq: u64,
    #[zeroize(skip)]
    rx_replay: ReplayWindow,
}

impl DesktopEncryptedSession {
    /// Derive desktop session keys matching `apps/emo-mobile/core/src/crypto.rs::EncryptedSession::derive`.
    pub fn derive(
        desktop_secret: &StaticSecret,
        desktop_public_key: [u8; 32],
        mobile_public_key: [u8; 32],
        pairing_code: &str,
    ) -> Result<Self, &'static str> {
        let remote_pub = PublicKey::from(mobile_public_key);
        let shared = desktop_secret.diffie_hellman(&remote_pub);
        if !shared.was_contributory() {
            return Err("weak_peer_key");
        }

        let mut salt_hasher = Sha256::new();
        salt_hasher.update(DOMAIN_SALT_LABEL);
        salt_hasher.update(mobile_public_key);
        salt_hasher.update(desktop_public_key);
        salt_hasher.update(pairing_code.as_bytes());
        let salt_bytes: [u8; 32] = salt_hasher.finalize().into();
        let salt = Zeroizing::new(salt_bytes);

        let hk = Hkdf::<Sha256>::new(Some(&salt[..]), shared.as_bytes());

        let mut m2d_key = Zeroizing::new([0u8; 32]);
        let mut d2m_key = Zeroizing::new([0u8; 32]);
        let mut m2d_nonce = Zeroizing::new([0u8; 4]);
        let mut d2m_nonce = Zeroizing::new([0u8; 4]);
        let mut session_id_raw = [0u8; 16];

        hk.expand(INFO_M2D_KEY, m2d_key.as_mut())
            .map_err(|_| "hkdf_failed")?;
        hk.expand(INFO_D2M_KEY, d2m_key.as_mut())
            .map_err(|_| "hkdf_failed")?;
        hk.expand(INFO_M2D_NONCE, m2d_nonce.as_mut())
            .map_err(|_| "hkdf_failed")?;
        hk.expand(INFO_D2M_NONCE, d2m_nonce.as_mut())
            .map_err(|_| "hkdf_failed")?;
        hk.expand(INFO_SESSION_ID, &mut session_id_raw)
            .map_err(|_| "hkdf_failed")?;

        Ok(Self {
            session_id: hex::encode(session_id_raw),
            tx_key: *d2m_key,
            rx_key: *m2d_key,
            tx_nonce_prefix: *d2m_nonce,
            rx_nonce_prefix: *m2d_nonce,
            tx_seq: 0,
            rx_replay: ReplayWindow::default(),
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn encrypt(
        &mut self,
        plaintext: &[u8],
        aad_context: &[u8],
    ) -> Result<EncryptedFrame, &'static str> {
        if plaintext.len() > MAX_FRAME_PLAINTEXT_BYTES {
            return Err("plaintext_too_large");
        }
        if self.tx_seq == u64::MAX {
            return Err("nonce_exhausted");
        }
        let seq = self.tx_seq;
        let direction = FrameDirection::DesktopToMobile;
        let nonce_bytes = build_nonce(self.tx_nonce_prefix, seq);
        let aad = build_aad(&self.session_id, direction, seq, aad_context);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.tx_key));
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| "encryption_failed")?;
        self.tx_seq += 1;

        Ok(EncryptedFrame {
            version: MOBILE_FRAME_VERSION,
            session_id: self.session_id.clone(),
            direction,
            seq,
            nonce_b64: encode_base64url_nopad(&nonce_bytes),
            ciphertext_b64: encode_base64url_nopad(&ciphertext),
        })
    }

    pub fn decrypt(
        &mut self,
        frame: &EncryptedFrame,
        aad_context: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, &'static str> {
        if frame.version != MOBILE_FRAME_VERSION {
            return Err("unsupported_frame_version");
        }
        if !bool::from(
            frame
                .session_id
                .as_bytes()
                .ct_eq(self.session_id.as_bytes()),
        ) {
            return Err("session_mismatch");
        }
        if frame.direction != FrameDirection::MobileToDesktop {
            return Err("direction_mismatch");
        }
        let expected_nonce = build_nonce(self.rx_nonce_prefix, frame.seq);
        let provided_nonce = decode_base64url_nopad(&frame.nonce_b64).map_err(|_| "bad_nonce")?;
        if provided_nonce.len() != 12 || !bool::from(provided_nonce.ct_eq(&expected_nonce)) {
            return Err("nonce_mismatch");
        }
        self.rx_replay.check(frame.seq)?;

        let ciphertext =
            decode_base64url_nopad(&frame.ciphertext_b64).map_err(|_| "bad_ciphertext_encoding")?;
        let aad = build_aad(&self.session_id, frame.direction, frame.seq, aad_context);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.rx_key));
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&expected_nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| "authentication_failed")?;

        self.rx_replay.record(frame.seq);
        Ok(Zeroizing::new(plaintext))
    }
}

fn build_nonce(prefix: [u8; 4], seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&prefix);
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn build_aad(session_id: &str, direction: FrameDirection, seq: u64, aad_context: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(32 + session_id.len() + aad_context.len());
    aad.extend_from_slice(b"emo-frame-v1\0");
    aad.extend_from_slice(session_id.as_bytes());
    aad.push(0);
    aad.extend_from_slice(direction.as_aad_tag());
    aad.push(0);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.push(0);
    aad.extend_from_slice(aad_context);
    aad
}

/// Snapshot of the opt-in mobile E2EE listener state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MobileListenerStatus {
    pub listening: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub active_sessions: usize,
}

struct ActiveMobileListener {
    requested_bind: String,
    bound_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    active_sessions: Arc<AtomicUsize>,
}

/// Manages the opt-in TCP mobile E2EE listener. Defaults to OFF (zero network ports open).
#[derive(Default)]
pub struct MobileListenerManager {
    inner: AsyncMutex<Option<ActiveMobileListener>>,
}

impl MobileListenerManager {
    pub fn new() -> Self {
        Self {
            inner: AsyncMutex::new(None),
        }
    }

    pub async fn status(&self) -> MobileListenerStatus {
        let guard = self.inner.lock().await;
        match guard.as_ref() {
            Some(active) => {
                let addr_str = active.bound_addr.to_string();
                MobileListenerStatus {
                    listening: true,
                    endpoint: Some(format!("tcp://{addr_str}")),
                    bound_addr: Some(addr_str),
                    active_sessions: active.active_sessions.load(Ordering::Relaxed),
                }
            }
            None => MobileListenerStatus {
                listening: false,
                bound_addr: None,
                endpoint: None,
                active_sessions: 0,
            },
        }
    }

    pub(crate) async fn start(
        &self,
        bind: Option<&str>,
        runtime: Arc<DaemonRuntime>,
    ) -> Result<MobileListenerStatus, DaemonError> {
        let requested = bind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MOBILE_BIND);

        let parsed_addr: SocketAddr = requested.parse().map_err(|_| {
            DaemonError::InvalidInput(format!(
                "invalid bind address `{requested}` (expected ip:port, e.g. 127.0.0.1:0)"
            ))
        })?;

        let mut guard = self.inner.lock().await;
        if let Some(existing) = guard.as_ref()
            && (bind.is_none() || existing.requested_bind == requested)
        {
            let addr_str = existing.bound_addr.to_string();
            return Ok(MobileListenerStatus {
                listening: true,
                endpoint: Some(format!("tcp://{addr_str}")),
                bound_addr: Some(addr_str),
                active_sessions: existing.active_sessions.load(Ordering::Relaxed),
            });
        }
        if let Some(old) = guard.take() {
            let _ = old.shutdown_tx.send(true);
            old.task.abort();
            let _ = old.task.await;
        }

        let listener = TcpListener::bind(parsed_addr).await?;
        let bound_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let active_sessions = Arc::new(AtomicUsize::new(0));
        let sessions_for_task = Arc::clone(&active_sessions);

        tracing::info!(
            bound_addr = %bound_addr,
            "started opt-in E2EE mobile pairing TCP listener"
        );

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let current = sessions_for_task.load(Ordering::Relaxed);
                                if current >= MAX_CONCURRENT_MOBILE_CONNS {
                                    drop(stream);
                                    continue;
                                }
                                let rt = Arc::clone(&runtime);
                                let conn_rx = shutdown_rx.clone();
                                let counter = Arc::clone(&sessions_for_task);
                                tokio::spawn(async move {
                                    let _guard = ActiveConnGuard::enter(counter);
                                    if let Err(err) = handle_mobile_connection(stream, rt, conn_rx).await {
                                        tracing::debug!(reason = %err, "mobile E2EE session closed");
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "mobile listener accept error");
                            }
                        }
                    }
                }
            }
        });

        let addr_str = bound_addr.to_string();
        *guard = Some(ActiveMobileListener {
            requested_bind: requested.to_string(),
            bound_addr,
            shutdown_tx,
            task,
            active_sessions,
        });

        Ok(MobileListenerStatus {
            listening: true,
            endpoint: Some(format!("tcp://{addr_str}")),
            bound_addr: Some(addr_str),
            active_sessions: 0,
        })
    }

    pub async fn stop(&self) -> bool {
        let mut guard = self.inner.lock().await;
        let Some(active) = guard.take() else {
            return false;
        };
        let _ = active.shutdown_tx.send(true);
        active.task.abort();
        let _ = active.task.await;
        tracing::info!(
            bound_addr = %active.bound_addr,
            "stopped opt-in E2EE mobile pairing TCP listener"
        );
        true
    }
}

struct ActiveConnGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveConnGuard {
    fn enter(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self { counter }
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Deserialize)]
struct ClientHello {
    #[serde(rename = "type")]
    msg_type: String,
    version: u8,
    mobile_public_key_b64: String,
    pairing_code: String,
    #[serde(default)]
    #[allow(dead_code)]
    device_key_id: Option<String>,
}

#[derive(Serialize)]
struct ServerHello {
    #[serde(rename = "type")]
    msg_type: &'static str,
    version: u8,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desktop_key_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirm_frame: Option<EncryptedFrame>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<&'static str>,
}

#[derive(Serialize)]
struct TransportErrorFrame {
    #[serde(rename = "type")]
    msg_type: &'static str,
    error_code: &'static str,
    error_message: &'static str,
}

#[derive(Deserialize)]
struct MobileRpcRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct MobileRpcResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
}

async fn read_wire_frame(
    stream: &mut TcpStream,
) -> Result<Option<Zeroizing<Vec<u8>>>, &'static str> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return Err("io_read_error"),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_FRAME_BYTES {
        return Err("invalid_wire_frame_len");
    }
    let mut payload = Zeroizing::new(vec![0u8; len]);
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|_| "io_read_error")?;
    Ok(Some(payload))
}

async fn write_wire_frame(stream: &mut TcpStream, payload: &[u8]) -> Result<(), &'static str> {
    if payload.is_empty() || payload.len() > MAX_WIRE_FRAME_BYTES {
        return Err("invalid_wire_frame_len");
    }
    let len_bytes = (payload.len() as u32).to_be_bytes();
    stream
        .write_all(&len_bytes)
        .await
        .map_err(|_| "io_write_error")?;
    stream
        .write_all(payload)
        .await
        .map_err(|_| "io_write_error")?;
    stream.flush().await.map_err(|_| "io_write_error")?;
    Ok(())
}

async fn send_server_hello_err(
    stream: &mut TcpStream,
    code: &'static str,
    message: &'static str,
) -> Result<(), &'static str> {
    let resp = ServerHello {
        msg_type: "server_hello",
        version: MOBILE_FRAME_VERSION,
        ok: false,
        session_id: None,
        desktop_key_fingerprint: None,
        confirm_frame: None,
        error_code: Some(code),
        error_message: Some(message),
    };
    let bytes = serde_json::to_vec(&resp).map_err(|_| "serialize_error")?;
    let _ = write_wire_frame(stream, &bytes).await;
    Ok(())
}

async fn send_transport_error(stream: &mut TcpStream, code: &'static str, message: &'static str) {
    let frame = TransportErrorFrame {
        msg_type: "transport_error",
        error_code: code,
        error_message: message,
    };
    if let Ok(bytes) = serde_json::to_vec(&frame) {
        let _ = write_wire_frame(stream, &bytes).await;
    }
}

async fn handle_mobile_connection(
    mut stream: TcpStream,
    runtime: Arc<DaemonRuntime>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), &'static str> {
    let _ = stream.set_nodelay(true);

    // 1. Read ClientHello under bounded handshake timeout.
    let hello_raw = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_wire_frame(&mut stream))
        .await
        .map_err(|_| "handshake_timeout")??
        .ok_or("eof_before_handshake")?;

    let mut hello: ClientHello = match serde_json::from_slice(&hello_raw) {
        Ok(h) => h,
        Err(_) => {
            let _ = send_server_hello_err(
                &mut stream,
                "invalid_handshake",
                "malformed client_hello payload",
            )
            .await;
            return Err("invalid_handshake");
        }
    };
    drop(hello_raw);

    if hello.msg_type != "client_hello" || hello.version != MOBILE_FRAME_VERSION {
        hello.pairing_code.zeroize();
        let _ = send_server_hello_err(
            &mut stream,
            "unsupported_version",
            "expected client_hello v1",
        )
        .await;
        return Err("unsupported_version");
    }

    // Decode mobile X25519 public key and reject all-zero keys.
    let mobile_pub_vec = match decode_base64url_nopad(&hello.mobile_public_key_b64) {
        Ok(v) if v.len() == 32 => v,
        _ => {
            hello.pairing_code.zeroize();
            let _ = send_server_hello_err(
                &mut stream,
                "invalid_public_key",
                "mobile_public_key_b64 must decode to 32 bytes",
            )
            .await;
            return Err("invalid_public_key");
        }
    };
    let mut mobile_pub = [0u8; 32];
    mobile_pub.copy_from_slice(&mobile_pub_vec);
    if mobile_pub.iter().all(|&b| b == 0) {
        hello.pairing_code.zeroize();
        let _ = send_server_hello_err(
            &mut stream,
            "weak_peer_key",
            "all-zero mobile public key rejected",
        )
        .await;
        return Err("weak_peer_key");
    }

    // 2. Constant-time pairing code verification + immediate single-use consumption.
    let now_ms = now_unix_ms().max(0) as u64;
    let consumed = runtime.consume_pairing_code(&hello.pairing_code, now_ms);
    hello.pairing_code.zeroize();

    let Some(consumed) = consumed else {
        let _ = send_server_hello_err(
            &mut stream,
            "invalid_pairing_code",
            "pairing code rejected, expired, or already consumed",
        )
        .await;
        return Err("invalid_pairing_code");
    };

    // 3. Derive bidirectional X25519 + HKDF-SHA256 + ChaCha20-Poly1305 session strictly in RAM.
    let desktop_fp = compute_key_fingerprint(&consumed.desktop_public_key);
    let session_res = DesktopEncryptedSession::derive(
        &consumed.desktop_secret,
        consumed.desktop_public_key,
        mobile_pub,
        &consumed.pairing_code,
    );
    // Drop & zeroize ephemeral desktop private key and pairing code immediately.
    drop(consumed);

    let mut session = match session_res {
        Ok(s) => s,
        Err(code) => {
            let _ = send_server_hello_err(
                &mut stream,
                "crypto_handshake_failed",
                "X25519/HKDF session derivation failed",
            )
            .await;
            return Err(code);
        }
    };

    // Encrypt key-confirmation frame so mobile mutually authenticates desktop's X25519 key.
    let confirm_plaintext = Zeroizing::new(
        serde_json::to_vec(&json!({
            "ok": true,
            "protocol": "emo-mobile-v1",
            "session_id": session.session_id(),
            "desktop_key_fingerprint": desktop_fp,
        }))
        .map_err(|_| "serialize_error")?,
    );
    let confirm_frame = session.encrypt(&confirm_plaintext, MOBILE_TRANSPORT_AAD)?;
    drop(confirm_plaintext);

    let server_hello = ServerHello {
        msg_type: "server_hello",
        version: MOBILE_FRAME_VERSION,
        ok: true,
        session_id: Some(session.session_id().to_string()),
        desktop_key_fingerprint: Some(desktop_fp),
        confirm_frame: Some(confirm_frame),
        error_code: None,
        error_message: None,
    };
    let hello_bytes = serde_json::to_vec(&server_hello).map_err(|_| "serialize_error")?;
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        write_wire_frame(&mut stream, &hello_bytes),
    )
    .await
    .map_err(|_| "handshake_timeout")??;

    // 4. Encrypted ChaCha20-Poly1305 JSON-RPC request/response loop strictly in RAM.
    loop {
        let raw_frame = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_wire_frame(&mut stream) => {
                match res? {
                    Some(bytes) => bytes,
                    None => break,
                }
            }
        };

        let encrypted: EncryptedFrame = match serde_json::from_slice(&raw_frame) {
            Ok(f) => f,
            Err(_) => {
                send_transport_error(
                    &mut stream,
                    "invalid_frame",
                    "expected authenticated EncryptedFrame",
                )
                .await;
                return Err("invalid_frame");
            }
        };
        drop(raw_frame);

        let plaintext = match session.decrypt(&encrypted, MOBILE_TRANSPORT_AAD) {
            Ok(pt) => pt,
            Err(err_code) => {
                // Fail closed immediately on any AEAD, nonce, direction, session, or replay failure.
                send_transport_error(
                    &mut stream,
                    "crypto_auth_failed",
                    "encrypted frame failed authentication or replay check",
                )
                .await;
                return Err(err_code);
            }
        };

        let rpc_resp = match serde_json::from_slice::<MobileRpcRequest>(&plaintext) {
            Ok(req) => dispatch_mobile_rpc(req, &runtime).await,
            Err(_) => MobileRpcResponse {
                id: None,
                ok: false,
                result: None,
                error_code: Some("invalid_request".into()),
                error_message: Some("malformed mobile RPC JSON".into()),
            },
        };
        drop(plaintext);

        let resp_plaintext =
            Zeroizing::new(serde_json::to_vec(&rpc_resp).map_err(|_| "serialize_error")?);
        let resp_frame = session.encrypt(&resp_plaintext, MOBILE_TRANSPORT_AAD)?;
        drop(resp_plaintext);

        let wire_out = serde_json::to_vec(&resp_frame).map_err(|_| "serialize_error")?;
        write_wire_frame(&mut stream, &wire_out).await?;
    }

    Ok(())
}

async fn dispatch_mobile_rpc(req: MobileRpcRequest, rt: &Arc<DaemonRuntime>) -> MobileRpcResponse {
    let req_id_str = req
        .id
        .as_ref()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "mob".into());

    let ipc_cmd = match map_mobile_method_to_ipc(&req.method, req.params) {
        Ok(cmd) => cmd,
        Err((code, msg)) => {
            return MobileRpcResponse {
                id: req.id,
                ok: false,
                result: None,
                error_code: Some(code.into()),
                error_message: Some(msg),
            };
        }
    };

    // Mobile client authenticated via the human owner's single-use E2EE QR pairing session.
    let resp = dispatch_authenticated_command(req_id_str, Actor::human(), ipc_cmd, rt).await;
    if resp.ok {
        MobileRpcResponse {
            id: req.id,
            ok: true,
            result: Some(resp.data.unwrap_or(Value::Null)),
            error_code: None,
            error_message: None,
        }
    } else {
        MobileRpcResponse {
            id: req.id,
            ok: false,
            result: None,
            error_code: resp.error_code,
            error_message: resp.error_message,
        }
    }
}

fn map_mobile_method_to_ipc(
    method: &str,
    params: Value,
) -> Result<IpcCommand, (&'static str, String)> {
    match method {
        "status" => Ok(IpcCommand::DaemonStatus),
        "roster_list" => {
            #[derive(Deserialize, Default)]
            struct P {
                #[serde(default)]
                channel: Option<String>,
                #[serde(default)]
                group_tag: Option<String>,
                #[serde(default)]
                ai_only: bool,
            }
            let p: P = if params.is_null() {
                P::default()
            } else {
                serde_json::from_value(params)
                    .map_err(|e| ("invalid_params", format!("roster_list params: {e}")))?
            };
            Ok(IpcCommand::ListRoster {
                channel: p.channel,
                group_tag: p.group_tag,
                ai_only: p.ai_only,
            })
        }
        "conversations_list" => {
            #[derive(Deserialize, Default)]
            struct P {
                #[serde(default)]
                channel: Option<String>,
            }
            let p: P = if params.is_null() {
                P::default()
            } else {
                serde_json::from_value(params)
                    .map_err(|e| ("invalid_params", format!("conversations_list params: {e}")))?
            };
            Ok(IpcCommand::ListConversations { channel: p.channel })
        }
        "messages_fetch" => {
            #[derive(Deserialize)]
            struct P {
                #[serde(default)]
                channel: Option<String>,
                #[serde(default)]
                conversation_id: Option<String>,
                #[serde(default)]
                since_seq: Option<u64>,
                #[serde(default)]
                limit: Option<usize>,
            }
            let p: P = serde_json::from_value(params)
                .map_err(|e| ("invalid_params", format!("messages_fetch params: {e}")))?;
            if let (Some(ch), Some(conv)) = (p.channel.as_ref(), p.conversation_id.as_ref()) {
                Ok(IpcCommand::FetchMessages {
                    channel: ch.clone(),
                    conversation_id: conv.clone(),
                    limit: p.limit,
                })
            } else {
                Ok(IpcCommand::ReadMessages {
                    channel: p.channel,
                    conversation_id: p.conversation_id,
                    since_seq: p.since_seq,
                    limit: p.limit,
                })
            }
        }
        "pending_list" => {
            #[derive(Deserialize)]
            struct P {
                #[serde(default = "default_true")]
                pending_only: bool,
            }
            fn default_true() -> bool {
                true
            }
            let pending_only = if params.is_null() {
                true
            } else {
                serde_json::from_value::<P>(params)
                    .map_err(|e| ("invalid_params", format!("pending_list params: {e}")))?
                    .pending_only
            };
            Ok(IpcCommand::ListApprovals { pending_only })
        }
        "approval_decide" => {
            #[derive(Deserialize)]
            struct P {
                approval_id: String,
                decision: String,
                #[serde(default)]
                expected_body_sha256: Option<String>,
            }
            let p: P = serde_json::from_value(params)
                .map_err(|e| ("invalid_params", format!("approval_decide params: {e}")))?;
            match p.decision.trim().to_ascii_lowercase().as_str() {
                "approve" | "approved" => Ok(IpcCommand::ApproveSend {
                    approval_id: p.approval_id,
                    expected_body_sha256: p.expected_body_sha256,
                }),
                "reject" | "rejected" => Ok(IpcCommand::RejectSend {
                    approval_id: p.approval_id,
                }),
                other => Err((
                    "invalid_params",
                    format!("unsupported decision `{other}`; expected `approve` or `reject`"),
                )),
            }
        }
        "responder_get" => {
            #[derive(Deserialize, Default)]
            struct P {
                #[serde(default)]
                channel: Option<String>,
                #[serde(default)]
                conversation_id: Option<String>,
                #[serde(default)]
                contact_id: Option<String>,
                #[serde(default)]
                group_id: Option<String>,
            }
            let p: P = if params.is_null() {
                P::default()
            } else {
                serde_json::from_value(params)
                    .map_err(|e| ("invalid_params", format!("responder_get params: {e}")))?
            };
            Ok(IpcCommand::ResponderGet {
                channel: p.channel,
                conversation_id: p.conversation_id,
                contact_id: p.contact_id,
                group_id: p.group_id,
            })
        }
        "responder_set" => {
            #[derive(Deserialize)]
            struct P {
                #[serde(default)]
                scope: Option<String>,
                #[serde(default)]
                channel: Option<String>,
                #[serde(default, alias = "target")]
                target_id: Option<String>,
                #[serde(default)]
                harness: String,
                #[serde(default)]
                model: String,
                #[serde(default)]
                policy: ResponderPolicy,
                #[serde(default)]
                max_auto_turns_per_min: Option<u32>,
                #[serde(default)]
                clear: bool,
            }
            let p: P = serde_json::from_value(params)
                .map_err(|e| ("invalid_params", format!("responder_set params: {e}")))?;
            let scope_str = p
                .scope
                .as_deref()
                .map(str::trim)
                .unwrap_or("global")
                .to_ascii_lowercase();
            match scope_str.as_str() {
                "" | "global" => Ok(IpcCommand::ResponderSetGlobal {
                    harness: p.harness,
                    model: p.model,
                    policy: p.policy,
                    max_auto_turns_per_min: p.max_auto_turns_per_min,
                }),
                "conversation" | "contact" | "group" => {
                    let scope = match scope_str.as_str() {
                        "conversation" => ResponderScope::Conversation,
                        "contact" => ResponderScope::Contact,
                        _ => ResponderScope::Group,
                    };
                    let channel = p.channel.ok_or((
                        "invalid_params",
                        "responder_set target scope requires `channel`".to_string(),
                    ))?;
                    let target_id = p.target_id.ok_or((
                        "invalid_params",
                        "responder_set target scope requires `target_id`".to_string(),
                    ))?;
                    if p.clear {
                        Ok(IpcCommand::ResponderClearTarget {
                            scope,
                            channel,
                            target_id,
                        })
                    } else {
                        Ok(IpcCommand::ResponderSetTarget {
                            scope,
                            channel,
                            target_id,
                            harness: p.harness,
                            model: p.model,
                            policy: p.policy,
                            max_auto_turns_per_min: p.max_auto_turns_per_min,
                        })
                    }
                }
                other => Err((
                    "invalid_params",
                    format!(
                        "unsupported responder scope `{other}`; expected global, conversation, contact, or group"
                    ),
                )),
            }
        }
        "send_stage" => {
            #[derive(Deserialize)]
            struct P {
                channel: String,
                target: String,
                text: String,
                #[serde(default)]
                reply_to: Option<String>,
                #[serde(default)]
                session_id: Option<String>,
                #[serde(default)]
                ttl_ms: Option<u64>,
                #[serde(default)]
                contact_id: Option<String>,
                #[serde(default)]
                group_id: Option<String>,
            }
            let p: P = serde_json::from_value(params)
                .map_err(|e| ("invalid_params", format!("send_stage params: {e}")))?;
            Ok(IpcCommand::PrepareSend {
                channel: p.channel,
                target: p.target,
                text: p.text,
                reply_to: p.reply_to,
                session_id: p.session_id,
                ttl_ms: p.ttl_ms,
                contact_id: p.contact_id,
                group_id: p.group_id,
            })
        }
        other => Err((
            "unknown_method",
            format!("unsupported mobile RPC method `{other}`"),
        )),
    }
}
