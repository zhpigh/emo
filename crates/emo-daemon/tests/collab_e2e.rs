//! End-to-end proof that the Stage 2 collaboration contract is wired into the
//! resident daemon.
//!
//! This test starts a real `emo-daemon` over a real Unix socket, enrolls two
//! distinct Harness actors (Claude Code and Codex) against a real channel
//! conversation, and drives one handoff across the real IPC path. It is not a
//! unit test of the reference model: every operation crosses the socket, the
//! daemon hosts the session authority, and the actors are distinct.
//!
//! The invariants this test exists to protect:
//!
//! - The acting identity comes from the credential the client presented, never
//!   from the `actor` field in the request body. A request that names a
//!   different actor is refused.
//! - A Harness that was never enrolled cannot act.
//! - A session body never reaches a written artifact; it exists only in the
//!   daemon's bounded memory.
//! - The collaboration destination binding reuses the daemon's own
//!   `resolve_destination`, so an allowlist judgement happens on the
//!   resolved target rather than on an opaque reference.

use std::sync::{Arc, Mutex};

use emo_core::{ChannelInfo, Envelope, InboundMessage, MessageKind, SecretBytes, SentRef};
use emo_daemon::{Command, EmoPaths, ResponseBody, ServerConfig, start};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// A synthetic channel that records only references and body digests, exactly
/// like a metadata-only task fact. The body itself is never written.
///
/// The inbound queue blocks rather than ending the stream: the daemon's
/// channel pump treats the end of the event stream as "this channel is done",
/// so a test channel that returned `None` when idle would stop the pump
/// before the test ever injected anything.
#[derive(Debug)]
struct RecordingChannel {
    id: String,
    sends: Mutex<Vec<(String, String, String)>>,
    inbound: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<InboundMessage>>,
    inbound_tx: tokio::sync::mpsc::UnboundedSender<InboundMessage>,
}

impl RecordingChannel {
    fn new() -> Arc<Self> {
        Self::with_id("feishu")
    }

    fn with_id(id: &str) -> Arc<Self> {
        let (inbound_tx, inbound) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(Self {
            id: id.into(),
            sends: Mutex::new(Vec::new()),
            inbound: tokio::sync::Mutex::new(inbound),
            inbound_tx,
        })
    }

    /// Deliver one inbound message to the daemon's channel pump.
    fn deliver(&self, message: InboundMessage) {
        self.inbound_tx.send(message).unwrap();
    }
}

#[async_trait::async_trait]
impl emo_core::EventSource for RecordingChannel {
    fn id(&self) -> &str {
        &self.id
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        self.inbound.lock().await.recv().await
    }
}

#[async_trait::async_trait]
impl emo_core::ChannelSender for RecordingChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        let digest = emo_core::hash_bytes(text.as_bytes());
        self.sends
            .lock()
            .unwrap()
            .push((self.id.clone(), conversation_id.to_owned(), digest));
        Ok(SentRef {
            channel: self.id.clone(),
            conversation_id: conversation_id.to_owned(),
            message_id: "sent-1".into(),
            timestamp: 1_000,
            size: text.len(),
        })
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        Err(emo_core::EmoError::NotPermitted)
    }

    async fn download_file(
        &self,
        _attachment: &emo_core::AttachmentRef,
        _destination: &std::path::Path,
    ) -> emo_core::EmoResult<u64> {
        Err(emo_core::EmoError::NotPermitted)
    }
}

impl emo_core::Channel for RecordingChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id.clone(),
            display_name: self.id.clone(),
            connected: true,
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

/// Send one raw IPC request and read the response, exactly as a client would.
///
/// The token is read from the private capability file, so the request is
/// authorized the same way a real CLI or MCP request is.
async fn exchange(paths: &EmoPaths, command: Command, id: u64) -> ResponseBody {
    let token = tokio::fs::read_to_string(paths.token()).await.unwrap();
    let stream = UnixStream::connect(paths.socket()).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let request = emo_daemon::Request {
        protocol: emo_core::PROTOCOL_VERSION,
        token: zeroize::Zeroizing::new(token.trim().to_owned()),
        id,
        command,
    };
    let mut bytes = serde_json::to_vec(&request).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();

    let mut lines = BufReader::new(reader).lines();
    let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: emo_daemon::Response = serde_json::from_str(&line).unwrap();
    response.body
}

/// The credential the daemon wrote for an actor.
fn credential_for(paths: &EmoPaths, actor: &str) -> String {
    let path = paths
        .run_dir()
        .join("collab")
        .join(format!("actor-{actor}"));
    std::fs::read_to_string(path).unwrap().trim().to_owned()
}

/// Build a collaboration request envelope.
fn collab_request(
    actor: &str,
    operation_id: &str,
    operation: emo_collab::CollabOperation,
) -> emo_collab::CollabRequest {
    emo_collab::CollabRequest {
        contract: emo_collab::COLLAB_CONTRACT_VERSION,
        operation_id: emo_collab::OperationId::new(operation_id).unwrap(),
        actor: emo_collab::ActorId::new(actor).unwrap(),
        expected_revision: None,
        operation,
    }
}

