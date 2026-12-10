use std::collections::BTreeSet;

use emo_store::FactStore;

const ALLOWED_COLUMNS: &[&str] = &[
    "id",
    "message_id",
    "source",
    "conversation_id",
    "sender_hash",
    "direction",
    "status",
    "size",
    "kind",
    "occurred_at",
];

#[test]
fn persisted_schema_is_an_allowlist_of_task_facts_only() {
    let store = FactStore::open_in_memory().unwrap();
    let tables = store.schema_tables().unwrap();
    assert_eq!(tables.len(), 1, "the sole user table must be task_facts");
    assert_eq!(tables[0].name, "task_facts");
    assert_eq!(
        tables[0]
            .columns
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<BTreeSet<_>>(),
        ALLOWED_COLUMNS.iter().copied().collect::<BTreeSet<_>>(),
        "task_facts must contain references/status only; any new column needs a security review"
    );
}

#[test]
fn task_fact_public_fields_cannot_silently_gain_content() {
    let source = include_str!("../src/lib.rs");
    let structure = source
        .split("pub struct TaskFact {")
        .nth(1)
        .expect("TaskFact exists")
        .split("\n}")
        .next()
        .unwrap();
    let fields: BTreeSet<&str> = structure
        .lines()
        .filter_map(|line| line.trim().strip_prefix("pub "))
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        fields,
        ALLOWED_COLUMNS.iter().copied().collect::<BTreeSet<_>>(),
        "a public content-bearing field would make persistence possible again"
    );
}

#[test]
fn schema_contains_no_message_content_identifiers() {
    let source = include_str!("../src/lib.rs");
    let schema = source
        .split("const SCHEMA: &str")
        .nth(1)
        .expect("schema exists")
        .to_ascii_lowercase();
    for forbidden in [
        "message_body",
        "message_text",
        "raw_message",
        "payload",
        "content",
        "body",
        "plaintext",
    ] {
        assert!(
            !schema.contains(forbidden),
            "schema contains forbidden message-content identifier: {forbidden}"
        );
    }
}

/// The Stage 2 collaboration contract must not give the store a body carrier.
/// This test reads the contract source directly so a future field addition
/// fails here instead of silently making message content persistable.
#[test]
fn collaboration_metadata_has_no_body_carrying_field() {
    let source = include_str!("../../emo-collab/src/lib.rs");
    for structure in [
        "pub struct SessionFacts {",
        "pub struct HandoffFacts {",
        "pub struct DeliveryStatus {",
        "pub struct ApprovalGrant {",
    ] {
        let body = source
            .split(structure)
            .nth(1)
            .unwrap_or_else(|| panic!("{structure} exists"))
            .split("\n}")
            .next()
            .unwrap();
        for forbidden in [
            "body",
            "text",
            "content",
            "payload",
            "transcript",
            "summary",
            "goal",
            "title",
            "prompt",
            "result",
            "filename",
            "mention",
            "raw_event",
        ] {
            assert!(
                !body.contains(&format!("{forbidden}:")),
                "{structure} must not carry a {forbidden} field"
            );
        }
    }
}
