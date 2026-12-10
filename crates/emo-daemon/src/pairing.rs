//! Ephemeral in-memory mobile E2EE pairing manager (`emo pair` / `pair.create`).
//!
//! Security boundary:
//! - Desktop X25519 pairing private keys (`StaticSecret`) and short-lived one-time
//!   pairing codes (`Zeroizing<String>`) live strictly in daemon RAM and are zeroized
//!   on drop, expiry, or eviction.
//! - Zero private keys, pairing codes, or message bodies are ever persisted to `facts.db`
//!   or written to logs.
//! - Emits canonical `emo-pair://v1?...` URIs matching `apps/emo-mobile/core/src/pairing.rs`.

use std::collections::VecDeque;

use emo_core::generate_hex_token;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::DaemonError;
use crate::qr::render_qr;

/// Canonical URI scheme and version prefix matching `apps/emo-mobile/core/src/pairing.rs`.
pub const PAIRING_URI_PREFIX: &str = "emo-pair://v1?";
/// Default one-time pairing code TTL: 5 minutes.
pub const DEFAULT_PAIRING_TTL_MS: u64 = 5 * 60 * 1000;
/// Minimum permitted pairing TTL: 30 seconds.
pub const MIN_PAIRING_TTL_MS: u64 = 30 * 1000;
/// Maximum permitted pairing TTL: 15 minutes.
pub const MAX_PAIRING_TTL_MS: u64 = 15 * 60 * 1000;
/// Maximum concurrent in-memory ephemeral pairing sessions kept by daemon.
pub const MAX_ACTIVE_PAIRINGS: usize = 16;
/// Default loopback-scoped desktop endpoint when none is provided.
pub const DEFAULT_PAIRING_ENDPOINT: &str = "wss://127.0.0.1:8787";

struct ActivePairingSession {
    #[allow(dead_code)]
    pairing_id: String,
    /// Ephemeral desktop X25519 private key (zeroized on drop via `x25519-dalek` `zeroize` feature).
    #[allow(dead_code)]
    desktop_secret: StaticSecret,
    #[allow(dead_code)]
    desktop_public_key: [u8; 32],
    /// Short-lived one-time pairing code (zeroized on drop).
    #[allow(dead_code)]
    pairing_code: Zeroizing<String>,
    expires_at_ms: u64,
}

/// Response returned by daemon `pair.create` / `pair_create` IPC command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSessionOffer {
    pub pairing_id: String,
    pub uri: String,
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    pub desktop_public_key_b64: String,
    pub key_fingerprint: String,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub ttl_ms: u64,
    pub in_memory_only: bool,
    pub qr_terminal: String,
    pub qr_viewbox_size: i32,
}

/// Strictly in-memory manager for ephemeral desktop-to-mobile E2EE pairing sessions.
pub struct PairingManager {
    device_id: String,
    sessions: VecDeque<ActivePairingSession>,
}

impl PairingManager {
    pub fn new(device_seed: &str) -> Self {
        let digest = Sha256::digest(device_seed.as_bytes());
        let suffix = hex::encode(&digest[..6]);
        Self {
            device_id: format!("emo-desktop-{suffix}"),
            sessions: VecDeque::new(),
        }
    }

    pub fn active_count(&self, now_ms: u64) -> usize {
        self.sessions
            .iter()
            .filter(|s| s.expires_at_ms > now_ms)
            .count()
    }

    pub fn prune_expired(&mut self, now_ms: u64) {
        self.sessions.retain(|s| s.expires_at_ms > now_ms);
    }

    pub fn create_offer(
        &mut self,
        endpoint: Option<&str>,
        relay: Option<&str>,
        device_name: Option<&str>,
        ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<PairingSessionOffer, DaemonError> {
        self.prune_expired(now_ms);

        let endpoint_str = endpoint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_PAIRING_ENDPOINT);
        validate_endpoint(endpoint_str, false)?;

        let relay_str = match relay.map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => {
                validate_endpoint(r, true)?;
                Some(r.to_string())
            }
            None => None,
        };

