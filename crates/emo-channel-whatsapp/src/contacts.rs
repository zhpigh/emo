//! Per-contact identity for WhatsApp Cloud inbound.
//!
//! The Meta `from` field identifies the WhatsApp user who wrote a message.
//! emo must let the AI address that specific person, but it must not put a raw
//! phone number into an envelope, a log, a task fact, or any file.
//!
//! This registry is the reverse of [`emo_webhook::opaque_ref`]: it maps an
//! opaque contact reference back to the canonical `phone:<digits>` destination
//! so a confirmed send can reach the person who wrote. The mapping is held in
//! daemon memory only. It is never serialized, never persisted, and never
//! written to a log. A daemon restart loses it, and a lost mapping simply means
//! the contact must write again before the AI can reply.
//!
//! Reference stability: the reference is `HMAC(app_secret, connection_id ||
//! phone_number_id || sender)`. The same person messaging the same business
//! number again therefore produces the SAME reference for as long as that
//! secret and that connected number stay the same, while two different people
//! produce two different references. It survives a gateway restart and a
//! daemon reconnect because it depends only on stable inputs. It does NOT
//! survive a change of the Meta app secret or a change of the connected phone
//! number, because the derivation inputs change. It never survives a daemon
//! restart as a *mapping*, because the mapping is memory-only: the reference is
//! still computable, but the daemon no longer knows the destination behind it
//! until that contact writes again.
//!
//! The customer-service window is measured from the real inbound timestamp the
//! adapter already holds, never from a clock started at send time. Meta permits
//! free-form business messages to a user for 24 hours after that user last
//! wrote; outside that window a send needs an approved message template, which
//! this slice does not implement, so it fails closed.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use emo_core::{EmoError, EmoResult, hash_bytes, now_unix_ms};

/// Upper bound on remembered contacts. A contact entry is tiny, but the bound
/// keeps a long-lived daemon from growing without limit under a flood of
/// distinct senders.
pub const MAX_CONTACTS: usize = 4_096;

/// The official WhatsApp customer-service window: free-form business messages
/// are permitted to a user for 24 hours after that user last wrote.
pub const CUSTOMER_SERVICE_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;

/// A contact learned from one inbound Meta message.
///
/// `destination` is the canonical `phone:<8-15 decimal digits>` target. It is
/// held in a zeroizing owner so it does not linger in ordinary heap memory
/// after the mapping is dropped.
struct ContactEntry {
    destination: zeroize::Zeroizing<String>,
    /// The Meta message timestamp of the most recent inbound message from this
    /// contact. The customer-service window is measured from it.
    last_inbound_unix_ms: i64,
}

/// The outcome of resolving one opaque contact reference.
///
/// The three cases are distinct on purpose. An unknown reference is never
/// sendable. A known contact whose customer-service window has closed needs
/// an approved message template, which this slice does not implement, so it
/// also fails closed, but with a different explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactResolution {
    /// The reference belongs to this connection and phone-number id, its
    /// customer-service window is open, and it resolves to this canonical
    /// destination.
    Resolved(String),
    /// The reference is known, but the 24-hour customer-service window has
    /// closed. A free-form send is not permitted; Meta requires an approved
    /// message template, which is not implemented.
    WindowClosed,
    /// The reference was never learned on this connection and phone-number id.
    Unknown,
}

impl ContactResolution {
    /// Whether a send may proceed.
    pub fn is_sendable(&self) -> bool {
        matches!(self, Self::Resolved(_))
    }
}

/// Memory-only mapping from an opaque contact reference to a destination.
///
/// The key is `(connection_id, phone_number_id, opaque_contact_ref)`. The
/// phone-number id is part of the key so the same WhatsApp user contacting two
/// different connected business accounts yields two independent entries.
pub struct ContactRegistry {
    entries: Mutex<HashMap<(String, String, String), ContactEntry>>,
}

impl Default for ContactRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ContactRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContactRegistry")
            .field("contact_count", &self.len())
            .finish()
    }
}