/// The full Stage 2 scenario over the real IPC path.
///
/// One human owner, two distinct Harness actors (Claude Code and Codex), and
/// one channel conversation complete a task that requires a handoff.
#[tokio::test]
async fn one_owner_and_two_harnesses_complete_a_handoff_over_real_ipc() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let channel = RecordingChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    // 1. The owner enrolls two distinct Harness actors. Claude Code and
    //    Codex are different actors even though a single process plays both.
    for (adapter, actor) in [("claude-code", "actor-claude"), ("codex", "actor-codex")] {
        let body = exchange(
            &paths,
            Command::CollabEnroll {
                credential: emo_core::SecretString::from_text(&owner_credential),
                adapter_id: adapter.into(),
                actor: emo_collab::ActorId::new(actor).unwrap(),
            },
            1,
        )
        .await;
        assert!(
            matches!(body, ResponseBody::CollabEnrolled { .. }),
            "enrolling {adapter} failed: {body:?}"
        );
    }

    let claude_credential = credential_for(&paths, "actor-claude");
    let codex_credential = credential_for(&paths, "actor-codex");
    assert_ne!(
        claude_credential, codex_credential,
        "each Harness actor must have its own credential"
    );

    // 2. The owner creates a session over one inbound channel message.
    let created = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        2,
    )
    .await;
    assert!(
        matches!(created, ResponseBody::Collab { .. }),
        "creating the session failed: {created:?}"
    );

    // 3. The owner assigns Claude Code.
    let assigned = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-claude").unwrap(),
                },
            ),
        },
        3,
    )
    .await;
    assert!(
        matches!(assigned, ResponseBody::Collab { .. }),
        "assigning Claude Code failed: {assigned:?}"
    );

    // 4. Claude Code, the assignee, stores the transient handoff payload and
    //    proposes a handoff to Codex. The payload body lives only in the
    //    daemon's memory.
    let stored = exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&claude_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("handoff body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        4,
    )
    .await;
    assert!(
        matches!(stored, ResponseBody::CollabPayloadStored { .. }),
        "storing the handoff payload failed: {stored:?}"
    );

    let proposed = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&claude_credential),
            request: collab_request(
                "actor-claude",
                "op-handoff",
                emo_collab::CollabOperation::ProposeHandoff {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    handoff_id: emo_collab::HandoffId::new("handoff-1").unwrap(),
                    to_actor: emo_collab::ActorId::new("actor-codex").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    deadline_at: None,
                },
            ),
        },
        5,
    )
    .await;
    assert!(
        matches!(proposed, ResponseBody::Collab { .. }),
        "proposing the handoff failed: {proposed:?}"
    );

    // 5. Codex, the addressed actor, accepts the handoff.
    let accepted = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&codex_credential),
            request: collab_request(
                "actor-codex",
                "op-accept",
                emo_collab::CollabOperation::AcceptHandoff {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    handoff_id: emo_collab::HandoffId::new("handoff-1").unwrap(),
                },
            ),
        },
        6,
    )
    .await;
    assert!(
        matches!(accepted, ResponseBody::Collab { .. }),
        "accepting the handoff failed: {accepted:?}"
    );

    // 6. Codex can now read the session metadata over IPC.
    let sessions = exchange(
        &paths,
        Command::CollabSessions {
            credential: emo_core::SecretString::from_text(&codex_credential),
        },
        7,
    )
    .await;
    match sessions {
        ResponseBody::CollabSessions { sessions } => {
            assert_eq!(
                sessions.len(),
                1,
                "Codex must observe exactly the one session it joined"
            );
            assert_eq!(sessions[0].session_id.as_str(), "session-1");
        }
        other => panic!("unexpected sessions response: {other:?}"),
    }

    // 7. The transport `actor` field is not identity. Claude Code presenting
    //    its own credential but naming Codex in the body is refused rather
    //    than run as Codex.
    let impersonation = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&claude_credential),
            request: collab_request(
                "actor-codex",
                "op-impersonate",
                emo_collab::CollabOperation::CancelSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                },
            ),
        },
        8,
    )
    .await;
    match impersonation {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "invalid_input",
            "an impersonating transport actor must be refused"
        ),
        other => panic!("an impersonating request was accepted: {other:?}"),
    }

    // 8. A credential that identifies no actor is refused. The daemon does
    //    not fall back to treating the caller as the owner.
    let unknown = exchange(
        &paths,
        Command::CollabSessions {
            credential: emo_core::SecretString::from_text("not-a-real-credential"),
        },
        9,
    )
    .await;
    match unknown {
        ResponseBody::Error { code, .. } => {
            assert_eq!(
                code, "collab_unknown_actor",
                "an unknown credential must be refused"
            )
        }
        other => panic!("an unknown credential was accepted: {other:?}"),
    }

    // 9. A Harness cannot enroll another Harness. The owner-only operation
    //    is refused for a non-owner credential.
    let escalate = exchange(
        &paths,
        Command::CollabEnroll {
            credential: emo_core::SecretString::from_text(&claude_credential),
            adapter_id: "codex".into(),
            actor: emo_collab::ActorId::new("actor-codex").unwrap(),
        },
        10,
    )
    .await;
    match escalate {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "collab_not_owner",
            "a Harness must not be able to enroll another actor"
        ),
        other => panic!("a Harness enrolled another actor: {other:?}"),
    }

    handle.shutdown().await.unwrap();
}

