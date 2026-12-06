//! Operation-bound owner confirmation for the fail-closed LINE send path.
//!
//! The normal IPC capability may prepare or inspect a pending send, but it
//! cannot authorize one. Authorization requires an HMAC proof made with the
//! owner-only `EMO_LINE_SEND_CONFIRMATION_KEY`. The key and all pending message
//! bodies live only in daemon memory; nothing here is persisted or logged.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use emo_core::{EmoError, EmoResult, SecretBytes, hash_bytes};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const LINE_SEND_CONFIRMATION_KEY_ENV: &str = "EMO_LINE_SEND_CONFIRMATION_KEY";
const MIN_CONFIRMATION_KEY_BYTES: usize = 32;
const MAX_PENDING_LINE_SENDS: usize = 64;
const CONFIRMATION_DOMAIN: &[u8] = b"emo.line.push.text.confirmation.v1\0";
const OPERATION_DOMAIN: &[u8] = b"emo.line.push.text.operation.v1\0";

type HmacSha256 = Hmac<Sha256>;

/// Metadata-only preparation response. Agent and non-interactive callers must
/// not receive a second copy of the pending message body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSendPrepared {
    pub operation_id: String,
    pub channel: String,
    pub conversation_id: String,
    pub content_sha256: String,
    pub expires_at_unix_ms: i64,
}

