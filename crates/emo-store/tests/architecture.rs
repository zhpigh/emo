use std::collections::{BTreeMap, BTreeSet};

use emo_proto::{
    ApprovalMetadata, ApprovalState, DeliveryStatus, Envelope, Handoff, MessageKind, Session,
    SessionState, Visibility,
};
use emo_store::{
    APPROVAL_FACT_COLUMNS, FactStore, HANDOFF_FACT_COLUMNS, SESSION_FACT_COLUMNS, TASK_FACT_COLUMNS,
};

#[test]
fn persisted_schema_matches_exact_metadata_only_allowlist() {
    let store = FactStore::open_in_memory().unwrap();
    let tables = store.schema_tables().unwrap();

    let expected: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::from([
        (
            "approval_facts",
            APPROVAL_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "handoff_facts",
            HANDOFF_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "session_facts",
            SESSION_FACT_COLUMNS.iter().copied().collect(),
        ),
        ("task_facts", TASK_FACT_COLUMNS.iter().copied().collect()),
    ]);

    assert_eq!(tables.len(), expected.len());
    for table in tables {
        let allowed = expected
            .get(table.name.as_str())
            .unwrap_or_else(|| panic!("unexpected persisted table: {}", table.name));
        let actual: BTreeSet<&str> = table.columns.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            &actual, allowed,
            "table {} columns drifted from metadata-only allowlist",
            table.name
        );
    }
}

#[test]
fn schema_sql_contains_no_body_or_content_columns() {
    let source = include_str!("../src/lib.rs");
    let schema = source
        .split("const SCHEMA: &str = r#\"")
        .nth(1)
        .expect("SCHEMA exists")
        .split("\"#;")
        .next()
        .expect("SCHEMA closes")
        .to_ascii_lowercase();

    // Only `body_sha256` and `body_bytes` (hash + integer size) are permitted;
    // strip those two exact metadata identifiers before scanning for forbidden words.
    let sanitized = schema
        .replace("body_sha256", "")
        .replace("body_bytes", "")
        .replace("text not null", "")
        .replace("text,", "")
        .replace("text\n", "");

    for forbidden in [
        "body",
        "content",
        "payload",
        "plaintext",
        "transcript",
        "summary",
        "prompt",
        "raw_event",
        "secret",
        "message_text",
        "note",
    ] {
        assert!(
            !sanitized.contains(forbidden),
            "SCHEMA contains forbidden content identifier: {forbidden}"
        );
    }
}

#[test]
fn proto_metadata_structs_have_no_body_fields() {
    for (name, src) in [
        ("Envelope", include_str!("../../emo-proto/src/envelope.rs")),
        (
            "ApprovalMetadata",
            include_str!("../../emo-proto/src/approval.rs"),
        ),
        ("Session", include_str!("../../emo-proto/src/collab.rs")),
        ("Handoff", include_str!("../../emo-proto/src/collab.rs")),
    ] {
        let marker = format!("pub struct {name} {{");
        let block = src
            .split(&marker)
            .nth(1)
            .unwrap_or_else(|| panic!("{marker} missing"))
            .split("\n}")
            .next()
            .unwrap();
        for forbidden in [
            "pub text:",
            "pub body:",
            "pub content:",
            "pub payload:",
            "pub note:",
            "pub prompt:",
            "pub transcript:",
            "pub summary:",
        ] {
            assert!(
                !block.contains(forbidden),
                "{name} must never carry body field `{forbidden}`"
            );
        }
    }
}

#[test]
fn on_disk_facts_db_byte_scan_has_zero_message_body_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("facts.db");
    let canary_inbound = "CANARY_SECRET_INBOUND_BODY_99118822";
    let canary_outbound = "CANARY_SECRET_OUTBOUND_BODY_77334455";

    {
        let store = FactStore::open(&db_path).unwrap();
        let env = Envelope {
            source: "loopback".into(),
            conversation_id: "conv_1".into(),
            message_id: "msg_1".into(),
            timestamp_ms: 1_700_000_000_000,
            sender_hash: "sha256:sender1".into(),
            kind: MessageKind::Text,
            size: canary_inbound.len(),
            reply_to: None,
            mentions: vec![],
        };
        store.record_inbound(&env).unwrap();

        let approval = ApprovalMetadata {
            approval_id: "apr_test001".into(),
            channel: "loopback".into(),
            target: "conv_1".into(),
            body_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            body_bytes: canary_outbound.len(),
            reply_to: None,
            session_id: Some("sess_1".into()),
            requested_by: "ai-b".into(),
            state: ApprovalState::Approved,
            created_at_ms: 1_700_000_001_000,
            expires_at_ms: 1_700_000_301_000,
            decided_at_ms: Some(1_700_000_002_000),
            decided_by: Some("human".into()),
            sent_message_id: Some("lb_out_1".into()),
        };
        store.upsert_approval(&approval).unwrap();

        store
            .record_outbound(
                "lb_out_1",
                "loopback",
                "conv_1",
                "human",
                DeliveryStatus::Sent,
                canary_outbound.len(),
                1_700_000_002_000,
            )
            .unwrap();

        let session = Session {
            session_id: "sess_1".into(),
            channel: "loopback".into(),
            conversation_id: "conv_1".into(),
            owner_actor_id: "human".into(),
            assigned_actor_id: Some("ai-b".into()),
            state: SessionState::Active,
            revision: 2,
            actor_visibility: BTreeMap::from([
                ("human".into(), Visibility::SourceBody),
                ("ai-b".into(), Visibility::SourceBody),
            ]),
            created_at_ms: 1_700_000_000_500,
            updated_at_ms: 1_700_000_001_500,
            last_handoff: None,
        };
        store.upsert_session(&session).unwrap();

        let handoff = Handoff {
            handoff_id: "hof_1".into(),
            session_id: "sess_1".into(),
            from_actor: "ai-a".into(),
            to_actor: "ai-b".into(),
            target_visibility: Visibility::SourceBody,
            from_revision: 1,
            created_at_ms: 1_700_000_001_500,
            completed_at_ms: Some(1_700_000_001_500),
        };
        store.record_handoff(&handoff).unwrap();
        store.checkpoint_truncate().unwrap();
    }

    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            let raw = std::fs::read(entry.path()).unwrap();
            assert!(
                !raw.windows(canary_inbound.len())
                    .any(|w| w == canary_inbound.as_bytes()),
                "inbound body canary leaked to {:?}",
                entry.path()
            );
            assert!(
                !raw.windows(canary_outbound.len())
                    .any(|w| w == canary_outbound.as_bytes()),
                "outbound body canary leaked to {:?}",
                entry.path()
            );
        }
    }
}