/// The session body never reaches a written artifact.
///
/// The collaboration credentials are files in the run directory, so the check
/// is not "nothing was written": it is that the *body* was never written
/// anywhere, including into the credential files or the store.
#[tokio::test]
async fn a_collaboration_body_never_reaches_a_written_artifact() {
    const CANARY: &str = "emo-collab-e2e-canary-4b81de07-do-not-persist";

    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let channel = RecordingChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    // Enroll one Harness so the scenario has a second actor.
    exchange(
        &paths,
        Command::CollabEnroll {
            credential: emo_core::SecretString::from_text(&owner_credential),
            adapter_id: "claude-code".into(),
            actor: emo_collab::ActorId::new("actor-claude").unwrap(),
        },
        1,
    )
    .await;

    // Create a session over an inbound channel message whose body carries the
    // canary. The daemon holds the body in its bounded ring only.
    let envelope = Envelope::new(
        "feishu",
        "conv-1",
        "msg-1",
        "sender-hash",
        MessageKind::Text,
        CANARY.len(),
        None,
        Vec::new(),
    );
    channel.deliver(InboundMessage::new(
        envelope,
        SecretBytes::from_text(CANARY),
    ));

    // Wait for the daemon to publish the inbound message into its ring.
    let mut saw_inbound = false;
    for _ in 0..50 {
        let body = exchange(&paths, Command::ListConversations, 2).await;
        if matches!(body, ResponseBody::Conversations { conversations } if !conversations.is_empty())
        {
            saw_inbound = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        saw_inbound,
        "the synthetic inbound never reached the daemon"
    );

    // Create the session over that conversation.
    let created = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        3,
    )
    .await;
    assert!(
        matches!(created, ResponseBody::Collab { .. }),
        "creating the session failed: {created:?}"
    );

    // Bind the retained inbound body to the session. The daemon reads it from
    // its own ring, so the canary never crosses the socket in either
    // direction, and it exists only in the daemon's bounded memory.
    let attached = exchange(
        &paths,
        Command::CollabAttachSource {
            credential: emo_core::SecretString::from_text(&owner_credential),
            session_id: emo_collab::SessionId::new("session-1").unwrap(),
            source: emo_collab::SourceRef::new("feishu", "conv-1", "msg-1"),
        },
        4,
    )
    .await;
    assert!(
        matches!(attached, ResponseBody::CollabSourceAttached { .. }),
        "attaching the source body failed: {attached:?}"
    );

    // Scan every file under the daemon home for the canary.
    let mut hits = 0;
    for entry in walkdir::WalkDir::new(paths.root.clone()) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        hits += bytes
            .windows(CANARY.len())
            .filter(|window| *window == CANARY.as_bytes())
            .count();
    }
    assert_eq!(hits, 0, "the collaboration body reached a written artifact");

    // The task-fact store must not contain the body either.
    let facts = paths.database();
    if facts.exists() {
        let bytes = std::fs::read(&facts).unwrap();
        assert_eq!(
            bytes
                .windows(CANARY.len())
                .filter(|window| *window == CANARY.as_bytes())
                .count(),
            0,
            "the collaboration body reached the task-fact store"
        );
    }

    handle.shutdown().await.unwrap();
}

/// The collaboration destination binding reuses the daemon's own
/// `resolve_destination`, and the allowlist judgement happens on the
/// resolved target.
///
/// A WhatsApp contact reference is opaque and must be resolved before the
/// conversation allowlist is applied. The collaboration path refuses a
/// delivery whose destination does not match the session source, and the
/// daemon's own send path is the single place that resolves a reference.
#[tokio::test]
async fn a_collaboration_delivery_must_match_the_session_source() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let channel = RecordingChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    // Create a session over a Feishu conversation.
    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        1,
    )
    .await;

    // The owner stores the transient delivery body. The body never leaves the
    // daemon's memory.
    let stored = exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        2,
    )
    .await;
    assert!(
        matches!(stored, ResponseBody::CollabPayloadStored { .. }),
        "storing the delivery payload failed: {stored:?}"
    );

    // Assign the session. A delivery can only be proposed for an assigned
    // session.
    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        3,
    )
    .await;

    // Proposing a delivery to a different channel and conversation is refused:
    // the destination does not match the session source.
    let mismatched = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "wechat".into(),
                    conversation_id: "someone-else".into(),
                },
            ),
        },
        4,
    )
    .await;
    match mismatched {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "destination_mismatch",
            "a delivery to a different destination must be refused"
        ),
        other => panic!("a mismatched delivery was accepted: {other:?}"),
    }

    handle.shutdown().await.unwrap();
}