impl From<&LineSendPending> for LineSendPrepared {
    fn from(pending: &LineSendPending) -> Self {
        Self {
            operation_id: pending.operation_id.clone(),
            channel: pending.channel.clone(),
            conversation_id: pending.conversation_id.clone(),
            content_sha256: pending.content_sha256.clone(),
            expires_at_unix_ms: pending.expires_at_unix_ms,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSendPending {
    pub operation_id: String,
    pub channel: String,
    pub conversation_id: String,
    /// Exact outbound bytes, base64 encoded. This view is memory-only and must
    /// never be logged or persisted by callers.
    pub body_base64: String,
    pub content_sha256: String,
    pub operation_digest: String,
    pub expires_at_unix_ms: i64,
}

pub struct PendingLineSend {
    pub view: LineSendPending,
    pub body: SecretBytes,
    deadline: Instant,
}

#[derive(Default)]
pub struct LineSendRegistry {
    pending: std::sync::Mutex<Vec<PendingLineSend>>,
}

impl LineSendRegistry {
    pub fn prepare(
        &self,
        conversation_id: String,
        body: SecretBytes,
        confirmation_key: Option<&SecretBytes>,
        ttl_ms: i64,
        now_unix_ms: i64,
    ) -> EmoResult<LineSendPrepared> {
        self.prepare_at(
            conversation_id,
            body,
            confirmation_key,
            ttl_ms,
            now_unix_ms,
            Instant::now(),
        )
    }

    fn prepare_at(
        &self,
        conversation_id: String,
        body: SecretBytes,
        confirmation_key: Option<&SecretBytes>,
        ttl_ms: i64,
        now_unix_ms: i64,
        now: Instant,
    ) -> EmoResult<LineSendPrepared> {
        let key = confirmation_key.ok_or(EmoError::Unavailable)?.as_bytes();
        validate_confirmation_key(key)?;
        if ttl_ms <= 0 {
            return Err(EmoError::InvalidInput(
                "LINE send confirmation lifetime must be positive".into(),
            ));
        }
        let deadline = now
            .checked_add(Duration::from_millis(ttl_ms as u64))
            .ok_or(EmoError::InvalidInput(
                "LINE send confirmation lifetime is too large".into(),
            ))?;
        let mut pending_sends = self.pending.lock().unwrap();
        pending_sends.retain(|pending| now < pending.deadline);
        if pending_sends.len() >= MAX_PENDING_LINE_SENDS {
            return Err(EmoError::Unavailable);
        }
        // Operation ids are part of the confirmation MAC. Check uniqueness
        // while holding the same lock used for insertion so a collision can
        // never make two pending operations share an authorization identity.
        let operation_id = loop {
            let candidate = random_operation_id()?;
            if !pending_sends
                .iter()
                .any(|pending| pending.view.operation_id == candidate)
            {
                break candidate;
            }
        };
        let content_sha256 = hash_bytes(body.as_bytes());
        let operation_digest = operation_digest(&operation_id, &conversation_id, body.as_bytes());
        let view = LineSendPending {
            operation_id,
            channel: "line".into(),
            conversation_id,
            body_base64: base64::engine::general_purpose::STANDARD.encode(body.as_bytes()),
            content_sha256,
            operation_digest,
            expires_at_unix_ms: now_unix_ms.saturating_add(ttl_ms),
        };
        let prepared = LineSendPrepared::from(&view);
        let pending = PendingLineSend {
            view,
            body,
            deadline,
        };
        pending_sends.push(pending);
        Ok(prepared)
    }

    pub fn get(&self, operation_id: &str) -> EmoResult<LineSendPending> {
        self.get_at(operation_id, Instant::now())
    }

    fn get_at(&self, operation_id: &str, now: Instant) -> EmoResult<LineSendPending> {
        let mut pending_sends = self.pending.lock().unwrap();
        pending_sends.retain(|pending| now < pending.deadline);
        let index = pending_sends
            .iter()
            .position(|pending| pending.view.operation_id == operation_id)
            .ok_or(EmoError::NotFound)?;
        Ok(pending_sends[index].view.clone())
    }

    /// Atomically validate and consume a confirmation before any budget charge
    /// or adapter execution. A failed or replayed confirmation never reaches
    /// the send path. The monotonic deadline is sampled only after acquiring
    /// the consume lock so lock contention cannot extend the approval lifetime.
    pub fn confirm(
        &self,
        operation_id: &str,
        proof: &str,
        confirmation_key: Option<&SecretBytes>,
    ) -> EmoResult<PendingLineSend> {
        self.confirm_impl(operation_id, proof, confirmation_key, None)
    }

    #[cfg(test)]
    fn confirm_at(
        &self,
        operation_id: &str,
        proof: &str,
        confirmation_key: Option<&SecretBytes>,
        now: Instant,
    ) -> EmoResult<PendingLineSend> {
        self.confirm_impl(operation_id, proof, confirmation_key, Some(now))
    }

    fn confirm_impl(
        &self,
        operation_id: &str,
        proof: &str,
        confirmation_key: Option<&SecretBytes>,
        now_for_test: Option<Instant>,
    ) -> EmoResult<PendingLineSend> {
        let key = confirmation_key.ok_or(EmoError::Unavailable)?;
        validate_confirmation_key(key.as_bytes())?;
        let supplied = URL_SAFE_NO_PAD
            .decode(proof)
            .map_err(|_| EmoError::NotPermitted)?;
        if supplied.len() != 32 {
            return Err(EmoError::NotPermitted);
        }
        let mut pending_sends = self.pending.lock().unwrap();
        // Production samples only after taking the consume lock; deterministic
        // tests supply a monotonic instant directly.
        let now = now_for_test.unwrap_or_else(Instant::now);
        let index = pending_sends
            .iter()
            .position(|pending| pending.view.operation_id == operation_id)
            .ok_or(EmoError::NotPermitted)?;
        if pending_sends[index].deadline <= now {
            pending_sends.remove(index);
            return Err(EmoError::NotPermitted);
        }
        let expected = confirmation_mac(
            key.as_bytes(),
            &pending_sends[index].view.operation_id,
            &pending_sends[index].view.operation_digest,
        )?;
        let valid: bool = expected.verify_slice(&supplied).is_ok();
        if !valid {
            return Err(EmoError::NotPermitted);
        }
        Ok(pending_sends.remove(index))
    }
}

pub fn validate_confirmation_key(key: &[u8]) -> EmoResult<()> {
    if key.len() < MIN_CONFIRMATION_KEY_BYTES {
        return Err(EmoError::InvalidInput(
            "LINE send confirmation key must contain at least 32 bytes".into(),
        ));
    }
    Ok(())
}

pub fn confirmation_key_from_env() -> EmoResult<Option<SecretBytes>> {
    match std::env::var(LINE_SEND_CONFIRMATION_KEY_ENV) {
        Ok(value) => {
            let key = SecretBytes::from_text(value);
            validate_confirmation_key(key.as_bytes())?;
            Ok(Some(key))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::InvalidInput(
            "LINE send confirmation key is not valid UTF-8".into(),
        )),
    }
}

/// Create the owner-side proof for an exact pending operation. The proof is
/// bound to both the unguessable operation id and the digest of channel,
/// destination, and full message bytes.
pub fn line_send_confirmation_proof(
    confirmation_key: &[u8],
    operation_id: &str,
    operation_digest: &str,
) -> EmoResult<String> {
    validate_confirmation_key(confirmation_key)?;
    let mac = confirmation_mac(confirmation_key, operation_id, operation_digest)?;
    Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn confirmation_mac(
    key: &[u8],
    operation_id: &str,
    operation_digest: &str,
) -> EmoResult<HmacSha256> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| EmoError::InvalidInput("invalid LINE confirmation key".into()))?;
    Mac::update(&mut mac, CONFIRMATION_DOMAIN);
    update_mac_length_prefixed(&mut mac, operation_id.as_bytes());
    update_mac_length_prefixed(&mut mac, operation_digest.as_bytes());
    Ok(mac)
}

fn operation_digest(operation_id: &str, conversation_id: &str, body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    Digest::update(&mut hasher, OPERATION_DOMAIN);
    update_hash_length_prefixed(&mut hasher, b"line");
    update_hash_length_prefixed(&mut hasher, b"push-text-v1");
    update_hash_length_prefixed(&mut hasher, operation_id.as_bytes());
    update_hash_length_prefixed(&mut hasher, conversation_id.as_bytes());
    update_hash_length_prefixed(&mut hasher, body);
    hex::encode(hasher.finalize())
}

fn update_mac_length_prefixed(mac: &mut HmacSha256, bytes: &[u8]) {
    Mac::update(mac, &(bytes.len() as u64).to_be_bytes());
    Mac::update(mac, bytes);
}

fn update_hash_length_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    Digest::update(hasher, (bytes.len() as u64).to_be_bytes());
    Digest::update(hasher, bytes);
}

fn random_operation_id() -> EmoResult<String> {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretBytes {
        SecretBytes::from_text("0123456789abcdef0123456789abcdef")
    }

    fn prepare_pending_at(
        registry: &LineSendRegistry,
        conversation_id: &str,
        body: &str,
        ttl_ms: i64,
        now_unix_ms: i64,
        now: Instant,
    ) -> LineSendPending {
        let prepared = registry
            .prepare_at(
                conversation_id.into(),
                SecretBytes::from_text(body),
                Some(&key()),
                ttl_ms,
                now_unix_ms,
                now,
            )
            .unwrap();
        registry.get_at(&prepared.operation_id, now).unwrap()
    }

    #[test]
    fn proof_is_bound_to_operation_id_and_digest() {
        let key = key();
        let first =
            line_send_confirmation_proof(key.as_bytes(), "operation-one", "digest-one").unwrap();
        let second =
            line_send_confirmation_proof(key.as_bytes(), "operation-two", "digest-one").unwrap();
        let third =
            line_send_confirmation_proof(key.as_bytes(), "operation-one", "digest-two").unwrap();
        assert_ne!(first, second);
        assert_ne!(first, third);
    }

    #[test]
    fn registry_rejects_replay() {
        let registry = LineSendRegistry::default();
        let key = key();
        let start = Instant::now();
        let pending = prepare_pending_at(&registry, "user:U123", "first-body", 1_000, 10, start);
        let proof = line_send_confirmation_proof(
            key.as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    &proof,
                    Some(&key),
                    start + Duration::from_millis(1),
                )
                .is_ok()
        );
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    &proof,
                    Some(&key),
                    start + Duration::from_millis(1),
                )
                .is_err()
        );
        assert!(
            registry
                .get_at(&pending.operation_id, start + Duration::from_millis(1))
                .is_err()
        );
    }

    #[test]
    fn registry_rejects_expired_confirmation() {
        let registry = LineSendRegistry::default();
        let key = key();
        let start = Instant::now();
        let pending = prepare_pending_at(&registry, "user:U123", "first-body", 1_000, 10, start);
        let proof = line_send_confirmation_proof(
            key.as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    &proof,
                    Some(&key),
                    start + Duration::from_millis(1_000),
                )
                .is_err()
        );
        assert!(
            registry
                .get_at(&pending.operation_id, start + Duration::from_millis(1_000))
                .is_err()
        );
    }

    #[test]
    fn wall_clock_changes_do_not_extend_the_monotonic_approval() {
        let registry = LineSendRegistry::default();
        let key = key();
        let start = Instant::now();
        // The display timestamp is far in the future. A backward wall-clock
        // change cannot keep this operation alive past its monotonic deadline.
        let pending = prepare_pending_at(
            &registry,
            "user:U123",
            "first-body",
            5 * 60 * 1_000,
            4_000_000_000_000_000_000,
            start,
        );
        let proof = line_send_confirmation_proof(
            key.as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .get_at(&pending.operation_id, start + Duration::from_secs(299))
                .is_ok()
        );
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    &proof,
                    Some(&key),
                    start + Duration::from_secs(300),
                )
                .is_err()
        );
        assert!(
            registry
                .get_at(&pending.operation_id, start + Duration::from_secs(300))
                .is_err()
        );
    }

    #[test]
    fn registry_rejects_cross_operation_and_content_proofs() {
        let registry = LineSendRegistry::default();
        let key = key();
        let start = Instant::now();
        let first = prepare_pending_at(&registry, "user:U123", "first-body", 1_000, 10, start);
        let second = prepare_pending_at(&registry, "user:U456", "second-body", 1_000, 10, start);
        let first_proof = line_send_confirmation_proof(
            key.as_bytes(),
            &first.operation_id,
            &first.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .confirm_at(
                    &second.operation_id,
                    &first_proof,
                    Some(&key),
                    start + Duration::from_millis(11),
                )
                .is_err()
        );
        let wrong_content_proof = line_send_confirmation_proof(
            key.as_bytes(),
            &first.operation_id,
            &second.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .confirm_at(
                    &first.operation_id,
                    &wrong_content_proof,
                    Some(&key),
                    start + Duration::from_millis(11),
                )
                .is_err()
        );
        assert!(
            registry
                .get_at(&first.operation_id, start + Duration::from_millis(11))
                .is_ok()
        );
        assert!(
            registry
                .get_at(&second.operation_id, start + Duration::from_millis(11))
                .is_ok()
        );
        assert!(
            registry
                .confirm_at(
                    &first.operation_id,
                    &first_proof,
                    Some(&key),
                    start + Duration::from_millis(11),
                )
                .is_ok()
        );
    }

    #[test]
    fn registry_fails_closed_without_a_valid_key_or_proof() {
        let registry = LineSendRegistry::default();
        let key = key();
        let start = Instant::now();
        let pending = prepare_pending_at(&registry, "user:U123", "first-body", 1_000, 10, start);
        let proof = line_send_confirmation_proof(
            key.as_bytes(),
            &pending.operation_id,
            &pending.operation_digest,
        )
        .unwrap();
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    &proof,
                    None,
                    start + Duration::from_millis(11)
                )
                .is_err()
        );
        assert!(
            registry
                .confirm_at(
                    &pending.operation_id,
                    "not-a-proof",
                    Some(&key),
                    start + Duration::from_millis(11),
                )
                .is_err()
        );
        assert!(
            registry
                .get_at(&pending.operation_id, start + Duration::from_millis(11))
                .is_ok()
        );
    }
}
