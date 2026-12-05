use hmac::{Hmac, Mac};
use subtle::ConstantTimeEq;

use emo_core::now_unix_ms;

use crate::model::WebhookReject;

type HmacSha256 = Hmac<sha2::Sha256>;

/// Verify a raw-body HMAC-SHA256 signature. Platform adapters remain responsible
/// for selecting the official header and canonical signing input.
pub fn verify_hmac_sha256_raw(
    secret: &[u8],
    body: &[u8],
    signature: &[u8],
) -> Result<(), WebhookReject> {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts every key length");
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    if expected.ct_eq(signature).into() {
        Ok(())
    } else {
        Err(WebhookReject::Unauthorized)
    }
}

pub fn verify_hmac_sha256_hex(
    secret: &[u8],
    body: &[u8],
    signature: &[u8],
) -> Result<(), WebhookReject> {
    if signature.len() != 64 || !signature.iter().all(u8::is_ascii_hexdigit) {
        return Err(WebhookReject::Unauthorized);
    }
    let decoded = hex::decode(signature).map_err(|_| WebhookReject::Unauthorized)?;
    verify_hmac_sha256_raw(secret, body, &decoded)
}

/// Accept Unix seconds or milliseconds and enforce a bounded replay window.
/// Event-level deduplication is still required after successful verification.
pub fn verify_timestamp(
    timestamp: i64,
    now_ms: i64,
    max_skew_ms: i64,
) -> Result<(), WebhookReject> {
    let timestamp_ms = if timestamp.unsigned_abs() < 1_000_000_000_000 {
        timestamp.saturating_mul(1_000)
    } else {
        timestamp
    };
    if max_skew_ms < 0 || timestamp_ms.saturating_sub(now_ms).unsigned_abs() > max_skew_ms as u64 {
        return Err(WebhookReject::Unauthorized);
    }
    Ok(())
}

pub fn verify_timestamp_now(timestamp: i64, max_skew_ms: i64) -> Result<(), WebhookReject> {
    verify_timestamp(timestamp, now_unix_ms(), max_skew_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_raw_body_hmac_and_rejects_tampering() {
        let secret = b"synthetic-secret";
        let mut mac = HmacSha256::new_from_slice(secret).unwrap();
        mac.update(b" untouched body ");
        let signature = mac.finalize().into_bytes();
        assert!(verify_hmac_sha256_raw(secret, b" untouched body ", &signature).is_ok());
        assert!(
            verify_hmac_sha256_raw(secret, b"tampered body", &signature)
                == Err(WebhookReject::Unauthorized)
        );
    }

    #[test]
    fn rejects_malformed_hex_signatures() {
        assert!(
            verify_hmac_sha256_hex(b"secret", b"body", b"not-hex")
                == Err(WebhookReject::Unauthorized)
        );
    }

    #[test]
    fn timestamp_accepts_seconds_and_milliseconds_but_not_stale_input() {
        let now = 1_784_599_200_000;
        assert!(verify_timestamp(1_784_599_200, now, 300_000).is_ok());
        assert!(verify_timestamp(now, now, 300_000).is_ok());
        assert!(verify_timestamp(1_784_559_199, now, 300_000).is_err());
        assert!(verify_timestamp(i64::MIN, now, 300_000).is_err());
        assert!(verify_timestamp(i64::MAX, now, 300_000).is_err());
        assert!(verify_timestamp(now, now, -1).is_err());
    }
}