        let clean_name = match device_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => {
                if name.len() > 128 || name.bytes().any(|b| b.is_ascii_control()) {
                    return Err(DaemonError::InvalidInput(
                        "device_name must be <= 128 bytes with no control characters".into(),
                    ));
                }
                Some(name.to_string())
            }
            None => None,
        };

        let ttl = ttl_ms.unwrap_or(DEFAULT_PAIRING_TTL_MS);
        if !(MIN_PAIRING_TTL_MS..=MAX_PAIRING_TTL_MS).contains(&ttl) {
            return Err(DaemonError::InvalidInput(format!(
                "ttl_ms must be between {MIN_PAIRING_TTL_MS} and {MAX_PAIRING_TTL_MS}"
            )));
        }

        // Generate ephemeral X25519 keypair strictly in RAM.
        let mut secret_bytes = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut *secret_bytes);
        let desktop_secret = StaticSecret::from(*secret_bytes);
        let desktop_public_key = *PublicKey::from(&desktop_secret).as_bytes();
        if desktop_public_key.iter().all(|&b| b == 0) {
            return Err(DaemonError::InvalidInput(
                "generated all-zero X25519 public key".into(),
            ));
        }

        let desktop_public_key_b64 = encode_base64url_nopad(&desktop_public_key);
        let key_fingerprint = compute_key_fingerprint(&desktop_public_key);

        // 128-bit CSPRNG one-time pairing code (32 lowercase hex chars, valid `[A-Za-z0-9_-]`).
        let mut code_bytes = Zeroizing::new([0u8; 16]);
        rand::rng().fill_bytes(&mut *code_bytes);
        let pairing_code = Zeroizing::new(hex::encode(*code_bytes));

        let pairing_id = format!("pair_{}", generate_hex_token(8));
        let expires_at_ms = now_ms.saturating_add(ttl);

        let uri = format_pairing_uri(
            endpoint_str,
            &desktop_public_key_b64,
            &pairing_code,
            &key_fingerprint,
            relay_str.as_deref(),
            &self.device_id,
            clean_name.as_deref(),
            expires_at_ms,
        );

        let qr = render_qr(&uri)?;

        while self.sessions.len() >= MAX_ACTIVE_PAIRINGS {
            self.sessions.pop_front();
        }
        self.sessions.push_back(ActivePairingSession {
            pairing_id: pairing_id.clone(),
            desktop_secret,
            desktop_public_key,
            pairing_code,
            expires_at_ms,
        });

        Ok(PairingSessionOffer {
            pairing_id,
            uri,
            endpoint: endpoint_str.to_string(),
            relay: relay_str,
            desktop_public_key_b64,
            key_fingerprint,
            device_id: self.device_id.clone(),
            device_name: clean_name,
            created_at_ms: now_ms,
            expires_at_ms,
            ttl_ms: ttl,
            in_memory_only: true,
            qr_terminal: qr.terminal,
            qr_viewbox_size: qr.viewbox_size,
        })
    }
}

/// Compute human-verifiable SHA-256 fingerprint prefix (16 hex chars, grouped `xxxx-xxxx-xxxx-xxxx`)
/// matching `apps/emo-mobile/core/src/pairing.rs::compute_key_fingerprint`.
pub fn compute_key_fingerprint(public_key: &[u8; 32]) -> String {
    let digest = Sha256::digest(public_key);
    let hex_str = hex::encode(&digest[..8]);
    format!(
        "{}-{}-{}-{}",
        &hex_str[0..4],
        &hex_str[4..8],
        &hex_str[8..12],
        &hex_str[12..16]
    )
}

