use std::collections::{BTreeMap, BTreeSet};

use emo_proto::{
    ApprovalMetadata, ApprovalState, DeliveryStatus, Envelope, Goal, GoalBudget, GoalState,
    GoalStep, Handoff, MessageKind, PluginConversationKind, ReceiptStatus, ResponderPolicy,
    ResponderRule, ResponderScope, RosterEntry, RosterSource, Session, SessionState, StepReceipt,
    StepState, Visibility,
};
use emo_store::{
    APPROVAL_FACT_COLUMNS, COGNITIVE_MEMORY_COLUMNS, DOWNSTREAM_ENGINE_COLUMNS,
    ENTITY_CHANNEL_LINK_COLUMNS, ENTITY_IDENTITY_COLUMNS, FactStore, GOAL_FACT_COLUMNS,
    GOAL_STEP_FACT_COLUMNS, HANDOFF_FACT_COLUMNS, RESPONDER_RULE_COLUMNS, ROLE_PROFILE_COLUMNS,
    ROSTER_FACT_COLUMNS, SESSION_FACT_COLUMNS, STEP_RECEIPT_FACT_COLUMNS, SYNC_SCOPE_COLUMNS,
    SyncResourceType, SyncScope, SyncScopeMode, TASK_FACT_COLUMNS,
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
            "cognitive_memories",
            COGNITIVE_MEMORY_COLUMNS.iter().copied().collect(),
        ),
        (
            "downstream_engines",
            DOWNSTREAM_ENGINE_COLUMNS.iter().copied().collect(),
        ),
        (
            "entity_channel_links",
            ENTITY_CHANNEL_LINK_COLUMNS.iter().copied().collect(),
        ),
        (
            "entity_identities",
            ENTITY_IDENTITY_COLUMNS.iter().copied().collect(),
        ),
        ("goal_facts", GOAL_FACT_COLUMNS.iter().copied().collect()),
        (
            "goal_step_facts",
            GOAL_STEP_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "handoff_facts",
            HANDOFF_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "responder_rules",
            RESPONDER_RULE_COLUMNS.iter().copied().collect(),
        ),
        (
            "role_profiles",
            ROLE_PROFILE_COLUMNS.iter().copied().collect(),
        ),
        (
            "roster_facts",
            ROSTER_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "session_facts",
            SESSION_FACT_COLUMNS.iter().copied().collect(),
        ),
        (
            "step_receipt_facts",
            STEP_RECEIPT_FACT_COLUMNS.iter().copied().collect(),
        ),
        ("sync_scopes", SYNC_SCOPE_COLUMNS.iter().copied().collect()),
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
        "avatar",
        "avatar_bytes",
        "owner_avatar",
        "icon",
        "channel_icon",
    ] {
        assert!(
            !sanitized.contains(forbidden),
            "SCHEMA contains forbidden content identifier: {forbidden}"
        );
    }
}

