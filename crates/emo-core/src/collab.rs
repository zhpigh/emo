use std::collections::{BTreeMap, HashMap};

use emo_proto::{Actor, ActorKind, Handoff, MessageView, Session, SessionState, Visibility};
use zeroize::Zeroizing;

use crate::CoreError;
use crate::ring::RingEntry;
use crate::security::{canonical_target, generate_hex_token};

/// Stage 2 session authority, server-side visibility projection, and atomic
/// AI-to-AI handoff engine.
#[derive(Default)]
pub struct CollabEngine {
    sessions: HashMap<String, Session>,
    /// Transient in-memory handoff notes (never written to disk, wiped on resolve).
    handoff_notes: HashMap<String, Zeroizing<String>>,
}

impl CollabEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_session(
        &mut self,
        owner: &Actor,
        channel: &str,
        conversation_id: &str,
        assigned_actor: Option<String>,
        assigned_visibility: Option<Visibility>,
        now_ms: i64,
    ) -> Result<Session, CoreError> {
        let channel = canonical_target(channel)?;
        let conversation_id = canonical_target(conversation_id)?;

        let session_id = format!("sess_{}", generate_hex_token(12));
        let mut actor_visibility = BTreeMap::new();
        actor_visibility.insert(owner.id.clone(), Visibility::SourceBody);

        let assigned_actor_id = match assigned_actor {
            Some(actor_id) => {
                let actor_id = canonical_target(&actor_id)?;
                let vis = assigned_visibility.unwrap_or(Visibility::SourceBody);
                actor_visibility.insert(actor_id.clone(), vis);
                Some(actor_id)
            }
            None => None,
        };

        let session = Session {
            session_id: session_id.clone(),
            channel,
            conversation_id,
            owner_actor_id: owner.id.clone(),
            assigned_actor_id,
            state: SessionState::Active,
            revision: 1,
            actor_visibility,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            last_handoff: None,
        };
        self.sessions.insert(session_id, session.clone());
        Ok(session)
    }

    pub fn assign_session(
        &mut self,
        caller: &Actor,
        session_id: &str,
        actor_id: &str,
        visibility: Visibility,
        now_ms: i64,
    ) -> Result<Session, CoreError> {
        if caller.kind != ActorKind::Human {
            return Err(CoreError::Forbidden);
        }
        let actor_id = canonical_target(actor_id)?;
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or(CoreError::SessionNotFound)?;
        if session.state == SessionState::Resolved {
            return Err(CoreError::InvalidTransition);
        }
        session.assigned_actor_id = Some(actor_id.clone());
        session.actor_visibility.insert(actor_id, visibility);
        session.revision += 1;
        session.updated_at_ms = now_ms;
        Ok(session.clone())
    }

    /// Atomic AI-to-AI (or human-directed) session handoff.
    /// Transfers `assigned_actor_id` to `to_actor`, grants `target_visibility`,
    /// demotes previous agent actor to `Metadata`, and bumps `revision`.
    #[allow(clippy::too_many_arguments)]
    pub fn handoff_session(
        &mut self,
        caller: &Actor,
        session_id: &str,
        to_actor: &str,
        target_visibility: Option<Visibility>,
        expected_revision: Option<u64>,
        note: Option<String>,
        now_ms: i64,
    ) -> Result<(Session, Handoff), CoreError> {
        let to_actor = canonical_target(to_actor)?;
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or(CoreError::SessionNotFound)?;

        if session.state == SessionState::Resolved {
            return Err(CoreError::InvalidTransition);
        }
        if let Some(expected) = expected_revision
            && session.revision != expected
        {
            return Err(CoreError::RevisionConflict);
        }

        let authorized = caller.kind == ActorKind::Human
            || session.assigned_actor_id.as_deref() == Some(caller.id.as_str());
        if !authorized {
            return Err(CoreError::Forbidden);
        }

        let from_actor = session
            .assigned_actor_id
            .clone()
            .unwrap_or_else(|| caller.id.clone());
        let from_revision = session.revision;
        let vis = target_visibility.unwrap_or(Visibility::SourceBody);

        // Demote previous non-owner agent so visibility strictly follows ownership.
        if from_actor != session.owner_actor_id && from_actor != to_actor {
            session
                .actor_visibility
                .insert(from_actor.clone(), Visibility::Metadata);
        }

        session.assigned_actor_id = Some(to_actor.clone());
        session.actor_visibility.insert(to_actor.clone(), vis);
        session.state = SessionState::Active;
        session.revision += 1;
        session.updated_at_ms = now_ms;

        let handoff = Handoff {
            handoff_id: format!("hof_{}", generate_hex_token(12)),
            session_id: session.session_id.clone(),
            from_actor,
            to_actor,
            target_visibility: vis,
            from_revision,
            created_at_ms: now_ms,
            completed_at_ms: Some(now_ms),
        };
        if let Some(note_text) = note {
            self.handoff_notes
                .insert(handoff.handoff_id.clone(), Zeroizing::new(note_text));
        }
        session.last_handoff = Some(handoff.clone());
        Ok((session.clone(), handoff))
    }

    pub fn resolve_session(
        &mut self,
        caller: &Actor,
        session_id: &str,
        now_ms: i64,
    ) -> Result<Session, CoreError> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or(CoreError::SessionNotFound)?;
        let authorized = caller.kind == ActorKind::Human
            || session.assigned_actor_id.as_deref() == Some(caller.id.as_str());
        if !authorized {
            return Err(CoreError::Forbidden);
        }
        if session.state == SessionState::Resolved {
            return Err(CoreError::InvalidTransition);
        }
        if let Some(last) = &session.last_handoff {
            self.handoff_notes.remove(&last.handoff_id);
        }
        session.state = SessionState::Resolved;
        session.revision += 1;
        session.updated_at_ms = now_ms;
        Ok(session.clone())
    }

    pub fn list_sessions(&self, caller: &Actor) -> Vec<Session> {
        let mut sessions: Vec<Session> = self
            .sessions
            .values()
            .filter(|s| {
                caller.kind == ActorKind::Human
                    || s.actor_visibility.contains_key(&caller.id)
                    || s.assigned_actor_id.as_deref() == Some(caller.id.as_str())
            })
            .cloned()
            .collect();
        sessions.sort_by_key(|a| a.created_at_ms);
        sessions
    }

    pub fn get_session(&self, session_id: &str) -> Option<&Session> {
        self.sessions.get(session_id)
    }

    /// Creates or updates an active collaboration session for AI takeover of a conversation
    /// (whether curated or uncurated). Enforces fail-closed ownership:
    /// - Agents may only take over for themselves (`actor_id` omitted or equal to `caller.id`)
    ///   and cannot hijack a session currently assigned to another AI without an atomic handoff.
    /// - Human owner may assign any non-human AI actor to take over any conversation.
    ///
    /// Returns `(session, active_actor_id)`.
    pub fn takeover_conversation(
        &mut self,
        caller: &Actor,
        channel: &str,
        conversation_id: &str,
        actor_id: Option<String>,
        visibility: Option<Visibility>,
        now_ms: i64,
    ) -> Result<(Session, String), CoreError> {
        let channel = canonical_target(channel)?;
        let conversation_id = canonical_target(conversation_id)?;
        let target_actor = match caller.kind {
            ActorKind::Agent => {
                if let Some(req_actor) = actor_id {
                    let req_actor = canonical_target(&req_actor)?;
                    if req_actor != caller.id {
                        return Err(CoreError::Forbidden);
                    }
                    req_actor
                } else {
                    canonical_target(&caller.id)?
                }
            }
            ActorKind::Human => {
                let raw = actor_id.ok_or_else(|| {
                    CoreError::InvalidInput(
                        "actor_id is required when human initiates AI takeover".into(),
                    )
                })?;
                let target = canonical_target(&raw)?;
                if target.eq_ignore_ascii_case("human") {
                    return Err(CoreError::InvalidInput(
                        "takeover actor_id must identify an AI actor, not `human`".into(),
                    ));
                }
                target
            }
        };

        let vis = visibility.unwrap_or(Visibility::SourceBody);

        // Reuse an active session for (channel, conversation_id) if one already exists.
        let existing_id = self
            .sessions
            .values()
            .filter(|s| {
                s.state != SessionState::Resolved
                    && s.channel == channel
                    && s.conversation_id == conversation_id
            })
            .max_by_key(|s| s.updated_at_ms)
            .map(|s| s.session_id.clone());

        if let Some(sid) = existing_id {
            let session = self.sessions.get_mut(&sid).expect("session exists");
            match session.assigned_actor_id.as_deref() {
                Some(current) if current == target_actor => {
                    session
                        .actor_visibility
                        .entry(target_actor.clone())
                        .and_modify(|v| {
                            if vis > *v {
                                *v = vis;
                            }
                        })
                        .or_insert(vis);
                    session.updated_at_ms = now_ms;
                    return Ok((session.clone(), target_actor));
                }
                Some(other) => {
                    if caller.kind != ActorKind::Human {
                        return Err(CoreError::Forbidden);
                    }
                    let prev = other.to_string();
                    if prev != session.owner_actor_id {
                        session.actor_visibility.insert(prev, Visibility::Metadata);
                    }
                    session.assigned_actor_id = Some(target_actor.clone());
                    session.actor_visibility.insert(target_actor.clone(), vis);
                    session.revision += 1;
                    session.updated_at_ms = now_ms;
                    return Ok((session.clone(), target_actor));
                }
                None => {
                    session.assigned_actor_id = Some(target_actor.clone());
                    session.actor_visibility.insert(target_actor.clone(), vis);
                    session.revision += 1;
                    session.updated_at_ms = now_ms;
                    return Ok((session.clone(), target_actor));
                }
            }
        }

        // Create a fresh active session owned by `human` with the AI actor assigned.
        let session_id = format!("sess_{}", generate_hex_token(12));
        let mut actor_visibility = BTreeMap::new();
        actor_visibility.insert("human".to_string(), Visibility::SourceBody);
        actor_visibility.insert(target_actor.clone(), vis);

        let session = Session {
            session_id: session_id.clone(),
            channel,
            conversation_id,
            owner_actor_id: "human".to_string(),
            assigned_actor_id: Some(target_actor.clone()),
            state: SessionState::Active,
            revision: 1,
            actor_visibility,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            last_handoff: None,
        };
        self.sessions.insert(session_id, session.clone());
        Ok((session, target_actor))
    }

    /// Returns the most recently updated active AI actor assigned to `(channel, conversation_id)`.
    pub fn active_ai_actor_for(&self, channel: &str, conversation_id: &str) -> Option<String> {
        self.sessions
            .values()
            .filter(|s| {
                s.state != SessionState::Resolved
                    && s.channel == channel
                    && s.conversation_id == conversation_id
                    && s.assigned_actor_id
                        .as_deref()
                        .is_some_and(|a| !a.eq_ignore_ascii_case("human"))
            })
            .max_by_key(|s| s.updated_at_ms)
            .and_then(|s| s.assigned_actor_id.clone())
    }

    pub fn get_handoff_note(&self, caller: &Actor, handoff_id: &str) -> Option<String> {
        let note = self.handoff_notes.get(handoff_id)?;
        if caller.kind == ActorKind::Human {
            return Some(note.to_string());
        }
        let session = self.sessions.values().find(|s| {
            s.state != SessionState::Resolved
                && s.last_handoff
                    .as_ref()
                    .is_some_and(|h| h.handoff_id == handoff_id)
        })?;
        let vis = session
            .actor_visibility
            .get(&caller.id)
            .copied()
            .unwrap_or(Visibility::Metadata);
        if vis >= Visibility::HandoffPayload {
            Some(note.to_string())
        } else {
            None
        }
    }

    /// Server-side visibility lookup. Fails closed to `Visibility::Metadata`.
    pub fn visibility_for(
        &self,
        actor: &Actor,
        channel: &str,
        conversation_id: &str,
    ) -> Visibility {
        if actor.kind == ActorKind::Human {
            return Visibility::SourceBody;
        }
        let mut best = Visibility::Metadata;
        for session in self.sessions.values() {
            if session.state == SessionState::Resolved {
                continue;
            }
            if session.channel == channel
                && session.conversation_id == conversation_id
                && let Some(&vis) = session.actor_visibility.get(&actor.id)
                && vis > best
            {
                best = vis;
            }
        }
        best
    }

    /// Projects an in-memory `RingEntry` for a specific caller, redacting `text`
    /// to `None` unless the caller holds `Visibility::SourceBody`.
    pub fn project_message(&self, actor: &Actor, entry: &RingEntry) -> MessageView {
        let vis = self.visibility_for(
            actor,
            &entry.envelope.source,
            &entry.envelope.conversation_id,
        );
        MessageView {
            seq: entry.seq,
            envelope: entry.envelope.clone(),
            text: if vis == Visibility::SourceBody {
                Some(entry.text.to_string())
            } else {
                None
            },
        }
    }

    /// Projects an on-demand fetched `MessageView` for a specific caller,
    /// redacting `text` to `None` unless the caller holds `Visibility::SourceBody`.
    pub fn project_message_view(&self, actor: &Actor, mut view: MessageView) -> MessageView {
        let vis = self.visibility_for(actor, &view.envelope.source, &view.envelope.conversation_id);
        if vis != Visibility::SourceBody {
            view.text = None;
        }
        view
    }

    /// Verifies whether an actor is allowed to stage a pending outbound send.
    pub fn authorize_prepare_send(
        &self,
        actor: &Actor,
        channel: &str,
        target: &str,
        session_id: Option<&str>,
    ) -> Result<(), CoreError> {
        if actor.kind == ActorKind::Human {
            return Ok(());
        }
        if let Some(sid) = session_id {
            let session = self.sessions.get(sid).ok_or(CoreError::SessionNotFound)?;
            if session.state == SessionState::Resolved {
                return Err(CoreError::InvalidTransition);
            }
            if session.channel != channel || session.conversation_id != target {
                return Err(CoreError::Forbidden);
            }
            if session.assigned_actor_id.as_deref() == Some(actor.id.as_str()) {
                return Ok(());
            }
            return Err(CoreError::Forbidden);
        }
        let assigned_here = self.sessions.values().any(|s| {
            s.state != SessionState::Resolved
                && s.channel == channel
                && s.conversation_id == target
                && s.assigned_actor_id.as_deref() == Some(actor.id.as_str())
        });
        if assigned_here {
            Ok(())
        } else {
            Err(CoreError::Forbidden)
        }
    }
}