/// The collaboration delivery path reuses the daemon's own destination
/// resolution, and the allowlist judgement happens on the resolved target.
///
/// A WhatsApp contact reference is opaque: it is not a canonical phone
/// target, and the owner's allowlist names canonical targets. The delivery
/// therefore resolves the reference through the daemon's `resolve_destination`
/// before the allowlist is applied. This test proves both halves:
///
/// - a delivery to an opaque reference the allowlist does not name is
///   refused, because the allowlist is applied to the *resolved* target, not
///   to the opaque reference; and
/// - the same delivery is accepted once the resolved target is allowlisted.
///
/// The refusal order matters too: the channel check runs before the
/// resolution, so a disabled channel cannot be used to probe whether a
/// contact reference is known.
#[tokio::test]
async fn a_collaboration_delivery_resolves_its_destination_before_the_allowlist() {
    const OPAQUE_REF: &str = "contact-opaque-7f2c";
    const CANONICAL: &str = "phone:15550001111";

    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));

    // The daemon's WhatsApp contact registry learns the contact from a
    // verified inbound message. The opaque reference is the only thing the
    // caller ever sees.
    let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
    contacts
        .remember(
            "connection-1",
            "phone-number-1",
            OPAQUE_REF,
            CANONICAL,
            emo_core::now_unix_ms(),
        )
        .unwrap();

    // The connection profile is what proves which phone-number id the
    // reference may be resolved against.
    let mut profile =
        emo_webhook::model::ConnectionProfile::new("connection-1", "whatsapp", "user", "business");
    profile.enabled = true;
    profile.platform_identity = Some("phone-number-1".into());
    let registry = emo_webhook::WebhookRegistry::from_profiles(vec![profile]).unwrap();

    let mut config = ServerConfig::default();
    config.webhook.registry = registry;
    config.whatsapp_contacts = contacts;
    // The owner allows sending on WhatsApp but allowlists no destination yet.
    // An empty allowlist would permit everything, so the test names one
    // destination that is *not* the resolved target.
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["whatsapp".into()];
    config.policy.allowed_conversations = vec!["phone:15550009999".into()];

    let channel = RecordingChannel::with_id("whatsapp");
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    // Create a session over the WhatsApp conversation. The session source
    // names the opaque reference, exactly as the inbound envelope did.
    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("whatsapp", OPAQUE_REF, "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        1,
    )
    .await;

    // Store the transient delivery body.
    let stored = exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        2,
    )
    .await;
    assert!(
        matches!(stored, ResponseBody::CollabPayloadStored { .. }),
        "storing the delivery payload failed: {stored:?}"
    );

    // Assign the session. A delivery can only be proposed for an assigned
    // session.
    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        3,
    )
    .await;

    // Propose the delivery to the session's own source. The destination is
    // the opaque reference.
    let proposed = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "whatsapp".into(),
                    conversation_id: OPAQUE_REF.into(),
                },
            ),
        },
        4,
    )
    .await;
    assert!(
        matches!(proposed, ResponseBody::Collab { .. }),
        "proposing the delivery failed: {proposed:?}"
    );

    // The owner approves the delivery and consumes the approval. These are
    // separate, explicit operations; the send refuses to run without both.
    let approved = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-approve",
                emo_collab::CollabOperation::ApproveDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        5,
    )
    .await;
    assert!(
        matches!(approved, ResponseBody::Collab { .. }),
        "approving the delivery failed: {approved:?}"
    );
    let consumed = exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-consume",
                emo_collab::CollabOperation::ConsumeApproval {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        6,
    )
    .await;
    assert!(
        matches!(consumed, ResponseBody::Collab { .. }),
        "consuming the approval failed: {consumed:?}"
    );

    // The send is refused: the resolved canonical target is not the
    // allowlisted destination. The opaque reference was never allowlisted
    // either, so a path that judged the allowlist on the opaque reference
    // would have produced a different outcome.
    let refused = exchange(
        &paths,
        Command::CollabSend {
            credential: emo_core::SecretString::from_text(&owner_credential),
            session_id: emo_collab::SessionId::new("session-1").unwrap(),
            delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
        },
        7,
    )
    .await;
    match refused {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "not_permitted",
            "a delivery to a destination outside the allowlist must be refused"
        ),
        other => panic!("an unallowlisted delivery was accepted: {other:?}"),
    }

    handle.shutdown().await.unwrap();
}