/// Encode bytes as canonical URL-safe unpadded base64 (`A-Z`, `a-z`, `0-9`, `-`, `_`).
pub fn encode_base64url_nopad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };

        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn format_pairing_uri(
    endpoint: &str,
    desktop_public_key_b64: &str,
    pairing_code: &str,
    key_fingerprint: &str,
    relay: Option<&str>,
    device_id: &str,
    device_name: Option<&str>,
    expires_at_ms: u64,
) -> String {
    let mut out = String::from(PAIRING_URI_PREFIX);
    out.push_str("endpoint=");
    out.push_str(&percent_encode(endpoint));
    out.push_str("&pk=");
    out.push_str(desktop_public_key_b64);
    out.push_str("&code=");
    out.push_str(&percent_encode(pairing_code));
    out.push_str("&fp=");
    out.push_str(key_fingerprint);
    if let Some(r) = relay {
        out.push_str("&relay=");
        out.push_str(&percent_encode(r));
    }
    out.push_str("&device_id=");
    out.push_str(&percent_encode(device_id));
    if let Some(name) = device_name {
        out.push_str("&name=");
        out.push_str(&percent_encode(name));
    }
    out.push_str("&exp=");
    out.push_str(&expires_at_ms.to_string());
    out
}

fn validate_endpoint(endpoint: &str, require_tls: bool) -> Result<(), DaemonError> {
    if endpoint.is_empty() || endpoint.len() > 512 {
        return Err(DaemonError::InvalidInput(
            "endpoint must be 1..=512 bytes".into(),
        ));
    }
    if endpoint
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b < 0x21)
    {
        return Err(DaemonError::InvalidInput(
            "endpoint contains invalid characters".into(),
        ));
    }
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| DaemonError::InvalidInput("endpoint missing URI scheme".into()))?;
    let allowed = if require_tls {
        matches!(scheme, "https" | "wss")
    } else {
        matches!(scheme, "https" | "wss" | "http" | "ws")
    };
    if !allowed {
        return Err(DaemonError::InvalidInput(if require_tls {
            "relay endpoint must use https:// or wss://".into()
        } else {
            "endpoint scheme must be wss, https, ws, or http".into()
        }));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(DaemonError::InvalidInput(
            "endpoint missing host or contains disallowed userinfo".into(),
        ));
    }
    Ok(())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_nopad_matches_rfc4648_vectors() {
        assert_eq!(encode_base64url_nopad(b""), "");
        assert_eq!(encode_base64url_nopad(b"f"), "Zg");
        assert_eq!(encode_base64url_nopad(b"fo"), "Zm8");
        assert_eq!(encode_base64url_nopad(b"foo"), "Zm9v");
        assert_eq!(encode_base64url_nopad(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(encode_base64url_nopad(&[0x42; 32]).len(), 43);
    }

    #[test]
    fn pairing_offer_is_ephemeral_and_matches_mobile_uri_contract() {
        let mut mgr = PairingManager::new("/tmp/test-emo-home");
        let now = 1_800_000_000_000u64;
        let offer = mgr
            .create_offer(
                Some("wss://192.168.1.42:8787/ws"),
                Some("wss://relay.example.com/pair"),
                Some("MacBook Pro"),
                None,
                now,
            )
            .unwrap();

        assert!(offer.uri.starts_with(PAIRING_URI_PREFIX));
        assert!(offer.in_memory_only);
        assert_eq!(offer.ttl_ms, DEFAULT_PAIRING_TTL_MS);
        assert_eq!(offer.expires_at_ms, now + DEFAULT_PAIRING_TTL_MS);
        assert_eq!(offer.desktop_public_key_b64.len(), 43);
        assert_eq!(offer.key_fingerprint.len(), 19);
        assert!(offer.qr_terminal.contains('█'));
        assert!(offer.qr_viewbox_size >= 25);
        assert_eq!(mgr.active_count(now), 1);

        // Expired offers are automatically pruned.
        mgr.prune_expired(now + DEFAULT_PAIRING_TTL_MS + 1);
        assert_eq!(mgr.active_count(now + DEFAULT_PAIRING_TTL_MS + 1), 0);
    }

    #[test]
    fn rejects_non_tls_relay_and_invalid_ttl() {
        let mut mgr = PairingManager::new("/tmp/test-emo-home");
        assert!(
            mgr.create_offer(None, Some("ws://insecure.local"), None, None, 1000)
                .is_err()
        );
        assert!(
            mgr.create_offer(None, None, None, Some(1000), 1000)
                .is_err()
        );
    }
}
