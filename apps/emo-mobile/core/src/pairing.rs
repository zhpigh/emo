//! Pairing URI / QR payload parser (`emo-pair://v1?...`) and non-secret pairing metadata.
//!
//! Security boundary:
//! - `PairingPayload` contains the short-lived `pairing_code` used only in RAM during the
//!   X25519 + HKDF-SHA256 handshake and zeroized on drop.
//! - `PersistedDeviceMetadata` contains ONLY non-secret endpoint and key-identifier fields
//!   and is the sole structure permitted to be persisted to mobile keychain/preferences.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Canonical URI scheme and version prefix for emo desktop-to-mobile QR pairing.
pub const PAIRING_URI_PREFIX: &str = "emo-pair://v1?";

/// Allowed length bounds for short-lived pairing codes.
pub const MIN_PAIRING_CODE_LEN: usize = 6;
pub const MAX_PAIRING_CODE_LEN: usize = 64;

/// Maximum URI length accepted from QR scanners or clipboard paste.
pub const MAX_PAIRING_URI_LEN: usize = 2048;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PairingError {
    #[error("pairing URI exceeds maximum length ({MAX_PAIRING_URI_LEN} bytes)")]
    UriTooLong,
    #[error("invalid pairing URI prefix; expected `{PAIRING_URI_PREFIX}...`")]
    InvalidSchemeOrVersion,
    #[error("duplicate query parameter `{0}`")]
    DuplicateParam(String),
    #[error("malformed query parameter")]
    MalformedQuery,
    #[error("invalid percent-encoding in query parameter")]
    InvalidPercentEncoding,
    #[error("missing required pairing parameter `{0}`")]
    MissingParam(&'static str),
    #[error("invalid endpoint `{0}`: {1}")]
    InvalidEndpoint(String, &'static str),
    #[error("invalid desktop public key: {0}")]
    InvalidPublicKey(&'static str),
    #[error("invalid pairing code: {0}")]
    InvalidPairingCode(&'static str),
    #[error("invalid expiry timestamp")]
    InvalidExpiry,
    #[error("pairing URI expired at {expires_at_ms} (now: {now_ms})")]
    Expired { expires_at_ms: u64, now_ms: u64 },
    #[error("public key fingerprint mismatch: expected `{expected}`, got `{actual}`")]
    FingerprintMismatch { expected: String, actual: String },
}

/// Parsed in-memory pairing payload extracted from an `emo-pair://v1?...` QR code or URI.
///
/// The short-lived `pairing_code` is automatically zeroized when this struct is dropped.
#[derive(Debug, Clone, Zeroize, ZeroizeOnDrop)]
pub struct PairingPayload {
    pub version: u8,
    pub endpoint: String,
    pub relay: Option<String>,
    #[zeroize(skip)]
    pub desktop_public_key: [u8; 32],
    pub desktop_public_key_b64: String,
    pub key_fingerprint: String,
    pub pairing_code: String,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub expires_at_ms: Option<u64>,
}

/// Public, non-secret summary returned across the JSON-RPC bridge for UI confirmation.
/// Note: `pairing_code` is intentionally omitted from display summaries once parsed,
/// only `pairing_code_len` is exposed so callers never accidentally log the code.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingPreview {
    pub version: u8,
    pub endpoint: String,
    pub relay: Option<String>,
    pub desktop_public_key_b64: String,
    pub key_fingerprint: String,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub expires_at_ms: Option<u64>,
    pub pairing_code_len: usize,
}

/// Strictly non-secret pairing metadata that is safe to persist in mobile preferences/keychain.
///
/// Hard invariant: NEVER contains private keys, shared secrets, pairing codes, or message bodies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedDeviceMetadata {
    pub schema_version: u8,
    pub device_key_id: String,
    pub desktop_endpoint: String,
    pub relay_endpoint: Option<String>,
    pub desktop_public_key_b64: String,
    pub desktop_key_fingerprint: String,
    pub desktop_device_id: Option<String>,
    pub paired_at_ms: u64,
}

impl PairingPayload {
    /// Convert into a non-secret UI confirmation preview (without exposing the raw pairing code).
    pub fn to_preview(&self) -> PairingPreview {
        PairingPreview {
            version: self.version,
            endpoint: self.endpoint.clone(),
            relay: self.relay.clone(),
            desktop_public_key_b64: self.desktop_public_key_b64.clone(),
            key_fingerprint: self.key_fingerprint.clone(),
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            expires_at_ms: self.expires_at_ms,
            pairing_code_len: self.pairing_code.len(),
        }
    }

    /// Build strictly non-secret metadata record safe for disk/preferences storage.
    pub fn to_persisted_metadata(
        &self,
        device_key_id: impl Into<String>,
        paired_at_ms: u64,
    ) -> PersistedDeviceMetadata {
        PersistedDeviceMetadata {
            schema_version: 1,
            device_key_id: device_key_id.into(),
            desktop_endpoint: self.endpoint.clone(),
            relay_endpoint: self.relay.clone(),
            desktop_public_key_b64: self.desktop_public_key_b64.clone(),
            desktop_key_fingerprint: self.key_fingerprint.clone(),
            desktop_device_id: self.device_id.clone(),
            paired_at_ms,
        }
    }
}

/// Compute a stable, human-verifiable SHA-256 fingerprint prefix (16 hex chars, grouped)
/// for a 32-byte X25519 public key.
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

/// Decode a 32-byte X25519 key from URL-safe base64 (no-pad or padded), standard base64, or 64-char hex.
/// Rejects all-zero keys.
pub fn decode_public_key(raw: &str) -> Result<[u8; 32], PairingError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PairingError::InvalidPublicKey("empty key"));
    }

    let bytes = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex::decode(trimmed).map_err(|_| PairingError::InvalidPublicKey("invalid hex"))?
    } else {
        URL_SAFE_NO_PAD
            .decode(trimmed)
            .or_else(|_| URL_SAFE.decode(trimmed))
            .or_else(|_| STANDARD.decode(trimmed))
            .map_err(|_| PairingError::InvalidPublicKey("invalid base64 or hex encoding"))?
    };

    if bytes.len() != 32 {
        return Err(PairingError::InvalidPublicKey("expected exactly 32 bytes"));
    }

    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    if key.iter().all(|&b| b == 0) {
        return Err(PairingError::InvalidPublicKey(
            "all-zero public key is rejected",
        ));
    }
    Ok(key)
}