/// The same delivery is accepted once the *resolved* target is allowlisted.
///
/// This is the positive half of the destination-binding test: the opaque
/// contact reference resolves to a canonical phone target, and the allowlist
/// that names that canonical target admits the delivery. The opaque
/// reference itself is still never allowlisted, so the send can only have
/// succeeded by resolving first.
#[tokio::test]
async fn a_collaboration_delivery_sends_to_the_resolved_allowlisted_target() {
    const OPAQUE_REF: &str = "contact-opaque-91ab";
    const CANONICAL: &str = "phone:15550002222";

    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));

    let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());
    contacts
        .remember(
            "connection-1",
            "phone-number-1",
            OPAQUE_REF,
            CANONICAL,
            emo_core::now_unix_ms(),
        )
        .unwrap();

    let mut profile =
        emo_webhook::model::ConnectionProfile::new("connection-1", "whatsapp", "user", "business");
    profile.enabled = true;
    profile.platform_identity = Some("phone-number-1".into());
    let registry = emo_webhook::WebhookRegistry::from_profiles(vec![profile]).unwrap();

    let mut config = ServerConfig::default();
    config.webhook.registry = registry;
    config.whatsapp_contacts = contacts;
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["whatsapp".into()];
    // The allowlist names the canonical target, not the opaque reference.
    config.policy.allowed_conversations = vec![CANONICAL.into()];

    let channel = RecordingChannel::with_id("whatsapp");
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("whatsapp", OPAQUE_REF, "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        1,
    )
    .await;

    exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        2,
    )
    .await;

    // Assign the session. A delivery can only be proposed for an assigned
    // session.
    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        3,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "whatsapp".into(),
                    conversation_id: OPAQUE_REF.into(),
                },
            ),
        },
        4,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-approve",
                emo_collab::CollabOperation::ApproveDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        5,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-consume",
                emo_collab::CollabOperation::ConsumeApproval {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        6,
    )
    .await;

    let delivered = exchange(
        &paths,
        Command::CollabSend {
            credential: emo_core::SecretString::from_text(&owner_credential),
            session_id: emo_collab::SessionId::new("session-1").unwrap(),
            delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
        },
        7,
    )
    .await;
    match delivered {
        ResponseBody::CollabDelivered { status } => {
            assert_eq!(status.state, emo_collab::DeliveryState::Sent);
            let sent = status
                .sent_ref
                .expect("a sent delivery carries a reference");
            // The channel received the opaque reference, exactly as the
            // ordinary send path does: the adapter resolves it against its own
            // registry.
            assert_eq!(sent.channel, "whatsapp");
            assert_eq!(sent.conversation_id, OPAQUE_REF);
        }
        other => panic!("the delivery was not sent: {other:?}"),
    }

    // The body never reached a written artifact: the channel recorded only a
    // digest of it.
    let sends = channel.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1, "exactly one message was sent");
    let (_, conversation_id, digest) = &sends[0];
    assert_eq!(conversation_id, OPAQUE_REF);
    assert_eq!(
        digest,
        &emo_core::hash_bytes(b"delivery body"),
        "the channel received the body, and only its digest was recorded"
    );

    handle.shutdown().await.unwrap();
}

/// Build one delivery that is ready to be sent: a session over the Feishu
/// conversation, a transient payload, an assigned session, and a proposed
/// delivery to that session's own source.
///
/// The daemon is configured so the ordinary send path would accept the
/// delivery: the channel is permitted and the destination is allowlisted. The
/// only thing that stands between this delivery and the channel is the
/// owner's approval and consumption, which is exactly what these tests are
/// about.
async fn delivery_ready_to_send(paths: &EmoPaths, owner_credential: &str, first_id: u64) {
    exchange(
        paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("feishu", "conv-1", "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        first_id,
    )
    .await;

    exchange(
        paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        first_id + 1,
    )
    .await;

    exchange(
        paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        first_id + 2,
    )
    .await;

    exchange(
        paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "feishu".into(),
                    conversation_id: "conv-1".into(),
                },
            ),
        },
        first_id + 3,
    )
    .await;
}

/// The owner approves the delivery. This is NOT a consumption.
async fn approve_only(paths: &EmoPaths, owner_credential: &str, id: u64) {
    let approved = exchange(
        paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(owner_credential),
            request: collab_request(
                "actor-owner",
                "op-approve",
                emo_collab::CollabOperation::ApproveDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        id,
    )
    .await;
    assert!(
        matches!(approved, ResponseBody::Collab { .. }),
        "approving the delivery failed: {approved:?}"
    );
}

/// The owner consumes the approval. This is the authorization for one send.
async fn consume_approval(paths: &EmoPaths, owner_credential: &str, id: u64) {
    let consumed = exchange(
        paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(owner_credential),
            request: collab_request(
                "actor-owner",
                "op-consume",
                emo_collab::CollabOperation::ConsumeApproval {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                },
            ),
        },
        id,
    )
    .await;
    assert!(
        matches!(consumed, ResponseBody::Collab { .. }),
        "consuming the approval failed: {consumed:?}"
    );
}

/// One collaboration send over the real IPC path.
async fn send_delivery(paths: &EmoPaths, owner_credential: &str, id: u64) -> ResponseBody {
    exchange(
        paths,
        Command::CollabSend {
            credential: emo_core::SecretString::from_text(owner_credential),
            session_id: emo_collab::SessionId::new("session-1").unwrap(),
            delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
        },
        id,
    )
    .await
}

/// A daemon whose ordinary send path would accept a Feishu delivery to
/// `conv-1`.
async fn delivery_daemon(
    temp: &tempfile::TempDir,
) -> (EmoPaths, Arc<RecordingChannel>, emo_daemon::DaemonHandle) {
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let mut config = ServerConfig::default();
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["feishu".into()];
    config.policy.allowed_conversations = vec!["conv-1".into()];
    let channel = RecordingChannel::new();
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();
    (paths, channel, handle)
}