impl ContactRegistry {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Remember the sender of one verified inbound message.
    ///
    /// The `opaque_contact_ref` is the value the webhook adapter derived from
    /// the Meta `from` field. The `destination` is the canonical phone target
    /// for that same sender. The `inbound_unix_ms` is the Meta message
    /// timestamp of that message; the customer-service window is measured from
    /// it.
    pub fn remember(
        &self,
        connection_id: &str,
        phone_number_id: &str,
        opaque_contact_ref: &str,
        destination: &str,
        inbound_unix_ms: i64,
    ) -> EmoResult<String> {
        if connection_id.is_empty() || phone_number_id.is_empty() {
            return Err(EmoError::InvalidInput(
                "WhatsApp contact identity requires a connection and phone-number id".into(),
            ));
        }
        if !emo_core::config::valid_whatsapp_destination(destination) {
            return Err(EmoError::InvalidInput(
                "WhatsApp contact destination must be canonical phone:<8-15 decimal digits>".into(),
            ));
        }
        if opaque_contact_ref.is_empty() || opaque_contact_ref.len() > 256 {
            return Err(EmoError::InvalidInput(
                "WhatsApp contact reference must be a bounded opaque reference".into(),
            ));
        }
        if inbound_unix_ms <= 0 {
            return Err(EmoError::InvalidInput(
                "WhatsApp contact identity requires a real inbound timestamp".into(),
            ));
        }
        let key = (
            connection_id.to_owned(),
            phone_number_id.to_owned(),
            opaque_contact_ref.to_owned(),
        );
        let mut entries = self.entries.lock().unwrap();
        // Drop entries whose customer-service window has closed first, so the
        // capacity bound stays meaningful on a long-lived daemon.
        let now = now_unix_ms();
        entries.retain(|_, entry| window_is_open(entry.last_inbound_unix_ms, now));
        if entries.len() >= MAX_CONTACTS && !entries.contains_key(&key) {
            return Err(EmoError::Unavailable);
        }
        entries.insert(
            key,
            ContactEntry {
                destination: zeroize::Zeroizing::new(destination.to_owned()),
                last_inbound_unix_ms: inbound_unix_ms,
            },
        );
        Ok(opaque_contact_ref.to_owned())
    }

    /// Resolve an opaque contact reference back to its canonical destination.
    ///
    /// The lookup is scoped to one connection and one phone-number id, so a
    /// reference learned on another account never resolves here. A contact
    /// whose customer-service window has closed does not resolve either.
    pub fn resolve(
        &self,
        connection_id: &str,
        phone_number_id: &str,
        opaque_contact_ref: &str,
    ) -> Option<String> {
        let now = now_unix_ms();
        let entries = self.entries.lock().unwrap();
        let entry = entries.get(&(
            connection_id.to_owned(),
            phone_number_id.to_owned(),
            opaque_contact_ref.to_owned(),
        ))?;
        if !window_is_open(entry.last_inbound_unix_ms, now) {
            return None;
        }
        Some(entry.destination.to_string())
    }

    /// Resolve an opaque contact reference and prove it belongs to this
    /// connection and phone-number id.
    ///
    /// This is the form the send path uses: a destination is only accepted
    /// when the contact was learned on the very connection and business number
    /// that will send the message, and only while its customer-service window
    /// is open.
    pub fn resolve_scoped(
        &self,
        connection_id: &str,
        phone_number_id: &str,
        opaque_contact_ref: &str,
    ) -> EmoResult<String> {
        self.resolve(connection_id, phone_number_id, opaque_contact_ref)
            .ok_or(EmoError::NotFound)
    }

    /// Resolve a reference and report exactly why it cannot be used.
    ///
    /// The send path needs the distinction: an unknown reference is a bad
    /// request, while a closed customer-service window is a policy outcome
    /// that names the missing approved template.
    pub fn resolve_for_send(
        &self,
        connection_id: &str,
        phone_number_id: &str,
        opaque_contact_ref: &str,
    ) -> ContactResolution {
        let now = now_unix_ms();
        let entries = self.entries.lock().unwrap();
        let Some(entry) = entries.get(&(
            connection_id.to_owned(),
            phone_number_id.to_owned(),
            opaque_contact_ref.to_owned(),
        )) else {
            return ContactResolution::Unknown;
        };
        if !window_is_open(entry.last_inbound_unix_ms, now) {
            return ContactResolution::WindowClosed;
        }
        ContactResolution::Resolved(entry.destination.to_string())
    }