/// Encode a 32-byte key as canonical URL-safe unpadded base64.
pub fn encode_key_b64(key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(key)
}

/// Parse and validate an `emo-pair://v1?...` URI.
///
/// Supported query parameters:
/// - `endpoint` or `host` (required): Desktop LAN or TLS endpoint (`wss://`, `https://`, `ws://`, `http://`)
/// - `relay` (optional): Optional encrypted relay endpoint (`wss://` or `https://`)
/// - `pk` (required): Desktop X25519 public key (base64url, base64, or 64-char hex)
/// - `code` (required): Short-lived pairing code (6..=64 ASCII `[A-Za-z0-9_-]`)
/// - `device_id` (optional): Non-secret desktop host identifier
/// - `name` (optional): Human-readable desktop host label
/// - `exp` (optional): Unix expiry timestamp in milliseconds (or seconds if `< 10_000_000_000`)
/// - `fp` (optional): Expected public key fingerprint (verified against `pk`)
pub fn parse_pairing_uri(uri: &str, now_ms: Option<u64>) -> Result<PairingPayload, PairingError> {
    let trimmed = uri.trim();
    if trimmed.len() > MAX_PAIRING_URI_LEN {
        return Err(PairingError::UriTooLong);
    }
    let query = trimmed
        .strip_prefix(PAIRING_URI_PREFIX)
        .ok_or(PairingError::InvalidSchemeOrVersion)?;
    if query.is_empty() {
        return Err(PairingError::MalformedQuery);
    }

    let mut params = BTreeMap::<String, String>::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').ok_or(PairingError::MalformedQuery)?;
        let key = percent_decode(raw_k)?;
        let val = percent_decode(raw_v)?;
        if key.is_empty() || key.bytes().any(|b| b.is_ascii_control()) {
            return Err(PairingError::MalformedQuery);
        }
        if val.bytes().any(|b| b.is_ascii_control()) {
            return Err(PairingError::MalformedQuery);
        }
        if params.insert(key.clone(), val).is_some() {
            return Err(PairingError::DuplicateParam(key));
        }
    }

    let endpoint = params
        .get("endpoint")
        .or_else(|| params.get("host"))
        .cloned()
        .ok_or(PairingError::MissingParam("endpoint"))?;
    validate_endpoint(&endpoint, false)?;

    let relay = match params.get("relay") {
        Some(r) if !r.trim().is_empty() => {
            validate_endpoint(r, true)?;
            Some(r.trim().to_string())
        }
        _ => None,
    };

    let pk_raw = params.get("pk").ok_or(PairingError::MissingParam("pk"))?;
    let desktop_public_key = decode_public_key(pk_raw)?;
    let desktop_public_key_b64 = encode_key_b64(&desktop_public_key);
    let key_fingerprint = compute_key_fingerprint(&desktop_public_key);

    if let Some(expected_fp) = params.get("fp") {
        let normalized_expected = expected_fp.trim().to_ascii_lowercase().replace('-', "");
        let normalized_actual = key_fingerprint.replace('-', "");
        if normalized_expected.is_empty() || !normalized_actual.starts_with(&normalized_expected) {
            return Err(PairingError::FingerprintMismatch {
                expected: expected_fp.clone(),
                actual: key_fingerprint,
            });
        }
    }

    let pairing_code = params
        .get("code")
        .ok_or(PairingError::MissingParam("code"))?
        .trim()
        .to_string();
    validate_pairing_code(&pairing_code)?;

    let expires_at_ms = match params.get("exp") {
        Some(raw) => {
            let parsed = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| PairingError::InvalidExpiry)?;
            // Accept either epoch seconds or epoch milliseconds.
            let ms = if parsed < 10_000_000_000 {
                parsed.saturating_mul(1_000)
            } else {
                parsed
            };
            if let Some(now) = now_ms
                && now > ms
            {
                return Err(PairingError::Expired {
                    expires_at_ms: ms,
                    now_ms: now,
                });
            }
            Some(ms)
        }
        None => None,
    };

    let device_id = params
        .get("device_id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 128);
    let device_name = params
        .get("name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 128);

    Ok(PairingPayload {
        version: 1,
        endpoint: endpoint.trim().to_string(),
        relay,
        desktop_public_key,
        desktop_public_key_b64,
        key_fingerprint,
        pairing_code,
        device_id,
        device_name,
        expires_at_ms,
    })
}

/// Build a canonical `emo-pair://v1?...` URI from validated components.
pub fn format_pairing_uri(
    endpoint: &str,
    desktop_public_key: &[u8; 32],
    pairing_code: &str,
    relay: Option<&str>,
    device_id: Option<&str>,
    expires_at_ms: Option<u64>,
) -> Result<String, PairingError> {
    validate_endpoint(endpoint, false)?;
    if let Some(r) = relay {
        validate_endpoint(r, true)?;
    }
    validate_pairing_code(pairing_code)?;
    if desktop_public_key.iter().all(|&b| b == 0) {
        return Err(PairingError::InvalidPublicKey(
            "all-zero public key is rejected",
        ));
    }

    let mut out = String::from(PAIRING_URI_PREFIX);
    out.push_str("endpoint=");
    out.push_str(&percent_encode(endpoint.trim()));
    out.push_str("&pk=");
    out.push_str(&encode_key_b64(desktop_public_key));
    out.push_str("&code=");
    out.push_str(&percent_encode(pairing_code.trim()));
    if let Some(r) = relay {
        out.push_str("&relay=");
        out.push_str(&percent_encode(r.trim()));
    }
    if let Some(id) = device_id {
        out.push_str("&device_id=");
        out.push_str(&percent_encode(id.trim()));
    }
    if let Some(exp) = expires_at_ms {
        out.push_str("&exp=");
        out.push_str(&exp.to_string());
    }
    Ok(out)
}

fn validate_endpoint(endpoint: &str, require_tls: bool) -> Result<(), PairingError> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err(PairingError::InvalidEndpoint(
            endpoint.to_string(),
            "endpoint must not be empty",
        ));
    }
    if trimmed.len() > 512 {
        return Err(PairingError::InvalidEndpoint(
            endpoint.to_string(),
            "endpoint too long",
        ));
    }
    if trimmed.bytes().any(|b| b.is_ascii_whitespace() || b < 0x21) {
        return Err(PairingError::InvalidEndpoint(
            endpoint.to_string(),
            "endpoint contains invalid characters",
        ));
    }

    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| PairingError::InvalidEndpoint(endpoint.to_string(), "missing URI scheme"))?;

    let allowed = if require_tls {
        matches!(scheme, "https" | "wss")
    } else {
        matches!(scheme, "https" | "wss" | "http" | "ws" | "tcp")
    };
    if !allowed {
        return Err(PairingError::InvalidEndpoint(
            endpoint.to_string(),
            if require_tls {
                "relay endpoint must use https:// or wss://"
            } else {
                "unsupported scheme (allowed: wss, https, ws, http, tcp)"
            },
        ));
    }

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(PairingError::InvalidEndpoint(
            endpoint.to_string(),
            "missing host or disallowed userinfo",
        ));
    }
    Ok(())
}