#[test]
fn facts_db_has_zero_avatar_columns_and_never_persists_avatar_bytes() {
    let store = FactStore::open_in_memory().unwrap();
    for table in store.schema_tables().unwrap() {
        for (col, _) in &table.columns {
            let low = col.to_ascii_lowercase();
            assert!(
                !low.contains("avatar") && !low.contains("icon"),
                "table {} must never persist avatar/icon column `{col}` — avatars & icons live strictly in RAM",
                table.name
            );
        }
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
        ("RosterEntry", include_str!("../../emo-proto/src/collab.rs")),
        ("Goal", include_str!("../../emo-proto/src/dispatch.rs")),
        ("GoalStep", include_str!("../../emo-proto/src/dispatch.rs")),
        (
            "StepReceipt",
            include_str!("../../emo-proto/src/dispatch.rs"),
        ),
        (
            "RegisteredActor",
            include_str!("../../emo-proto/src/dispatch.rs"),
        ),
        (
            "ResponderRule",
            include_str!("../../emo-proto/src/responder.rs"),
        ),
        (
            "EffectiveResponder",
            include_str!("../../emo-proto/src/responder.rs"),
        ),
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
    let canary_goal_desc = "CANARY_SECRET_GOAL_DESC_55667788";
    let canary_step_input = "CANARY_SECRET_STEP_INPUT_44332211";
    let canary_receipt_out = "CANARY_SECRET_RECEIPT_OUT_88990011";
    let canary_avatar = "data:image/png;base64,Q0FOQVJZX0FWQVRBUl9CWVRFU18xMTIyMzM=";
    let canary_owner_avatar = "data:image/png;base64,Q0FOQVJZX09XTkVSX0FWQVRBUl80NDU1NjY=";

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
            plugin_action: None,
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

        let receipt = StepReceipt {
            receipt_id: "rcp_1".into(),
            goal_id: "goal_1".into(),
            step_id: "step_1".into(),
            actor_id: "ai-a".into(),
            attempt: 1,
            status: ReceiptStatus::Completed,
            output_sha256: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            output_bytes: canary_receipt_out.len(),
            error_code: None,
            recorded_at_ms: 1_700_000_002_000,
        };
        let goal = Goal {
            goal_id: "goal_1".into(),
            owner_actor_id: "human".into(),
            state: GoalState::Completed,
            channel: Some("loopback".into()),
            target: Some("conv_1".into()),
            session_id: Some("sess_1".into()),
            description_sha256: "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
                .into(),
            description_bytes: canary_goal_desc.len(),
            budget: GoalBudget::default(),
            total_dispatches: 1,
            total_failures: 0,
            circuit_breaker_reason: None,
            steps: vec![GoalStep {
                step_id: "step_1".into(),
                state: StepState::Completed,
                depends_on: vec![],
                required_capabilities: vec!["analyze".into()],
                channel: Some("loopback".into()),
                target: Some("conv_1".into()),
                outbound_delivery: false,
                plugin_action: Some("publish_ext".into()),
                assigned_actor_id: Some("ai-a".into()),
                selected_channel: Some("loopback".into()),
                selected_target: Some("conv_1".into()),
                session_id: Some("sess_1".into()),
                handoff_id: None,
                approval_id: None,
                input_sha256: "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
                    .into(),
                input_bytes: canary_step_input.len(),
                attempts: 1,
                max_retries: None,
                dispatched_at_ms: Some(1_700_000_001_000),
                claimed_at_ms: Some(1_700_000_001_100),
                completed_at_ms: Some(1_700_000_002_000),
                last_receipt: Some(receipt.clone()),
            }],
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_002_000,
            deadline_ms: 1_700_000_300_000,
            completed_at_ms: Some(1_700_000_002_000),
        };
        store.upsert_goal(&goal).unwrap();
        store.record_step_receipt(&receipt).unwrap();

        let roster_entry = RosterEntry {
            channel_id: "loopback".into(),
            channel_display_name: "Loopback".into(),
            conversation_id: "conv_1".into(),
            title: "Project Group".into(),
            kind: PluginConversationKind::Group,
            owner_name: Some("Alice".into()),
            group_tag: Some("work".into()),
            source: RosterSource::AiTakeover,
            active_actor_id: Some("ai-b".into()),
            pinned: false,
            updated_at_ms: 1_700_000_002_500,
            avatar: Some(canary_avatar.into()),
            owner_avatar: Some(canary_owner_avatar.into()),
        };
        store.upsert_roster_entry(&roster_entry).unwrap();
        let loaded = store.load_roster_entries().unwrap();
        let mut expected_persisted = roster_entry;
        expected_persisted.avatar = None;
        expected_persisted.owner_avatar = None;
        assert_eq!(loaded, vec![expected_persisted]);

        let responder_rule = ResponderRule {
            scope: ResponderScope::Conversation,
            channel: Some("codex".into()),
            target_id: Some("conv_1".into()),
            harness: "gemini".into(),
            model: "gemini-2.5-pro".into(),
            policy: ResponderPolicy::AutoReply,
            max_auto_turns_per_min: 6,
            updated_at_ms: 1_700_000_003_000,
        };
        store.upsert_responder_rule(&responder_rule).unwrap();
        let loaded_rules = store.load_responder_rules().unwrap();
        assert_eq!(loaded_rules, vec![responder_rule]);

        let contact_scope = SyncScope {
            resource_type: SyncResourceType::Contacts,
            channel: "feishu".into(),
            mode: SyncScopeMode::Selected,
            selected_ids: vec!["ou_1".into(), "oc_grp_1".into(), "ou_1".into()],
            updated_at_ms: 1_700_000_004_000,
        };
        store.upsert_sync_scope(&contact_scope).unwrap();
        let loaded_scope = store
            .get_sync_scope(SyncResourceType::Contacts, "feishu")
            .unwrap()
            .expect("contact scope persisted");
        assert_eq!(loaded_scope.mode, SyncScopeMode::Selected);
        assert_eq!(loaded_scope.selected_ids, vec!["ou_1", "oc_grp_1"]);

        let conv_scope = SyncScope {
            resource_type: SyncResourceType::Conversations,
            channel: "feishu".into(),
            mode: SyncScopeMode::All,
            selected_ids: vec![],
            updated_at_ms: 1_700_000_004_500,
        };
        store.upsert_sync_scope(&conv_scope).unwrap();
        let all_scopes = store.load_sync_scopes(None).unwrap();
        assert_eq!(all_scopes.len(), 2);

        store.checkpoint_truncate().unwrap();
    }

    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            let raw = std::fs::read(entry.path()).unwrap();
            for (label, canary) in [
                ("inbound body", canary_inbound),
                ("outbound body", canary_outbound),
                ("goal description", canary_goal_desc),
                ("step input", canary_step_input),
                ("receipt output", canary_receipt_out),
                ("avatar data URI", canary_avatar),
                ("owner_avatar data URI", canary_owner_avatar),
            ] {
                assert!(
                    !raw.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "{label} canary leaked to {:?}",
                    entry.path()
                );
            }
        }
    }
}