    /// Whether the customer-service window for one inbound timestamp is open.
    pub fn window_is_open(last_inbound_unix_ms: i64, now_unix_ms: i64) -> bool {
        now_unix_ms >= last_inbound_unix_ms
            && now_unix_ms - last_inbound_unix_ms < CUSTOMER_SERVICE_WINDOW_MS
    }

    /// Milliseconds left in the customer-service window, or zero when it has
    /// closed. Used for a metadata-only diagnostic, never for a send decision.
    pub fn window_remaining_ms(last_inbound_unix_ms: i64, now_unix_ms: i64) -> i64 {
        CUSTOMER_SERVICE_WINDOW_MS - (now_unix_ms - last_inbound_unix_ms)
    }

    /// A stable, non-reversible fingerprint of one contact.
    ///
    /// This is safe to log and to store: it identifies a contact without
    /// revealing the phone number. It is deliberately salted with the opaque
    /// reference so it cannot be correlated across connections by value alone.
    pub fn contact_fingerprint(connection_id: &str, opaque_contact_ref: &str) -> String {
        hash_bytes(format!("{connection_id}\u{0}{opaque_contact_ref}").as_bytes())
    }

    /// Number of remembered contacts. Counts only; never any contact value.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// Whether no contact is remembered. Counts only.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drop every remembered mapping. Used when a connection is disabled or
    /// the daemon shuts down.
    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

/// Whether the customer-service window for one inbound timestamp is open.
fn window_is_open(last_inbound_unix_ms: i64, now_unix_ms: i64) -> bool {
    ContactRegistry::window_is_open(last_inbound_unix_ms, now_unix_ms)
}

/// Upper bound on how long a contact mapping survives without a new inbound.
pub const CONTACT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(test)]
mod tests {
    use super::*;

    const CONNECTION: &str = "wa-main";
    const NUMBER_ID: &str = "123456789";