#[cfg(test)]
mod tests {
    use emo_proto::{Envelope, MessageKind};

    use super::*;
    use crate::{ApprovalEngine, RingBuffer};

    #[test]
    fn visibility_and_handoff_and_single_use_approval_invariants() {
        let human = Actor::human();
        let ai_a = Actor::agent("ai-a");
        let ai_b = Actor::agent("ai-b");

        let mut ring = RingBuffer::default();
        let env = Envelope {
            source: "loopback".into(),
            conversation_id: "conv_42".into(),
            message_id: "m1".into(),
            timestamp_ms: 1000,
            sender_hash: "sender_h".into(),
            kind: MessageKind::Text,
            size: 11,
            reply_to: None,
            mentions: vec![],
        };
        let seq = ring.push(env, "secret body".into()).unwrap();
        assert_eq!(seq, 1);

        let mut collab = CollabEngine::new();
        let sess = collab
            .create_session(
                &human,
                "loopback",
                "conv_42",
                Some("ai-a".into()),
                Some(Visibility::SourceBody),
                1000,
            )
            .unwrap();

        let entries = ring.read(Some("loopback"), Some("conv_42"), None, None);
        assert_eq!(
            collab.project_message(&human, entries[0]).text.as_deref(),
            Some("secret body")
        );
        assert_eq!(
            collab.project_message(&ai_a, entries[0]).text.as_deref(),
            Some("secret body")
        );
        assert_eq!(collab.project_message(&ai_b, entries[0]).text, None);
        assert!(
            collab
                .authorize_prepare_send(&ai_b, "loopback", "conv_42", None)
                .is_err()
        );

        // Atomic handoff from AI-A to AI-B
        let (sess2, _hof) = collab
            .handoff_session(
                &ai_a,
                &sess.session_id,
                "ai-b",
                Some(Visibility::SourceBody),
                Some(1),
                Some("context note".into()),
                2000,
            )
            .unwrap();
        assert_eq!(sess2.revision, 2);
        assert_eq!(sess2.assigned_actor_id.as_deref(), Some("ai-b"));
        assert_eq!(
            collab.project_message(&ai_b, entries[0]).text.as_deref(),
            Some("secret body")
        );
        // AI-A was demoted to Metadata after handoff
        assert_eq!(collab.project_message(&ai_a, entries[0]).text, None);
        // AI-B can now prepare a send
        assert!(
            collab
                .authorize_prepare_send(&ai_b, "loopback", "conv_42", Some(&sess.session_id))
                .is_ok()
        );

        // Single-use approval engine
        let mut approvals = ApprovalEngine::new();
        let meta = approvals
            .prepare(
                "loopback",
                "conv_42",
                "reply from ai-b".into(),
                None,
                Some(sess.session_id),
                "ai-b",
                Some(60_000),
                2100,
            )
            .unwrap();

        // Wrong SHA fails closed
        assert_eq!(
            approvals
                .consume_for_send(&meta.approval_id, "human", Some("deadbeef"), 2200)
                .err(),
            Some(CoreError::ApprovalBindingMismatch)
        );
        // Valid approve consumes once
        let consumed = approvals
            .consume_for_send(&meta.approval_id, "human", Some(&meta.body_sha256), 2200)
            .unwrap();
        assert_eq!(consumed.body.as_str(), "reply from ai-b");
        // Replay fails closed
        assert_eq!(
            approvals
                .consume_for_send(&meta.approval_id, "human", None, 2300)
                .err(),
            Some(CoreError::ApprovalReplayed)
        );
    }