fn validate_pairing_code(code: &str) -> Result<(), PairingError> {
    if code.len() < MIN_PAIRING_CODE_LEN || code.len() > MAX_PAIRING_CODE_LEN {
        return Err(PairingError::InvalidPairingCode(
            "code length must be between 6 and 64 characters",
        ));
    }
    if !code
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(PairingError::InvalidPairingCode(
            "code must contain only ASCII alphanumeric, '-' or '_'",
        ));
    }
    Ok(())
}

fn percent_decode(input: &str) -> Result<String, PairingError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(PairingError::InvalidPercentEncoding);
                }
                let hi = hex_nibble(bytes[i + 1]).ok_or(PairingError::InvalidPercentEncoding)?;
                let lo = hex_nibble(bytes[i + 2]).ok_or(PairingError::InvalidPercentEncoding)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| PairingError::InvalidPercentEncoding)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            let hex_chars = b"0123456789ABCDEF";
            out.push(hex_chars[(b >> 4) as usize] as char);
            out.push(hex_chars[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_hex_public_key_and_epoch_seconds_expiry() {
        let pk = [0x42u8; 32];
        let pk_hex = hex::encode(pk);
        let uri = format!(
            "emo-pair://v1?host=https%3A%2F%2F192.168.1.5%3A8443&pk={pk_hex}&code=PAIR-001&exp=2000000000"
        );
        let parsed = parse_pairing_uri(&uri, Some(1_900_000_000_000)).unwrap();
        assert_eq!(parsed.desktop_public_key, pk);
        assert_eq!(parsed.expires_at_ms, Some(2_000_000_000_000));
        assert_eq!(parsed.endpoint, "https://192.168.1.5:8443");
    }

    #[test]
    fn rejects_short_or_illegal_pairing_codes() {
        let pk_b64 = encode_key_b64(&[0x11u8; 32]);
        assert!(matches!(
            parse_pairing_uri(
                &format!("emo-pair://v1?endpoint=wss://h:1&pk={pk_b64}&code=123"),
                None
            ),
            Err(PairingError::InvalidPairingCode(_))
        ));
        assert!(matches!(
            parse_pairing_uri(
                &format!("emo-pair://v1?endpoint=wss://h:1&pk={pk_b64}&code=BAD%20CODE"),
                None
            ),
            Err(PairingError::InvalidPairingCode(_))
        ));
    }
}