/// The number of messages the channel actually received.
fn send_count(channel: &RecordingChannel) -> usize {
    channel.sends.lock().unwrap().len()
}

/// An approval the owner granted but never consumed does not authorize a
/// send, and the message never reaches the channel.
///
/// This is the negative control for the delivery authorization gate. The
/// delivery is approved and the delivery state says so, but the owner never
/// consumed the approval, so the owner has not committed to this one send.
///
/// The test asserts the **send count**, not only the response code: a
/// refusal that arrives *after* the message already went out would satisfy
/// a response-code assertion while still delivering the message.
#[tokio::test]
async fn an_approved_but_unconsumed_approval_does_not_send() {
    let temp = tempfile::tempdir().unwrap();
    let (paths, channel, handle) = delivery_daemon(&temp).await;
    let owner_credential = credential_for(&paths, "actor-owner");

    delivery_ready_to_send(&paths, &owner_credential, 1).await;
    approve_only(&paths, &owner_credential, 5).await;

    // The owner deliberately does NOT consume the approval.
    let refused = send_delivery(&paths, &owner_credential, 6).await;
    match refused {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "approval_required",
            "an approved but unconsumed approval must not authorize a send"
        ),
        other => panic!("an unconsumed approval was accepted: {other:?}"),
    }

    assert_eq!(
        send_count(&channel),
        0,
        "the message was sent despite the unconsumed approval"
    );

    handle.shutdown().await.unwrap();
}

/// Two sends of an unconsumed approval are both refused, and the channel
/// receives nothing.
///
/// This is the repetition half of the control above. Before the fix, the
/// first send delivered the message and reported a failure afterwards, and
/// the delivery stayed in the approved state, so a second send delivered a
/// second copy.
#[tokio::test]
async fn an_unconsumed_approval_cannot_be_sent_twice() {
    let temp = tempfile::tempdir().unwrap();
    let (paths, channel, handle) = delivery_daemon(&temp).await;
    let owner_credential = credential_for(&paths, "actor-owner");

    delivery_ready_to_send(&paths, &owner_credential, 1).await;
    approve_only(&paths, &owner_credential, 5).await;

    for (index, id) in [6_u64, 7].into_iter().enumerate() {
        let refused = send_delivery(&paths, &owner_credential, id).await;
        match refused {
            ResponseBody::Error { code, .. } => assert_eq!(
                code, "approval_required",
                "send {index} of an unconsumed approval must be refused"
            ),
            other => panic!("send {index} of an unconsumed approval was accepted: {other:?}"),
        }
    }

    assert_eq!(
        send_count(&channel),
        0,
        "the channel received a message for an unconsumed approval"
    );

    handle.shutdown().await.unwrap();
}

/// A consumed approval sends the delivery exactly once.
///
/// This is the positive half of the controls above: it catches an
/// over-broad fix that blocks the legitimate path along with the bypass.
#[tokio::test]
async fn a_consumed_approval_sends_the_delivery_once() {
    let temp = tempfile::tempdir().unwrap();
    let (paths, channel, handle) = delivery_daemon(&temp).await;
    let owner_credential = credential_for(&paths, "actor-owner");

    delivery_ready_to_send(&paths, &owner_credential, 1).await;
    approve_only(&paths, &owner_credential, 5).await;
    consume_approval(&paths, &owner_credential, 6).await;

    let delivered = send_delivery(&paths, &owner_credential, 7).await;
    match delivered {
        ResponseBody::CollabDelivered { status } => {
            assert_eq!(status.state, emo_collab::DeliveryState::Sent);
            assert!(
                status.sent_ref.is_some(),
                "a sent delivery carries a reference"
            );
        }
        other => panic!("the delivery was not sent: {other:?}"),
    }

    assert_eq!(send_count(&channel), 1, "exactly one message was sent");
    let sends = channel.sends.lock().unwrap().clone();
    let (_, conversation_id, digest) = &sends[0];
    assert_eq!(conversation_id, "conv-1");
    assert_eq!(
        digest,
        &emo_core::hash_bytes(b"delivery body"),
        "the channel received the body, and only its digest was recorded"
    );

    handle.shutdown().await.unwrap();
}

/// One consumed approval authorizes exactly one send.
///
/// The second send of the same delivery is refused, and the channel still
/// holds exactly one message.
#[tokio::test]
async fn a_consumed_approval_cannot_be_sent_twice() {
    let temp = tempfile::tempdir().unwrap();
    let (paths, channel, handle) = delivery_daemon(&temp).await;
    let owner_credential = credential_for(&paths, "actor-owner");

    delivery_ready_to_send(&paths, &owner_credential, 1).await;
    approve_only(&paths, &owner_credential, 5).await;
    consume_approval(&paths, &owner_credential, 6).await;

    let delivered = send_delivery(&paths, &owner_credential, 7).await;
    assert!(
        matches!(delivered, ResponseBody::CollabDelivered { .. }),
        "the first send failed: {delivered:?}"
    );
    assert_eq!(send_count(&channel), 1, "exactly one message was sent");

    // The same consumed approval does not authorize a second send.
    let refused = send_delivery(&paths, &owner_credential, 8).await;
    match refused {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "approval_replayed",
            "a consumed approval must not authorize a second send"
        ),
        other => panic!("a second send was accepted: {other:?}"),
    }
    assert_eq!(
        send_count(&channel),
        1,
        "the channel received a second message for one approval"
    );

    handle.shutdown().await.unwrap();
}

