//! Unified JSON-RPC bridge dispatcher shared identically by:
//! - iOS & Android (Tauri v2 Mobile `invoke`)
//! - HarmonyOS NEXT (`ArkWeb` `javaScriptProxy` -> C++ NAPI -> `emo_mobile_dispatch_json`)

use crate::crypto::{EncryptedFrame, EncryptedSession, SessionRole, X25519Keypair};
use crate::pairing::{
    PairingPayload, PersistedDeviceMetadata, compute_key_fingerprint, decode_public_key,
    encode_key_b64, parse_pairing_uri,
};
use crate::state::{
    ApprovalDecision, ClientState, IncomingApprovalInput, IncomingMessageInput, MobileContact,
    RosterEntry, RosterFilter, StateLimits,
};
use crate::transport::{ResilientMobileTransport, TransportConnectionState, TransportError};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

#[derive(Debug, Deserialize)]
struct BridgeRequest {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct BridgeErrorBody {
    code: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct BridgeResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<BridgeErrorBody>,
}

impl BridgeResponse {
    fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            ok: true,
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Option<Value>, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            id,
            result: None,
            error: Some(BridgeErrorBody {
                code,
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct PairParseParams {
    uri: String,
    #[serde(default)]
    now_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct HandshakeInitParams {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    relay: Option<String>,
    #[serde(default)]
    desktop_public_key_b64: Option<String>,
    #[serde(default)]
    pairing_code: Option<String>,
    #[serde(default)]
    device_key_id: Option<String>,
    #[serde(default)]
    now_ms: Option<u64>,
    /// Optional deterministic 32-byte base64url secret for unit tests only.
    #[serde(default)]
    mobile_secret_b64: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EncryptFrameParams {
    #[serde(default)]
    plaintext: Option<String>,
    #[serde(default)]
    payload: Option<Value>,
    #[serde(default)]
    aad: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DecryptFrameParams {
    frame: EncryptedFrame,
    #[serde(default)]
    aad: Option<String>,
    #[serde(default)]
    apply_sync: bool,
}

#[derive(Debug, Deserialize, Default)]
struct StateSnapshotParams {
    #[serde(default)]
    conversation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApprovalDecideParams {
    approval_id: String,
    decision: ApprovalDecision,
    #[serde(default)]
    expected_body_sha256: Option<String>,
    #[serde(default)]
    decided_at_ms: Option<u64>,
    #[serde(default)]
    emit_encrypted_frame: bool,
}

#[derive(Debug, Deserialize, Default)]
struct ClearMemoryParams {
    #[serde(default)]
    keep_pairing_metadata: bool,
}

#[derive(Debug, Deserialize, Default)]
struct SyncBatchParams {
    #[serde(default)]
    roster: Vec<RosterEntry>,
    #[serde(default)]
    contacts: Vec<MobileContact>,
    #[serde(default)]
    messages: Vec<IncomingMessageInput>,
    #[serde(default)]
    approvals: Vec<IncomingApprovalInput>,
}

#[derive(Debug, Deserialize)]
struct TransportConnectParams {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    device_key_id: Option<String>,
    #[serde(default)]
    now_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TransportCallParams {
    method: String,
    #[serde(default)]
    params: Value,
    #[serde(default = "default_true")]
    auto_reconnect: bool,
    #[serde(default)]
    now_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct TransportHeartbeatParams {
    #[serde(default)]
    now_ms: Option<u64>,
    #[serde(default = "default_true")]
    auto_reconnect: bool,
}

#[derive(Debug, Deserialize, Default)]
struct TransportReconnectParams {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    device_key_id: Option<String>,
    #[serde(default)]
    now_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

/// Stateful in-memory mobile engine holding bounded RAM state, active E2EE session,
/// optional live auto-reconnecting desktop E2EE transport, and strictly non-secret pairing metadata.
pub struct MobileEngine {
    state: ClientState,
    session: Option<EncryptedSession>,
    live_transport: ResilientMobileTransport,
    last_parsed_pairing: Option<PairingPayload>,
    metadata: Option<PersistedDeviceMetadata>,
    mobile_public_key_b64: Option<String>,
}

impl Default for MobileEngine {
    fn default() -> Self {
        Self::new(StateLimits::default())
    }
}

impl MobileEngine {
    pub fn new(limits: StateLimits) -> Self {
        Self {
            state: ClientState::new(limits),
            session: None,
            live_transport: ResilientMobileTransport::default(),
            last_parsed_pairing: None,
            metadata: None,
            mobile_public_key_b64: None,
        }
    }

    pub fn state(&self) -> &ClientState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut ClientState {
        &mut self.state
    }

    pub fn metadata(&self) -> Option<&PersistedDeviceMetadata> {
        self.metadata.as_ref()
    }

    pub fn has_active_session(&self) -> bool {
        self.session.is_some() || self.live_transport.is_connected()
    }

    pub fn is_transport_connected(&self) -> bool {
        self.live_transport.is_connected()
    }

    pub fn connection_state(&self) -> TransportConnectionState {
        match self.live_transport.state() {
            TransportConnectionState::Disconnected => {
                if let Some(ref sess) = self.session {
                    TransportConnectionState::Connected {
                        session_id: sess.session_id().to_string(),
                        last_heartbeat_ms: self.metadata.as_ref().map_or(0, |m| m.paired_at_ms),
                        reconnect_count: 0,
                    }
                } else {
                    TransportConnectionState::Disconnected
                }
            }
            other => other.clone(),
        }
    }

    /// Unified single JSON-RPC command dispatcher.
    pub fn handle_bridge_request(&mut self, request_json: &str) -> String {
        let parsed: BridgeRequest = match serde_json::from_str(request_json) {
            Ok(req) => req,
            Err(err) => {
                return serialize_response(&BridgeResponse::err(
                    None,
                    "invalid_json",
                    format!("malformed bridge JSON request: {err}"),
                ));
            }
        };

        let id = parsed.id.clone();
        let response = match parsed.method.as_str() {
            "pair_parse" => self.cmd_pair_parse(id, parsed.params),
            "handshake_init" => self.cmd_handshake_init(id, parsed.params),
            "encrypt_frame" => self.cmd_encrypt_frame(id, parsed.params),
            "decrypt_frame" => self.cmd_decrypt_frame(id, parsed.params),
            "state_snapshot" => self.cmd_state_snapshot(id, parsed.params),
            "roster_filter" => self.cmd_roster_filter(id, parsed.params),
            "approval_decide" => self.cmd_approval_decide(id, parsed.params),
            "clear_memory" => self.cmd_clear_memory(id, parsed.params),
            "sync_apply" => self.cmd_sync_apply(id, parsed.params),
            "export_metadata" => self.cmd_export_metadata(id),
            "transport_connect" => self.cmd_transport_connect(id, parsed.params),
            "transport_call" => self.cmd_transport_call(id, parsed.params),
            "transport_status" => self.cmd_transport_status(id),
            "transport_heartbeat" => self.cmd_transport_heartbeat(id, parsed.params),
            "transport_reconnect" => self.cmd_transport_reconnect(id, parsed.params),
            "transport_disconnect" => self.cmd_transport_disconnect(id),
            other => BridgeResponse::err(
                id,
                "unknown_method",
                format!("unsupported bridge method `{other}`"),
            ),
        };

        serialize_response(&response)
    }

    fn cmd_pair_parse(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: PairParseParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("pair_parse params: {e}"),
                );
            }
        };
        match parse_pairing_uri(&p.uri, p.now_ms) {
            Ok(payload) => {
                let preview = payload.to_preview();
                self.last_parsed_pairing = Some(payload);
                BridgeResponse::ok(id, json!(preview))
            }
            Err(e) => BridgeResponse::err(id, "pairing_invalid", e.to_string()),
        }
    }

    fn cmd_handshake_init(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: HandshakeInitParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("handshake_init params: {e}"),
                );
            }
        };

        let now_ms = p.now_ms.unwrap_or_else(current_unix_ms);

        // Resolve pairing details from explicit URI, explicit fields, or the last parsed URI.
        let pairing = if let Some(ref uri) = p.uri {
            match parse_pairing_uri(uri, Some(now_ms)) {
                Ok(parsed) => parsed,
                Err(e) => return BridgeResponse::err(id, "pairing_invalid", e.to_string()),
            }
        } else if let (Some(pk_b64), Some(code)) = (p.desktop_public_key_b64, p.pairing_code) {
            let desktop_pk = match decode_public_key(&pk_b64) {
                Ok(pk) => pk,
                Err(e) => return BridgeResponse::err(id, "pairing_invalid", e.to_string()),
            };
            let endpoint = p
                .endpoint
                .unwrap_or_else(|| "wss://localhost:7878/pair".to_string());
            let mut constructed = PairingPayload {
                version: 1,
                endpoint,
                relay: p.relay,
                desktop_public_key: desktop_pk,
                desktop_public_key_b64: encode_key_b64(&desktop_pk),
                key_fingerprint: compute_key_fingerprint(&desktop_pk),
                pairing_code: code,
                device_id: None,
                device_name: None,
                expires_at_ms: None,
            };
            if constructed.pairing_code.trim().len() < crate::pairing::MIN_PAIRING_CODE_LEN {
                constructed.pairing_code.zeroize();
                return BridgeResponse::err(
                    id,
                    "pairing_invalid",
                    "pairing_code must be at least 6 characters",
                );
            }
            constructed
        } else if let Some(cached) = self.last_parsed_pairing.take() {
            cached
        } else {
            return BridgeResponse::err(
                id,
                "invalid_params",
                "handshake_init requires `uri`, (`desktop_public_key_b64` + `pairing_code`), or a prior `pair_parse`",
            );
        };

        let keypair = if let Some(mut secret_b64) = p.mobile_secret_b64 {
            let decoded = URL_SAFE_NO_PAD.decode(secret_b64.trim());
            secret_b64.zeroize();
            let mut raw = match decoded {
                Ok(v) if v.len() == 32 => {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&v);
                    arr
                }
                _ => {
                    return BridgeResponse::err(
                        id,
                        "invalid_params",
                        "mobile_secret_b64 must decode to 32 bytes",
                    );
                }
            };
            let kp = X25519Keypair::from_secret_bytes(raw);
            raw.zeroize();
            match kp {
                Ok(k) => k,
                Err(e) => return BridgeResponse::err(id, "crypto_error", e.to_string()),
            }
        } else {
            X25519Keypair::generate()
        };

        let session = match EncryptedSession::derive(
            &keypair,
            pairing.desktop_public_key,
            &pairing.pairing_code,
            SessionRole::Mobile,
        ) {
            Ok(s) => s,
            Err(e) => return BridgeResponse::err(id, "crypto_error", e.to_string()),
        };

        let mobile_pub_b64 = keypair.public_b64();
        let mobile_fp = compute_key_fingerprint(&keypair.public_bytes());
        let device_key_id = p
            .device_key_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("mob_{}", &mobile_fp.replace('-', "")[..12]));

        let metadata = pairing.to_persisted_metadata(device_key_id.clone(), now_ms);
        let session_id = session.session_id().to_string();

        self.session = Some(session);
        self.metadata = Some(metadata.clone());
        self.mobile_public_key_b64 = Some(mobile_pub_b64.clone());
        // Drop pairing payload immediately so the short-lived pairing_code is zeroized.
        self.last_parsed_pairing = None;

        BridgeResponse::ok(
            id,
            json!({
                "session_id": session_id,
                "mobile_public_key_b64": mobile_pub_b64,
                "mobile_key_fingerprint": mobile_fp,
                "desktop_key_fingerprint": metadata.desktop_key_fingerprint,
                "device_key_id": device_key_id,
                "endpoint": metadata.desktop_endpoint,
                "relay": metadata.relay_endpoint,
                "paired_at_ms": metadata.paired_at_ms,
                "e2ee_cipher": "X25519+HKDF-SHA256+ChaCha20-Poly1305"
            }),
        )
    }

    fn cmd_encrypt_frame(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: EncryptFrameParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("encrypt_frame params: {e}"),
                );
            }
        };