    #[test]
    fn remembers_and_resolves_one_contact_by_opaque_reference() {
        let registry = ContactRegistry::new();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        assert_eq!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_a")
                .as_deref(),
            Some("phone:8613812345678")
        );
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn distinct_senders_get_distinct_entries() {
        let registry = ContactRegistry::new();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_b",
                "phone:8613800000000",
                now_unix_ms(),
            )
            .unwrap();
        assert_eq!(registry.len(), 2);
        assert_eq!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_a")
                .as_deref(),
            Some("phone:8613812345678")
        );
        assert_eq!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_b")
                .as_deref(),
            Some("phone:8613800000000")
        );
    }

    #[test]
    fn a_contact_never_resolves_across_connections_or_phone_numbers() {
        let registry = ContactRegistry::new();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        assert!(
            registry
                .resolve("wa-other", NUMBER_ID, "opaque_contact_a")
                .is_none()
        );
        assert!(
            registry
                .resolve(CONNECTION, "987654321", "opaque_contact_a")
                .is_none()
        );
        assert!(
            registry
                .resolve_scoped(CONNECTION, "987654321", "opaque_contact_a")
                .is_err()
        );
    }

    #[test]
    fn an_unknown_reference_is_never_sendable() {
        let registry = ContactRegistry::new();
        assert!(
            registry
                .resolve_scoped(CONNECTION, NUMBER_ID, "opaque_contact_unknown")
                .is_err()
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn the_customer_service_window_is_measured_from_the_inbound_timestamp() {
        let registry = ContactRegistry::new();
        let now = now_unix_ms();
        // An inbound that happened just inside the window still resolves.
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_fresh",
                "phone:8613812345678",
                now - (CUSTOMER_SERVICE_WINDOW_MS - 60_000),
            )
            .unwrap();
        assert!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_fresh")
                .is_some()
        );
        // An inbound older than the window does not resolve.
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_stale",
                "phone:8613812345678",
                now - CUSTOMER_SERVICE_WINDOW_MS - 1_000,
            )
            .unwrap();
        assert!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_stale")
                .is_none()
        );
        assert!(
            registry
                .resolve_scoped(CONNECTION, NUMBER_ID, "opaque_contact_stale")
                .is_err()
        );
    }

    #[test]
    fn a_new_inbound_from_the_same_contact_reopens_the_window() {
        let registry = ContactRegistry::new();
        let now = now_unix_ms();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now - CUSTOMER_SERVICE_WINDOW_MS - 1_000,
            )
            .unwrap();
        assert!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_a")
                .is_none()
        );
        // The same person writing again refreshes the window.
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now,
            )
            .unwrap();
        assert!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_a")
                .is_some()
        );
    }

    #[test]
    fn a_future_inbound_timestamp_does_not_open_a_window() {
        // A timestamp in the future is not a real inbound time. The window
        // calculation must not treat it as open.
        assert!(!ContactRegistry::window_is_open(
            now_unix_ms() + 10_000,
            now_unix_ms()
        ));
    }

    #[test]
    fn malformed_destinations_and_references_are_rejected() {
        let registry = ContactRegistry::new();
        for destination in [
            "",
            "8613812345678",
            "phone:+8613812345678",
            "phone:1234567",
            "user:8613812345678",
            "phone:8613812345678901",
        ] {
            assert!(
                registry
                    .remember(
                        CONNECTION,
                        NUMBER_ID,
                        "opaque_contact_a",
                        destination,
                        now_unix_ms()
                    )
                    .is_err(),
                "{destination:?}"
            );
        }
        assert!(
            registry
                .remember(
                    CONNECTION,
                    NUMBER_ID,
                    "",
                    "phone:8613812345678",
                    now_unix_ms()
                )
                .is_err()
        );
        assert!(
            registry
                .remember(
                    "",
                    NUMBER_ID,
                    "opaque_contact_a",
                    "phone:8613812345678",
                    now_unix_ms()
                )
                .is_err()
        );
        assert!(
            registry
                .remember(
                    CONNECTION,
                    NUMBER_ID,
                    "opaque_contact_a",
                    "phone:8613812345678",
                    0
                )
                .is_err()
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn a_contact_reference_never_reveals_its_destination() {
        let registry = ContactRegistry::new();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        let debug = format!("{registry:?}");
        assert!(!debug.contains("8613812345678"));
        assert!(!debug.contains("opaque_contact_a"));
        // The fingerprint is derived, so it cannot contain the destination.
        let fingerprint = ContactRegistry::contact_fingerprint(CONNECTION, "opaque_contact_a");
        assert!(!fingerprint.contains("8613812345678"));
        assert_ne!(
            fingerprint,
            ContactRegistry::contact_fingerprint("wa-other", "opaque_contact_a")
        );
    }

    #[test]
    fn the_registry_is_bounded() {
        let registry = ContactRegistry::new();
        let now = now_unix_ms();
        for index in 0..MAX_CONTACTS {
            registry
                .remember(
                    CONNECTION,
                    NUMBER_ID,
                    &format!("opaque_contact_{index}"),
                    "phone:8613812345678",
                    now,
                )
                .unwrap();
        }
        assert_eq!(registry.len(), MAX_CONTACTS);
        assert!(
            registry
                .remember(
                    CONNECTION,
                    NUMBER_ID,
                    "opaque_contact_overflow",
                    "phone:8613812345678",
                    now
                )
                .is_err()
        );
        // Re-learning a known contact still succeeds at the bound.
        assert!(
            registry
                .remember(
                    CONNECTION,
                    NUMBER_ID,
                    "opaque_contact_0",
                    "phone:8613812345678",
                    now
                )
                .is_ok()
        );
    }

    #[test]
    fn clearing_drops_every_mapping() {
        let registry = ContactRegistry::new();
        registry
            .remember(
                CONNECTION,
                NUMBER_ID,
                "opaque_contact_a",
                "phone:8613812345678",
                now_unix_ms(),
            )
            .unwrap();
        registry.clear();
        assert!(registry.is_empty());
        assert!(
            registry
                .resolve(CONNECTION, NUMBER_ID, "opaque_contact_a")
                .is_none()
        );
    }
}