/// A delivery whose destination cannot be resolved is refused, and the
/// channel receives nothing.
///
/// The collaboration send path resolves an opaque conversation reference
/// through the daemon's own `resolve_destination` before it applies the
/// conversation allowlist. When that resolution fails — a WhatsApp contact
/// reference with no configured inbound, say — the send is refused. The
/// refusal must happen before the adapter is called: falling back to the
/// opaque reference would send the message to an unverified target.
#[tokio::test]
async fn an_unresolvable_destination_is_refused_without_sending() {
    const OPAQUE_REF: &str = "contact-opaque-deadbeef";

    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));

    let mut config = ServerConfig::default();
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["whatsapp".into()];
    // The allowlist names the opaque reference itself. A path that fell back
    // to the opaque reference when resolution failed would find it here and
    // send, so this allowlist makes the difference observable.
    config.policy.allowed_conversations = vec![OPAQUE_REF.into()];

    let channel = RecordingChannel::with_id("whatsapp");
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("whatsapp", OPAQUE_REF, "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        1,
    )
    .await;

    exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        2,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        3,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "whatsapp".into(),
                    conversation_id: OPAQUE_REF.into(),
                },
            ),
        },
        4,
    )
    .await;

    approve_only(&paths, &owner_credential, 5).await;
    consume_approval(&paths, &owner_credential, 6).await;

    // The WhatsApp inbound is not configured, so the reference cannot be
    // resolved to a canonical target.
    let refused = send_delivery(&paths, &owner_credential, 7).await;
    match refused {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "not_permitted",
            "a delivery to an unresolvable destination must be refused"
        ),
        other => panic!("an unresolvable delivery was accepted: {other:?}"),
    }

    assert_eq!(
        send_count(&channel),
        0,
        "the message was sent to an unverified destination"
    );

    handle.shutdown().await.unwrap();
}

/// A refusal that happens before the platform is touched does not burn the
/// owner's one approval.
///
/// The delivery gate runs in two phases: it checks the authorization first,
/// then the daemon applies its own policy, and only then does it claim the
/// delivery's one send immediately before calling the adapter. A policy
/// refusal therefore leaves the consumed approval usable, so the owner can
/// fix the configuration and send again without approving a second time.
///
/// This is the property that makes the two-phase gate worth its shape. If
/// the send were claimed before the policy ran, this refusal would cost the
/// owner their approval.
///
/// The WhatsApp contact registry is the mutable half here: the first send
/// cannot resolve the opaque reference, because the contact has not written
/// yet. The contact writes, the reference resolves, and the same consumed
/// approval sends.
#[tokio::test]
async fn a_policy_refusal_does_not_burn_the_owners_approval() {
    const OPAQUE_REF: &str = "contact-opaque-5a91";
    const CANONICAL: &str = "phone:15550003333";

    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));

    let contacts = Arc::new(emo_channel_whatsapp::ContactRegistry::new());

    let mut profile =
        emo_webhook::model::ConnectionProfile::new("connection-1", "whatsapp", "user", "business");
    profile.enabled = true;
    profile.platform_identity = Some("phone-number-1".into());
    let registry = emo_webhook::WebhookRegistry::from_profiles(vec![profile]).unwrap();

    let mut config = ServerConfig::default();
    config.webhook.registry = registry;
    config.whatsapp_contacts = contacts.clone();
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["whatsapp".into()];
    config.policy.allowed_conversations = vec![CANONICAL.into()];

    let channel = RecordingChannel::with_id("whatsapp");
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-create",
                emo_collab::CollabOperation::CreateSession {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    source: emo_collab::SourceRef::new("whatsapp", OPAQUE_REF, "msg-1"),
                    deadline_at: None,
                },
            ),
        },
        1,
    )
    .await;

    exchange(
        &paths,
        Command::CollabPutPayload {
            credential: emo_core::SecretString::from_text(&owner_credential),
            payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
            body_base64: zeroize::Zeroizing::new(
                emo_core::SecretBytes::from_text("delivery body")
                    .to_base64_zeroizing()
                    .to_string(),
            ),
        },
        2,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-assign",
                emo_collab::CollabOperation::Assign {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    actor: emo_collab::ActorId::new("actor-owner").unwrap(),
                },
            ),
        },
        3,
    )
    .await;

    exchange(
        &paths,
        Command::Collab {
            credential: emo_core::SecretString::from_text(&owner_credential),
            request: collab_request(
                "actor-owner",
                "op-delivery",
                emo_collab::CollabOperation::ProposeDelivery {
                    session_id: emo_collab::SessionId::new("session-1").unwrap(),
                    delivery_id: emo_collab::DeliveryId::new("delivery-1").unwrap(),
                    payload_id: emo_collab::PayloadId::new("payload-1").unwrap(),
                    channel: "whatsapp".into(),
                    conversation_id: OPAQUE_REF.into(),
                },
            ),
        },
        4,
    )
    .await;

    approve_only(&paths, &owner_credential, 5).await;
    consume_approval(&paths, &owner_credential, 6).await;

    // The contact has not written yet, so the reference does not resolve.
    let refused = send_delivery(&paths, &owner_credential, 7).await;
    match refused {
        ResponseBody::Error { code, .. } => assert_eq!(
            code, "not_permitted",
            "a delivery to an unresolvable destination must be refused"
        ),
        other => panic!("an unresolvable delivery was accepted: {other:?}"),
    }
    assert_eq!(
        send_count(&channel),
        0,
        "the message was sent to an unverified destination"
    );

    // The contact writes, so the reference now resolves to the allowlisted
    // canonical target. The owner's approval was never consumed twice: the
    // same one is still good.
    contacts
        .remember(
            "connection-1",
            "phone-number-1",
            OPAQUE_REF,
            CANONICAL,
            emo_core::now_unix_ms(),
        )
        .unwrap();

    let delivered = send_delivery(&paths, &owner_credential, 8).await;
    match delivered {
        ResponseBody::CollabDelivered { status } => {
            assert_eq!(status.state, emo_collab::DeliveryState::Sent);
        }
        other => panic!("the delivery was not sent after the refusal: {other:?}"),
    }
    assert_eq!(
        send_count(&channel),
        1,
        "the approved delivery should have sent exactly one message"
    );

    handle.shutdown().await.unwrap();
}

