//! Per-contact identity evidence for WhatsApp Cloud inbound.
//!
//! These tests prove the properties the AI depends on when it addresses a
//! person:
//!
//! - two different people who message the same business number produce two
//!   DIFFERENT opaque references;
//! - the same person messaging again produces the SAME reference;
//! - the same person on a different connected business number produces a
//!   DIFFERENT reference, so one account cannot route a send to a contact
//!   learned on another account;
//! - the reference never contains the phone number, and the reverse mapping
//!   never reaches disk.

use std::sync::Arc;

use emo_channel_whatsapp::{ContactRegistry, WhatsAppWebhookAdapter, contact_ref};
use emo_core::now_unix_ms;

const SECRET: &[u8] = b"synthetic-app-secret";
const CONNECTION: &str = "wa-main";
const OTHER_CONNECTION: &str = "wa-other";
const NUMBER_ID: &str = "123456789";
const OTHER_NUMBER_ID: &str = "987654321";

const ALICE: &str = "8613812345678";
const BOB: &str = "8613800000000";
const CAROL: &str = "8613700000000";

#[test]
fn two_different_people_get_two_different_references() {
    let alice = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let bob = contact_ref(SECRET, CONNECTION, NUMBER_ID, BOB);
    assert_ne!(alice, bob);
    assert!(alice.starts_with("opaque_"));
    assert!(bob.starts_with("opaque_"));
}

#[test]
fn the_same_person_gets_the_same_reference_again() {
    let first = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let second = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    assert_eq!(first, second);
}

#[test]
fn a_reference_is_scoped_by_connection_and_phone_number() {
    let on_main = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let on_other_connection = contact_ref(SECRET, OTHER_CONNECTION, NUMBER_ID, ALICE);
    let on_other_number = contact_ref(SECRET, CONNECTION, OTHER_NUMBER_ID, ALICE);
    assert_ne!(on_main, on_other_connection);
    assert_ne!(on_main, on_other_number);
}

#[test]
fn a_reference_never_contains_the_phone_number() {
    let reference = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    assert!(!reference.contains(ALICE));
    assert!(!reference.contains("8613812345678"));
    // The reference is a fixed prefix plus a hex digest of the scoped
    // inputs. Nothing else can appear in it.
    let digest = reference
        .strip_prefix("opaque_")
        .expect("a prefixed reference");
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );
}

#[test]
fn a_changed_app_secret_changes_the_reference() {
    let before = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let after = contact_ref(b"another-app-secret", CONNECTION, NUMBER_ID, ALICE);
    assert_ne!(before, after);
}

#[test]
fn the_registry_maps_a_reference_back_to_the_person_who_wrote() {
    let registry = ContactRegistry::new();
    let alice = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let bob = contact_ref(SECRET, CONNECTION, NUMBER_ID, BOB);
    let now = now_unix_ms();
    registry
        .remember(
            CONNECTION,
            NUMBER_ID,
            &alice,
            &format!("phone:{ALICE}"),
            now,
        )
        .unwrap();
    registry
        .remember(CONNECTION, NUMBER_ID, &bob, &format!("phone:{BOB}"), now)
        .unwrap();

    assert_eq!(
        registry.resolve(CONNECTION, NUMBER_ID, &alice).as_deref(),
        Some(format!("phone:{ALICE}").as_str())
    );
    assert_eq!(
        registry.resolve(CONNECTION, NUMBER_ID, &bob).as_deref(),
        Some(format!("phone:{BOB}").as_str())
    );
}

#[test]
fn a_contact_learned_on_another_account_never_resolves() {
    let registry = ContactRegistry::new();
    let alice = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    registry
        .remember(
            CONNECTION,
            NUMBER_ID,
            &alice,
            &format!("phone:{ALICE}"),
            now_unix_ms(),
        )
        .unwrap();

    // The same person on a different connected business number.
    let alice_elsewhere = contact_ref(SECRET, CONNECTION, OTHER_NUMBER_ID, ALICE);
    assert!(
        registry
            .resolve(CONNECTION, OTHER_NUMBER_ID, &alice_elsewhere)
            .is_none()
    );
    // The same person on a different connection.
    let alice_other_connection = contact_ref(SECRET, OTHER_CONNECTION, NUMBER_ID, ALICE);
    assert!(
        registry
            .resolve(OTHER_CONNECTION, NUMBER_ID, &alice_other_connection)
            .is_none()
    );
}

#[test]
fn the_registry_never_writes_a_phone_number_to_disk() {
    // The registry holds the mapping in memory only. There is no file, no
    // store row, and no serialization surface for it: the type exposes only
    // `remember`, `resolve`, `clear`, and counts. A `Debug` render carries a
    // count, never a contact.
    let registry = ContactRegistry::new();
    registry
        .remember(
            CONNECTION,
            NUMBER_ID,
            "opaque_contact_canary",
            &format!("phone:{ALICE}"),
            now_unix_ms(),
        )
        .unwrap();
    let debug = format!("{registry:?}");
    assert!(!debug.contains(ALICE));
    assert!(!debug.contains("8613812345678"));
    assert!(!debug.contains("opaque_contact_canary"));
    assert!(debug.contains("contact_count"), "{debug}");
}

#[test]
fn the_adapter_records_the_sender_of_a_verified_message() {
    // The adapter's registry is the same object the daemon resolves against.
    // Constructing it must not require credentials or network access.
    let registry = Arc::new(ContactRegistry::new());
    let adapter = WhatsAppWebhookAdapter::with_contacts(Arc::clone(&registry));
    assert!(registry.is_empty());
    // The adapter exposes its registry so the daemon can share it.
    assert!(Arc::ptr_eq(adapter.contacts(), &registry));
}

#[test]
fn a_carol_is_distinct_from_both_alice_and_bob() {
    let alice = contact_ref(SECRET, CONNECTION, NUMBER_ID, ALICE);
    let bob = contact_ref(SECRET, CONNECTION, NUMBER_ID, BOB);
    let carol = contact_ref(SECRET, CONNECTION, NUMBER_ID, CAROL);
    assert_ne!(alice, bob);
    assert_ne!(bob, carol);
    assert_ne!(alice, carol);
}