    #[test]
    fn expired_approval_fails_closed() {
        let mut approvals = ApprovalEngine::new();
        let meta = approvals
            .prepare(
                "loopback",
                "conv_1",
                "hello".into(),
                None,
                None,
                "human",
                Some(1_000),
                10_000,
            )
            .unwrap();
        assert_eq!(
            approvals
                .consume_for_send(&meta.approval_id, "human", None, 12_000)
                .err(),
            Some(CoreError::ApprovalExpired)
        );
    }

    #[test]
    fn handoff_payload_visibility_redacts_source_body_but_allows_note() {
        let human = Actor::human();
        let ai_a = Actor::agent("ai-a");
        let ai_b = Actor::agent("ai-b");

        let mut ring = RingBuffer::default();
        let env = Envelope {
            source: "loopback".into(),
            conversation_id: "conv_hp".into(),
            message_id: "m1".into(),
            timestamp_ms: 1000,
            sender_hash: "s1".into(),
            kind: MessageKind::Text,
            size: 11,
            reply_to: None,
            mentions: vec![],
        };
        ring.push(env, "source body".into());

        let mut collab = CollabEngine::new();
        let sess = collab
            .create_session(
                &human,
                "loopback",
                "conv_hp",
                Some("ai-a".into()),
                Some(Visibility::SourceBody),
                1000,
            )
            .unwrap();
        let (_, hof) = collab
            .handoff_session(
                &ai_a,
                &sess.session_id,
                "ai-b",
                Some(Visibility::HandoffPayload),
                Some(1),
                Some("sanitized brief".into()),
                2000,
            )
            .unwrap();

        let entries = ring.read(Some("loopback"), Some("conv_hp"), None, None);
        assert_eq!(collab.project_message(&ai_b, entries[0]).text, None);
        assert_eq!(
            collab.get_handoff_note(&ai_b, &hof.handoff_id).as_deref(),
            Some("sanitized brief")
        );
        assert_eq!(collab.get_handoff_note(&ai_a, &hof.handoff_id), None);
    }
}