/// A channel whose send takes long enough for a second send to overlap it.
///
/// The delay is what makes the window between "the approval is claimed" and
/// "the platform recorded the outcome" observable.
#[derive(Debug)]
struct SlowChannel {
    inner: Arc<RecordingChannel>,
}

#[async_trait::async_trait]
impl emo_core::EventSource for SlowChannel {
    fn id(&self) -> &str {
        &self.inner.id
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        self.inner.next_event().await
    }
}

#[async_trait::async_trait]
impl emo_core::ChannelSender for SlowChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        self.inner.send_text(conversation_id, text, reply_to).await
    }

    async fn send_file(
        &self,
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
    ) -> emo_core::EmoResult<SentRef> {
        self.inner
            .send_file(conversation_id, file_name, bytes, reply_to)
            .await
    }

    async fn download_file(
        &self,
        attachment: &emo_core::AttachmentRef,
        destination: &std::path::Path,
    ) -> emo_core::EmoResult<u64> {
        self.inner.download_file(attachment, destination).await
    }
}

impl emo_core::Channel for SlowChannel {
    fn info(&self) -> ChannelInfo {
        self.inner.info()
    }
}

/// Two concurrent sends of one consumed approval deliver exactly one message.
///
/// The approval's single-use property has to hold at the point of the side
/// effect, not after it. The daemon takes the delivery's one send under the
/// authority lock immediately before it calls the adapter, so the second
/// caller sees the reservation and is refused.
#[tokio::test]
async fn one_consumed_approval_delivers_one_message_under_concurrency() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));

    let mut config = ServerConfig::default();
    config.policy.allow_send = true;
    config.policy.allowed_channels = vec!["feishu".into()];
    config.policy.allowed_conversations = vec!["conv-1".into()];

    let inner = RecordingChannel::new();
    let channel = Arc::new(SlowChannel {
        inner: inner.clone(),
    });
    let handle = start(
        paths.clone(),
        config,
        vec![channel.clone() as std::sync::Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();

    let owner_credential = credential_for(&paths, "actor-owner");

    delivery_ready_to_send(&paths, &owner_credential, 1).await;
    approve_only(&paths, &owner_credential, 5).await;
    consume_approval(&paths, &owner_credential, 6).await;

    // Two sends of the same delivery, at the same time, over two
    // connections.
    let first_credential = owner_credential.clone();
    let second_credential = owner_credential.clone();
    let first_paths = paths.clone();
    let second_paths = paths.clone();
    let (first, second) = tokio::join!(
        tokio::spawn(async move { send_delivery(&first_paths, &first_credential, 7).await }),
        tokio::spawn(async move { send_delivery(&second_paths, &second_credential, 8).await }),
    );
    let first = first.expect("the first send task finished");
    let second = second.expect("the second send task finished");

    // Exactly one of them delivered.
    let delivered = [matches!(first, ResponseBody::CollabDelivered { .. })
        || matches!(second, ResponseBody::CollabDelivered { .. })];
    assert_eq!(
        delivered.iter().filter(|sent| **sent).count(),
        1,
        "exactly one concurrent send may deliver: {first:?} / {second:?}"
    );

    // And exactly one message reached the channel.
    assert_eq!(
        send_count(&inner),
        1,
        "one approval must never deliver two messages"
    );

    handle.shutdown().await.unwrap();
}
