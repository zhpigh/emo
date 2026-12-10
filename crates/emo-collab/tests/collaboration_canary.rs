use std::path::Path;

use emo_collab::session::{CollabAuthority, attach_source_body};
use emo_collab::{
    ActorId, ActorKind, CollabOperation, CollabRequest, DeliveryId, HandoffId, OperationId,
    PayloadId, SessionId, SourceRef,
};
use emo_core::{SecretBytes, SentRef};

/// An offline stand-in for a channel adapter. It records only the reference
/// and a digest of the body, exactly like a metadata-only fact, so a test can
/// prove that a body never reaches a file.
#[derive(Debug, Default)]
struct FakeChannel {
    sends: Vec<SentFact>,
}

#[derive(Debug, serde::Serialize)]
struct SentFact {
    channel: String,
    conversation_id: String,
    message_id: String,
    body_digest: String,
    body_size: usize,
}

impl FakeChannel {
    fn send_text(&mut self, channel: &str, conversation_id: &str, body: &SecretBytes) -> SentRef {
        let message_id = format!("sent-{}", self.sends.len() + 1);
        self.sends.push(SentFact {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            message_id: message_id.clone(),
            body_digest: emo_core::hash_bytes(body.as_bytes()),
            body_size: body.len(),
        });
        SentRef {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: 1_050,
            size: body.len(),
        }
    }
}

fn actor(value: &str) -> ActorId {
    ActorId::new(value).unwrap()
}

fn session_id(value: &str) -> SessionId {
    SessionId::new(value).unwrap()
}

fn handoff_id(value: &str) -> HandoffId {
    HandoffId::new(value).unwrap()
}

fn payload_id(value: &str) -> PayloadId {
    PayloadId::new(value).unwrap()
}

fn delivery_id(value: &str) -> DeliveryId {
    DeliveryId::new(value).unwrap()
}

fn operation_id(value: &str) -> OperationId {
    OperationId::new(value).unwrap()
}

fn request(actor: &ActorId, operation: &str, body: CollabOperation) -> CollabRequest {
    CollabRequest {
        contract: emo_collab::COLLAB_CONTRACT_VERSION,
        operation_id: operation_id(operation),
        actor: actor.clone(),
        expected_revision: None,
        operation: body,
    }
}

fn scan_for(root: &Path, needle: &str) -> usize {
    let mut found = 0;
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        found += bytes
            .windows(needle.len())
            .filter(|window| *window == needle.as_bytes())
            .count();
    }
    found
}

/// The canary stands in for a channel body that must never be written to
/// disk by the collaboration layer.
const CANARY: &str = "emo-collab-canary-6f1c9d2a-do-not-persist";