        let Some(session) = self.session.as_mut() else {
            return BridgeResponse::err(
                id,
                "not_paired",
                "no active E2EE session; run handshake_init first",
            );
        };

        let mut plaintext = if let Some(text) = p.plaintext {
            text.into_bytes()
        } else if let Some(val) = p.payload {
            match serde_json::to_vec(&val) {
                Ok(b) => b,
                Err(e) => {
                    return BridgeResponse::err(
                        id,
                        "invalid_params",
                        format!("serialize payload: {e}"),
                    );
                }
            }
        } else {
            return BridgeResponse::err(
                id,
                "invalid_params",
                "encrypt_frame requires `plaintext` or `payload`",
            );
        };

        let aad = p.aad.as_deref().unwrap_or("").as_bytes();
        let res = session.encrypt(&plaintext, aad);
        plaintext.zeroize();

        match res {
            Ok(frame) => BridgeResponse::ok(id, json!({ "frame": frame })),
            Err(e) => BridgeResponse::err(id, "crypto_error", e.to_string()),
        }
    }

    fn cmd_decrypt_frame(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: DecryptFrameParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("decrypt_frame params: {e}"),
                );
            }
        };

        let Some(session) = self.session.as_mut() else {
            return BridgeResponse::err(
                id,
                "not_paired",
                "no active E2EE session; run handshake_init first",
            );
        };

        let aad = p.aad.as_deref().unwrap_or("").as_bytes();
        let plaintext = match session.decrypt(&p.frame, aad) {
            Ok(pt) => pt,
            Err(e) => return BridgeResponse::err(id, "crypto_error", e.to_string()),
        };

        let plaintext_str = match String::from_utf8(plaintext.to_vec()) {
            Ok(s) => s,
            Err(_) => {
                return BridgeResponse::ok(
                    id,
                    json!({
                        "plaintext_b64": URL_SAFE_NO_PAD.encode(plaintext.as_slice()),
                        "seq": p.frame.seq,
                        "session_id": p.frame.session_id,
                    }),
                );
            }
        };

        let parsed_json: Option<Value> = serde_json::from_str(&plaintext_str).ok();
        let mut sync_applied = false;
        if p.apply_sync
            && let Some(ref val) = parsed_json
            && let Ok(batch) = serde_json::from_value::<SyncBatchParams>(val.clone())
        {
            self.apply_sync_batch(batch);
            sync_applied = true;
        }

        BridgeResponse::ok(
            id,
            json!({
                "plaintext": plaintext_str,
                "payload": parsed_json,
                "seq": p.frame.seq,
                "session_id": p.frame.session_id,
                "sync_applied": sync_applied,
            }),
        )
    }

    fn cmd_state_snapshot(&self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: StateSnapshotParams = serde_json::from_value(params).unwrap_or_default();
        let snap = self.state.snapshot(p.conversation_id.as_deref());
        let active_session_id = self
            .live_transport
            .session_id()
            .or_else(|| self.session.as_ref().map(EncryptedSession::session_id));
        BridgeResponse::ok(
            id,
            json!({
                "paired": self.has_active_session(),
                "session_id": active_session_id,
                "connection_state": self.connection_state(),
                "mobile_public_key_b64": self.mobile_public_key_b64,
                "metadata": self.metadata,
                "stats": snap.stats,
                "roster": snap.roster,
                "contacts": snap.contacts,
                "messages": snap.messages,
                "approvals": snap.approvals,
            }),
        )
    }

    fn cmd_roster_filter(&self, id: Option<Value>, params: Value) -> BridgeResponse {
        let filter: RosterFilter = match serde_json::from_value(params) {
            Ok(f) => f,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("roster_filter params: {e}"),
                );
            }
        };
        let entries = self.state.filter_roster(&filter);
        BridgeResponse::ok(
            id,
            json!({
                "count": entries.len(),
                "roster": entries,
            }),
        )
    }

    fn cmd_approval_decide(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: ApprovalDecideParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("approval_decide params: {e}"),
                );
            }
        };

        let decided_at = p.decided_at_ms.unwrap_or_else(current_unix_ms);
        let receipt = match self.state.decide_approval(
            &p.approval_id,
            p.decision,
            p.expected_body_sha256.as_deref(),
            decided_at,
        ) {
            Ok(r) => r,
            Err(e) => {
                let code = match e {
                    crate::state::StateError::ApprovalNotFound(_) => "approval_not_found",
                    crate::state::StateError::ApprovalAlreadyDecided(_, _) => "approval_replayed",
                    crate::state::StateError::ApprovalBindingMismatch(_) => {
                        "approval_binding_mismatch"
                    }
                    crate::state::StateError::MissingBindingHash(_) => "missing_binding_hash",
                    crate::state::StateError::MetadataIo(_) => "io_error",
                };
                return BridgeResponse::err(id, code, e.to_string());
            }
        };

        let encrypted_decision_frame = if p.emit_encrypted_frame {
            if let Some(session) = self.session.as_mut() {
                let body = json!({
                    "type": "approval_decision",
                    "receipt": receipt,
                });
                match serde_json::to_vec(&body) {
                    Ok(mut bytes) => {
                        let enc = session.encrypt(&bytes, b"approval_decision").ok();
                        bytes.zeroize();
                        enc
                    }
                    Err(_) => None,
                }
            } else {
                None
            }
        } else {
            None
        };

        BridgeResponse::ok(
            id,
            json!({
                "receipt": receipt,
                "encrypted_decision_frame": encrypted_decision_frame,
            }),
        )
    }

    fn cmd_clear_memory(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: ClearMemoryParams = serde_json::from_value(params).unwrap_or_default();
        self.state.clear_memory();
        // Dropping `EncryptedSession`, `ResilientMobileTransport` credentials, and `PairingPayload`
        // invokes `ZeroizeOnDrop`.
        self.session = None;
        self.live_transport.disconnect();
        self.last_parsed_pairing = None;
        if !p.keep_pairing_metadata {
            self.metadata = None;
            self.mobile_public_key_b64 = None;
        }
        BridgeResponse::ok(
            id,
            json!({
                "cleared": true,
                "kept_pairing_metadata": p.keep_pairing_metadata,
                "disk_body_bytes": 0,
                "disk_avatar_bytes": 0,
                "connection_state": self.connection_state(),
            }),
        )
    }

    fn cmd_sync_apply(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let batch: SyncBatchParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("sync_apply params: {e}"),
                );
            }
        };
        let (r, c, m, a) = self.apply_sync_batch(batch);
        BridgeResponse::ok(
            id,
            json!({
                "applied_roster": r,
                "applied_contacts": c,
                "applied_messages": m,
                "applied_approvals": a,
            }),
        )
    }

    fn cmd_export_metadata(&self, id: Option<Value>) -> BridgeResponse {
        BridgeResponse::ok(
            id,
            json!({
                "metadata": self.metadata,
                "disk_body_bytes": 0,
                "disk_avatar_bytes": 0,
            }),
        )
    }

    fn cmd_transport_connect(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: TransportConnectParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("transport_connect params: {e}"),
                );
            }
        };
        let now_ms = p.now_ms.unwrap_or_else(current_unix_ms);
        let payload = if let Some(ref uri) = p.uri {
            match parse_pairing_uri(uri, Some(now_ms)) {
                Ok(parsed) => parsed,
                Err(e) => return BridgeResponse::err(id, "pairing_invalid", e.to_string()),
            }
        } else if let Some(cached) = self.last_parsed_pairing.take() {
            cached
        } else {
            return BridgeResponse::err(
                id,
                "invalid_params",
                "transport_connect requires `uri` or a prior `pair_parse`",
            );
        };

        match self
            .live_transport
            .connect_payload(&payload, p.device_key_id.as_deref(), now_ms)
        {
            Ok(session_id) => {
                let meta = self
                    .live_transport
                    .metadata()
                    .cloned()
                    .unwrap_or_else(|| payload.to_persisted_metadata("mob-device", now_ms));
                self.metadata = Some(meta.clone());
                self.last_parsed_pairing = None;
                BridgeResponse::ok(
                    id,
                    json!({
                        "connected": true,
                        "session_id": session_id,
                        "connection_state": self.connection_state(),
                        "desktop_key_fingerprint": meta.desktop_key_fingerprint,
                        "device_key_id": meta.device_key_id,
                        "endpoint": meta.desktop_endpoint,
                        "e2ee_cipher": "X25519+HKDF-SHA256+ChaCha20-Poly1305",
                    }),
                )
            }
            Err(err) => {
                let code = transport_error_code(&err);
                BridgeResponse::err(id, code, err.to_string())
            }
        }
    }

    fn cmd_transport_status(&self, id: Option<Value>) -> BridgeResponse {
        BridgeResponse::ok(
            id,
            json!({
                "paired": self.has_active_session(),
                "connected": self.live_transport.is_connected(),
                "session_id": self
                    .live_transport
                    .session_id()
                    .or_else(|| self.session.as_ref().map(EncryptedSession::session_id)),
                "connection_state": self.connection_state(),
                "policy": self.live_transport.policy(),
            }),
        )
    }

    fn cmd_transport_heartbeat(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: TransportHeartbeatParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("transport_heartbeat params: {e}"),
                );
            }
        };
        let now_ms = p.now_ms.unwrap_or_else(current_unix_ms);
        match self.live_transport.heartbeat(now_ms, p.auto_reconnect) {
            Ok(status_val) => BridgeResponse::ok(
                id,
                json!({
                    "alive": true,
                    "status": status_val,
                    "session_id": self.live_transport.session_id(),
                    "connection_state": self.connection_state(),
                }),
            ),
            Err(err) => {
                let code = transport_error_code(&err);
                BridgeResponse::err(id, code, err.to_string())
            }
        }
    }

    fn cmd_transport_reconnect(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: TransportReconnectParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("transport_reconnect params: {e}"),
                );
            }
        };
        let now_ms = p.now_ms.unwrap_or_else(current_unix_ms);
        if let Some(ref uri) = p.uri {
            let payload = match parse_pairing_uri(uri, Some(now_ms)) {
                Ok(parsed) => parsed,
                Err(e) => return BridgeResponse::err(id, "pairing_invalid", e.to_string()),
            };
            self.live_transport
                .update_resume_pairing(&payload, p.device_key_id.as_deref());
        }
        match self.live_transport.reconnect_now(now_ms) {
            Ok(session_id) => {
                if let Some(meta) = self.live_transport.metadata().cloned() {
                    self.metadata = Some(meta);
                }
                BridgeResponse::ok(
                    id,
                    json!({
                        "connected": true,
                        "session_id": session_id,
                        "connection_state": self.connection_state(),
                    }),
                )
            }
            Err(err) => {
                let code = transport_error_code(&err);
                BridgeResponse::err(id, code, err.to_string())
            }
        }
    }

    fn cmd_transport_call(&mut self, id: Option<Value>, params: Value) -> BridgeResponse {
        let p: TransportCallParams = match serde_json::from_value(params) {
            Ok(v) => v,
            Err(e) => {
                return BridgeResponse::err(
                    id,
                    "invalid_params",
                    format!("transport_call params: {e}"),
                );
            }
        };
        let now_ms = p.now_ms.unwrap_or_else(current_unix_ms);
        match self
            .live_transport
            .call_with_reconnect(&p.method, p.params, now_ms, p.auto_reconnect)
        {
            Ok(val) => BridgeResponse::ok(id, val),
            Err(err) => {
                let code = transport_error_code(&err);
                BridgeResponse::err(id, code, err.to_string())
            }
        }
    }

    fn cmd_transport_disconnect(&mut self, id: Option<Value>) -> BridgeResponse {
        let was_connected = self.live_transport.disconnect();
        BridgeResponse::ok(
            id,
            json!({
                "connected": false,
                "disconnected": was_connected,
                "connection_state": self.connection_state(),
            }),
        )
    }

    fn apply_sync_batch(&mut self, batch: SyncBatchParams) -> (usize, usize, usize, usize) {
        let r_len = batch.roster.len();
        let c_len = batch.contacts.len();
        let m_len = batch.messages.len();
        let a_len = batch.approvals.len();

        for entry in batch.roster {
            self.state.upsert_roster(entry);
        }
        for contact in batch.contacts {
            self.state.upsert_contact(contact);
        }
        for msg in batch.messages {
            self.state.push_message(msg);
        }
        for approval in batch.approvals {
            self.state.push_approval(approval);
        }

        (r_len, c_len, m_len, a_len)
    }
}

