//! Memory-only opaque per-contact reference registry for WhatsApp Cloud.
//!
//! Raw WhatsApp phone numbers never appear in `Envelope`s, logs, or files.
//! Each sender is mapped to a stable opaque `contact:<32-hex>` derived from
//! `HMAC-SHA256(app_secret, "whatsapp-contact\0" || phone_number_id || "\0" || sender_digits)`.
//! Free-form replies are permitted only inside the official 24-hour
//! customer-service window measured from the real inbound message timestamp.

use std::collections::HashMap;
use std::sync::Mutex;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::config::valid_phone_digits;

type HmacSha256 = Hmac<Sha256>;

pub const MAX_CONTACTS: usize = 4_096;
pub const CUSTOMER_SERVICE_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;

struct ContactEntry {
    digits: Zeroizing<String>,
    last_inbound_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactResolution {
    Resolved(Zeroizing<String>),
    WindowClosed,
    Unknown,
}

/// Derive a stable, non-reversible opaque contact reference without exposing
/// raw phone numbers.
pub fn derive_opaque_contact_ref(
    app_secret: &[u8],
    phone_number_id: &str,
    sender_digits: &str,
) -> String {
    let mut mac =
        HmacSha256::new_from_slice(app_secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(b"whatsapp-contact\0");
    mac.update(phone_number_id.as_bytes());
    mac.update(b"\0");
    mac.update(sender_digits.as_bytes());
    let digest = mac.finalize().into_bytes();
    format!("contact:{}", hex::encode(&digest[..16]))
}

pub fn is_valid_opaque_contact_ref(value: &str) -> bool {
    let Some(hex_part) = value.strip_prefix("contact:") else {
        return false;
    };
    hex_part.len() == 32 && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct ContactRegistry {
    entries: Mutex<HashMap<(String, String), ContactEntry>>,
}

impl Default for ContactRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ContactRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("ContactRegistry")
            .field("contact_count", &count)
            .finish()
    }
}

impl ContactRegistry {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn remember(
        &self,
        phone_number_id: &str,
        opaque_ref: &str,
        sender_digits: &str,
        inbound_unix_ms: i64,
    ) -> Result<(), String> {
        if !is_valid_opaque_contact_ref(opaque_ref) || !valid_phone_digits(sender_digits) {
            return Err("invalid WhatsApp contact entry".to_owned());
        }
        let mut entries = self.entries.lock().expect("contact registry lock poisoned");
        let key = (phone_number_id.to_owned(), opaque_ref.to_owned());
        if let Some(existing) = entries.get_mut(&key) {
            existing.digits = Zeroizing::new(sender_digits.to_owned());
            existing.last_inbound_unix_ms = existing.last_inbound_unix_ms.max(inbound_unix_ms);
            return Ok(());
        }
        if entries.len() >= MAX_CONTACTS {
            // Evict the oldest contact entry to keep memory strictly bounded.
            if let Some(oldest_key) = entries
                .iter()
                .min_by_key(|(_, v)| v.last_inbound_unix_ms)
                .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest_key);
            }
        }
        entries.insert(
            key,
            ContactEntry {
                digits: Zeroizing::new(sender_digits.to_owned()),
                last_inbound_unix_ms: inbound_unix_ms,
            },
        );
        Ok(())
    }

    pub fn resolve(
        &self,
        phone_number_id: &str,
        opaque_ref: &str,
        now_unix_ms: i64,
    ) -> ContactResolution {
        if !is_valid_opaque_contact_ref(opaque_ref) {
            return ContactResolution::Unknown;
        }
        let entries = self.entries.lock().expect("contact registry lock poisoned");
        let key = (phone_number_id.to_owned(), opaque_ref.to_owned());
        let Some(entry) = entries.get(&key) else {
            return ContactResolution::Unknown;
        };
        let elapsed = now_unix_ms.saturating_sub(entry.last_inbound_unix_ms);
        if !(0..=CUSTOMER_SERVICE_WINDOW_MS).contains(&elapsed) {
            return ContactResolution::WindowClosed;
        }
        ContactResolution::Resolved(entry.digits.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_ref_is_stable_and_hides_phone_number() {
        let ref1 = derive_opaque_contact_ref(b"secret-key", "106540352242922", "8613812345678");
        let ref2 = derive_opaque_contact_ref(b"secret-key", "106540352242922", "8613812345678");
        let other = derive_opaque_contact_ref(b"secret-key", "106540352242922", "8613812345679");
        assert_eq!(ref1, ref2);
        assert_ne!(ref1, other);
        assert!(is_valid_opaque_contact_ref(&ref1));
        assert!(!ref1.contains("8613812345678"));
    }

    #[test]
    fn enforces_24h_customer_service_window_and_redacts_debug() {
        let reg = ContactRegistry::new();
        let opaque = derive_opaque_contact_ref(b"secret", "106540352242922", "8613812345678");
        let t0 = 1_710_000_000_000_i64;
        reg.remember("106540352242922", &opaque, "8613812345678", t0)
            .unwrap();

        let debug = format!("{reg:?}");
        assert!(!debug.contains("8613812345678"));

        assert_eq!(
            reg.resolve("106540352242922", &opaque, t0 + 1_000),
            ContactResolution::Resolved(Zeroizing::new("8613812345678".to_owned()))
        );
        assert_eq!(
            reg.resolve(
                "106540352242922",
                &opaque,
                t0 + CUSTOMER_SERVICE_WINDOW_MS + 1
            ),
            ContactResolution::WindowClosed
        );
        assert_eq!(
            reg.resolve(
                "106540352242922",
                "contact:00000000000000000000000000000000",
                t0
            ),
            ContactResolution::Unknown
        );
    }
}