#[test]
fn a_collaboration_body_never_reaches_a_written_artifact() {
    let root = tempfile::tempdir().unwrap();

    let mut authority = CollabAuthority::new();
    let owner = actor("actor-owner");
    let claude = actor("actor-claude");
    let codex = actor("actor-codex");
    authority.bootstrap_owner(owner.clone()).unwrap();
    authority
        .enroll_actor(
            &owner,
            claude.clone(),
            ActorKind::Harness,
            Some("claude-code"),
        )
        .unwrap();
    authority
        .enroll_actor(&owner, codex.clone(), ActorKind::Harness, Some("codex"))
        .unwrap();

    authority
        .execute(
            &request(
                &owner,
                "op-create",
                CollabOperation::CreateSession {
                    session_id: session_id("session-1"),
                    source: SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
            1_000,
        )
        .unwrap();
    attach_source_body(
        &mut authority,
        &session_id("session-1"),
        SecretBytes::from_text(CANARY),
    )
    .unwrap();
    authority
        .execute(
            &request(
                &owner,
                "op-assign",
                CollabOperation::Assign {
                    session_id: session_id("session-1"),
                    actor: claude.clone(),
                },
            ),
            1_010,
        )
        .unwrap();
    authority
        .put_payload(
            &claude,
            payload_id("payload-1"),
            SecretBytes::from_text(CANARY),
            1_020,
        )
        .unwrap();
    authority
        .execute(
            &request(
                &claude,
                "op-handoff",
                CollabOperation::ProposeHandoff {
                    session_id: session_id("session-1"),
                    handoff_id: handoff_id("handoff-1"),
                    to_actor: codex.clone(),
                    payload_id: payload_id("payload-1"),
                    deadline_at: None,
                },
            ),
            1_030,
        )
        .unwrap();
    authority
        .execute(
            &request(
                &codex,
                "op-accept",
                CollabOperation::AcceptHandoff {
                    session_id: session_id("session-1"),
                    handoff_id: handoff_id("handoff-1"),
                },
            ),
            1_040,
        )
        .unwrap();
    authority
        .put_payload(
            &owner,
            payload_id("payload-out"),
            SecretBytes::from_text(CANARY),
            1_045,
        )
        .unwrap();
    authority
        .execute(
            &request(
                &owner,
                "op-propose",
                CollabOperation::ProposeDelivery {
                    session_id: session_id("session-1"),
                    delivery_id: delivery_id("delivery-1"),
                    payload_id: payload_id("payload-out"),
                    channel: "feishu".into(),
                    conversation_id: "conv-1".into(),
                },
            ),
            1_050,
        )
        .unwrap();
    authority
        .execute(
            &request(
                &owner,
                "op-approve",
                CollabOperation::ApproveDelivery {
                    session_id: session_id("session-1"),
                    delivery_id: delivery_id("delivery-1"),
                },
            ),
            1_055,
        )
        .unwrap();

    // A fake channel records metadata only.
    let mut channel = FakeChannel::default();
    let sent = channel.send_text("feishu", "conv-1", &SecretBytes::from_text(CANARY));
    assert_eq!(sent.size, CANARY.len());

    // Every serializable value the collaboration layer produces is written to
    // disk exactly as a durable fact store would write it.
    let mut written = String::new();
    written.push_str(
        &serde_json::to_string(authority.session(&session_id("session-1")).unwrap()).unwrap(),
    );
    written.push_str(
        &serde_json::to_string(authority.handoff(&handoff_id("handoff-1")).unwrap()).unwrap(),
    );
    written.push_str(
        &serde_json::to_string(&authority.delivery(&delivery_id("delivery-1")).unwrap()).unwrap(),
    );
    written.push_str(&serde_json::to_string(&channel.sends).unwrap());

    let artifact = root.path().join("collaboration-facts.json");
    std::fs::write(&artifact, written.as_bytes()).unwrap();

    assert_eq!(
        scan_for(root.path(), CANARY),
        0,
        "a collaboration body must never be persisted"
    );

    // The body is still readable in memory for the actors that are allowed it.
    assert_eq!(
        authority
            .read_source_body(&owner, &session_id("session-1"), 1_050)
            .unwrap()
            .as_bytes(),
        CANARY.as_bytes()
    );
    assert_eq!(
        authority
            .read_handoff_payload(
                &codex,
                &session_id("session-1"),
                &handoff_id("handoff-1"),
                1_060
            )
            .unwrap()
            .as_bytes(),
        CANARY.as_bytes()
    );
}

#[test]
fn the_written_facts_carry_only_references_and_digests() {
    let mut authority = CollabAuthority::new();
    let owner = actor("actor-owner");
    authority.bootstrap_owner(owner.clone()).unwrap();
    authority
        .execute(
            &request(
                &owner,
                "op-create",
                CollabOperation::CreateSession {
                    session_id: session_id("session-1"),
                    source: SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
            1_000,
        )
        .unwrap();
    let encoded =
        serde_json::to_string(authority.session(&session_id("session-1")).unwrap()).unwrap();
    for forbidden in ["body", "text", "content", "payload", "goal", "summary"] {
        assert!(
            !encoded.to_ascii_lowercase().contains(forbidden),
            "the persisted session fact must not carry {forbidden}: {encoded}"
        );
    }
}