fn transport_error_code(err: &TransportError) -> &'static str {
    match err {
        TransportError::Pairing(_) => "pairing_invalid",
        TransportError::Crypto(_) => "crypto_error",
        TransportError::InvalidEndpoint(_, _) => "invalid_endpoint",
        TransportError::Io(_) => "io_error",
        TransportError::Json(_) => "invalid_json",
        TransportError::HandshakeRejected { .. } => "handshake_rejected",
        TransportError::RemoteRejected { .. } => "remote_rejected",
        TransportError::Rpc { .. } => "rpc_error",
        TransportError::Protocol(_) => "protocol_error",
        TransportError::NoReconnectCredentials => "no_reconnect_credentials",
    }
}

fn serialize_response(resp: &BridgeResponse) -> String {
    serde_json::to_string(resp).unwrap_or_else(|_| {
        r#"{"ok":false,"error":{"code":"serialization_error","message":"failed to serialize bridge response"}}"#.to_string()
    })
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

static GLOBAL_ENGINE: OnceLock<Mutex<MobileEngine>> = OnceLock::new();

fn global_engine() -> &'static Mutex<MobileEngine> {
    GLOBAL_ENGINE.get_or_init(|| Mutex::new(MobileEngine::default()))
}

/// Dispatch a JSON-RPC request against the process-wide singleton `MobileEngine`.
///
/// Called directly by both Tauri v2 Mobile (`#[tauri::command]`) and the C-ABI FFI
/// (`emo_mobile_dispatch_json`).
pub fn handle_bridge_request(request_json: &str) -> String {
    match global_engine().lock() {
        Ok(mut guard) => guard.handle_bridge_request(request_json),
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.handle_bridge_request(request_json)
        }
    }
}
