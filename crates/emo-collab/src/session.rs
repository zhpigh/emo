//! Deterministic reference model of the local collaboration state machine.
//!
//! This module is pure and offline: it performs no I/O, opens no channel,
//! touches no store, and holds no policy authority. It exists so the
//! transition table, the visibility rules, the compare-and-swap revision
//! check, the single-use owner approval, and the failure semantics can be
//! tested deterministically without a daemon, credentials, or a network.
//!
//! The resident daemon remains the only runtime authority for sessions. The
//! daemon must bind the calling actor to the connection it authenticated and
//! must not trust a caller-supplied actor name; the request envelope carries
//! an actor for transport, and this model re-checks enrollment, revocation,
//! ownership, and visibility on every operation.

use std::collections::{BTreeMap, BTreeSet};

use emo_core::{SecretBytes, hash_bytes};

use crate::{
    ActorId, ActorKind, ApprovalGrant, ApprovalId, CollabError, CollabOperation, CollabRequest,
    CollabResult, DeliveryId, DeliveryState, DeliveryStatus, ExpectedOutput, HandoffFacts,
    HandoffId, HandoffState, OperationId, PayloadId, SessionFacts, SessionId, SessionState,
    Visibility,
};

/// Lifetime of a single owner approval, in milliseconds.
pub const APPROVAL_TTL_MS: i64 = 120_000;

/// Lifetime of a transient payload in memory, in milliseconds.
pub const PAYLOAD_TTL_MS: i64 = 300_000;

/// Lifetime of a proposed handoff, in milliseconds.
pub const HANDOFF_TTL_MS: i64 = 900_000;

#[derive(Debug, Clone)]
struct ActorRecord {
    kind: ActorKind,
    /// The registered Harness adapter id, when the actor is a Harness.
    adapter_id: Option<String>,
    revoked: bool,
}

#[derive(Debug)]
struct PayloadSlot {
    owner: ActorId,
    body: SecretBytes,
    digest: String,
    expires_at: i64,
}

#[derive(Debug)]
struct SourceBodySlot {
    body: SecretBytes,
    expires_at: i64,
}

#[derive(Debug)]
struct SessionRecord {
    facts: SessionFacts,
    /// Transient body of the source message. It exists only in memory and is
    /// never serialized.
    source_body: Option<SourceBodySlot>,
}

#[derive(Debug)]
struct HandoffRecord {
    facts: HandoffFacts,
    payload_id: PayloadId,
    /// Transient result body returned by the target actor.
    result_payload: Option<PayloadId>,
}

#[derive(Debug)]
struct DeliveryRecord {
    session_id: SessionId,
    status: DeliveryStatus,
    payload_id: PayloadId,
    /// Id of the owner approval that authorizes exactly this delivery.
    approval_id: Option<ApprovalId>,
    /// True while the one send this delivery's approval authorizes is on its
    /// way to the platform.
    ///
    /// A consumed approval authorizes exactly one send. The reservation is
    /// taken at the gate, before the adapter is called, because the check
    /// that records the outcome runs after the side effect and cannot undo
    /// it.
    send_in_flight: bool,
}

/// The proof that one delivery may be handed to a channel adapter now.
///
/// This is the whole authorization for a send, and it is deliberately a
/// single value rather than a set of fields the caller has to re-derive: the
/// caller must not be able to check "approved" and forget "consumed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendAuthorization {
    /// The channel the delivery must be sent to.
    pub channel: String,
    /// The conversation the delivery must be sent to.
    pub conversation_id: String,
    /// The id of the owner approval that authorized this send.
    pub approval_id: ApprovalId,
    /// The digest the approved body must still have.
    pub body_digest: String,
}

/// The deterministic in-memory collaboration authority.
///
/// The clock is always passed in by the caller so tests are deterministic and
/// never depend on wall-clock time.
#[derive(Debug, Default)]
pub struct CollabAuthority {
    actors: BTreeMap<ActorId, ActorRecord>,
    sessions: BTreeMap<SessionId, SessionRecord>,
    handoffs: BTreeMap<HandoffId, HandoffRecord>,
    payloads: BTreeMap<PayloadId, PayloadSlot>,
    used_payload_ids: BTreeSet<PayloadId>,
    deliveries: BTreeMap<DeliveryId, DeliveryRecord>,
    grants: BTreeMap<ApprovalId, ApprovalGrant>,
    /// Applied operations, mapped to the operation digest and the result, so
    /// a replayed operation id is idempotent and a reused id with a
    /// different operation is rejected.
    applied_operations: BTreeMap<OperationId, (String, CollabResult)>,
    approval_counter: u64,
}

impl CollabAuthority {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bootstrap the owner identity for a fresh local runtime. This is the
    /// only enrollment operation that does not already require an enrolled
    /// owner; subsequent enrollments require this actor and an active owner.
    pub fn bootstrap_owner(&mut self, owner: ActorId) -> Result<(), CollabError> {
        if !self.actors.is_empty() {
            return Err(CollabError::InvalidInput(
                "the owner is already bootstrapped".into(),
            ));
        }
        self.actors.insert(
            owner,
            ActorRecord {
                kind: ActorKind::HumanOwner,
                adapter_id: None,
                revoked: false,
            },
        );
        Ok(())
    }

    /// Return the registered Harness adapter id for diagnostics and identity
    /// binding. It is metadata only and never grants permission.
    pub fn actor_adapter_id(&self, actor: &ActorId) -> Result<Option<&str>, CollabError> {
        let record = self
            .actors
            .get(actor)
            .ok_or(CollabError::ActorNotEnrolled)?;
        Ok(record.adapter_id.as_deref())
    }

    /// Enroll a local actor. Only the owner may enroll an actor, and an actor
    /// can never enroll itself: enrollment is an owner decision that is
    /// recorded in memory only.
    pub fn enroll_actor(
        &mut self,
        owner: &ActorId,
        actor: ActorId,
        kind: ActorKind,
        adapter_id: Option<&str>,
    ) -> Result<(), CollabError> {
        self.require_owner(owner)?;
        self.require_active(owner)?;
        if kind == ActorKind::HumanOwner {
            return Err(CollabError::InvalidInput(
                "human owner must be bootstrapped".into(),
            ));
        }
        if self.actors.contains_key(&actor) {
            return Err(CollabError::InvalidInput(
                "actor is already enrolled".into(),
            ));
        }
        self.actors.insert(
            actor,
            ActorRecord {
                kind,
                adapter_id: adapter_id.map(str::to_owned),
                revoked: false,
            },
        );
        Ok(())
    }

    /// Revoke an actor. A revoked actor can no longer act, and the daemon
    /// must not act on its behalf either.
    pub fn revoke_actor(&mut self, owner: &ActorId, actor: &ActorId) -> Result<(), CollabError> {
        self.require_owner(owner)?;
        self.require_active(owner)?;
        if owner == actor {
            return Err(CollabError::InvalidInput(
                "the owner cannot revoke itself".into(),
            ));
        }
        let record = self
            .actors
            .get_mut(actor)
            .ok_or(CollabError::ActorNotEnrolled)?;
        record.revoked = true;

        let revoked_payloads: Vec<PayloadId> = self
            .payloads
            .iter()
            .filter(|(_, payload)| &payload.owner == actor)
            .map(|(payload_id, _)| payload_id.clone())
            .chain(
                self.handoffs
                    .values()
                    .filter(|handoff| {
                        handoff.facts.from_actor == *actor || handoff.facts.to_actor == *actor
                    })
                    .map(|handoff| handoff.payload_id.clone()),
            )
            .chain(
                self.handoffs
                    .values()
                    .filter(|handoff| {
                        handoff.facts.from_actor == *actor || handoff.facts.to_actor == *actor
                    })
                    .filter_map(|handoff| handoff.result_payload.clone()),
            )
            .collect();
        for payload_id in revoked_payloads {
            self.payloads.remove(&payload_id);
        }
        let affected_sessions: BTreeSet<SessionId> = self
            .handoffs
            .values()
            .filter(|handoff| {
                handoff.facts.from_actor == *actor || handoff.facts.to_actor == *actor
            })
            .map(|handoff| handoff.facts.session_id.clone())
            .collect();
        for session_id in affected_sessions {
            self.invalidate_open_handoffs(&session_id, HandoffState::Cancelled);
        }
        Ok(())
    }

    /// Store a transient payload in memory. The body never becomes part of a
    /// serializable value and is dropped when the TTL passes or the runtime
    /// restarts.
    pub fn put_payload(
        &mut self,
        actor: &ActorId,
        payload_id: PayloadId,
        body: SecretBytes,
        now: i64,
    ) -> Result<(), CollabError> {
        self.require_active(actor)?;
        self.expire_due(now);
        if self.used_payload_ids.contains(&payload_id) {
            return Err(CollabError::InvalidInput("payload id already used".into()));
        }
        let digest = hash_bytes(body.as_bytes());
        self.used_payload_ids.insert(payload_id.clone());
        self.payloads.insert(
            payload_id,
            PayloadSlot {
                owner: actor.clone(),
                body,
                digest,
                expires_at: now.saturating_add(PAYLOAD_TTL_MS),
            },
        );
        Ok(())
    }

    /// Apply one operation.
    pub fn execute(
        &mut self,
        request: &CollabRequest,
        now: i64,
    ) -> Result<CollabResult, CollabError> {
        if request.contract != crate::COLLAB_CONTRACT_VERSION {
            return Err(CollabError::UnsupportedContract);
        }
        self.require_active(&request.actor)?;
        self.expire_due(now);
        let digest = operation_digest(request);
        if let Some((previous, result)) = self.applied_operations.get(&request.operation_id) {
            if previous == &digest {
                // The same operation id with the same payload is idempotent.
                return Ok(result.clone());
            }
            return Err(CollabError::OperationIdReused);
        }
        let result = self.apply(
            &request.actor,
            &request.operation,
            request.expected_revision,
            now,
        )?;
        self.applied_operations
            .insert(request.operation_id.clone(), (digest, result.clone()));
        Ok(result)
    }

    /// Sessions whose deadline passed move to the expired state. A returned
    /// list is metadata only.
    pub fn expire_due(&mut self, now: i64) -> Vec<SessionId> {
        let mut expired = Vec::new();
        for (id, record) in &mut self.sessions {
            let source_body_expired = record
                .source_body
                .as_ref()
                .is_some_and(|source_body| now >= source_body.expires_at);
            if source_body_expired || record.facts.state.terminal() {
                record.source_body = None;
            }
            if record.facts.state.terminal() {
                continue;
            }
            let due = record
                .facts
                .deadline_at
                .is_some_and(|deadline| now >= deadline);
            if due {
                record.facts.state = SessionState::Expired;
                record.source_body = None;
                record.facts.revision += 1;
                record.facts.updated_at = now;
                expired.push(id.clone());
            }
        }
        for session_id in &expired {
            self.invalidate_open_handoffs(session_id, HandoffState::Expired);
        }
        let expired_payloads: Vec<PayloadId> = self
            .payloads
            .iter()
            .filter(|(_, slot)| now >= slot.expires_at)
            .map(|(payload_id, _)| payload_id.clone())
            .collect();
        for payload_id in expired_payloads {
            self.payloads.remove(&payload_id);
        }
        let mut expired_handoff_payloads = Vec::new();
        for handoff in self.handoffs.values_mut() {
            if matches!(
                handoff.facts.state,
                HandoffState::Proposed | HandoffState::Accepted
            ) && now >= handoff.facts.expires_at
            {
                handoff.facts.state = HandoffState::Expired;
                handoff.facts.revision += 1;
                expired_handoff_payloads.push(handoff.payload_id.clone());
                if let Some(result_payload) = &handoff.result_payload {
                    expired_handoff_payloads.push(result_payload.clone());
                }
            }
        }
        for payload_id in expired_handoff_payloads {
            self.payloads.remove(&payload_id);
        }
        expired
    }

    /// Drop every transient value, as a daemon restart does. Session and
    /// handoff metadata survive; bodies, payloads, owner approvals, and the
    /// in-memory idempotency table do not.
    pub fn restart(&mut self) {
        self.payloads.clear();
        self.grants.clear();
        self.applied_operations.clear();
        for session in self.sessions.values_mut() {
            session.source_body = None;
        }
        for delivery in self.deliveries.values_mut() {
            delivery.approval_id = None;
            // A send that was in flight when the daemon stopped has an
            // unknown outcome, and a restart drops the approval that
            // authorized it, so no send is in flight any more.
            delivery.send_in_flight = false;
            if delivery.status.state == DeliveryState::Approved {
                delivery.status.state = DeliveryState::Proposed;
            }
        }
        let delivery_statuses: BTreeMap<DeliveryId, DeliveryStatus> = self
            .deliveries
            .values()
            .map(|delivery| (delivery.status.delivery_id.clone(), delivery.status.clone()))
            .collect();
        for session in self.sessions.values_mut() {
            if let Some(status) = &session.facts.delivery
                && let Some(updated) = delivery_statuses.get(&status.delivery_id)
            {
                session.facts.delivery = Some(updated.clone());
            }
        }
        for handoff in self.handoffs.values_mut() {
            handoff.result_payload = None;
        }
    }

    pub fn session(&self, session_id: &SessionId) -> Option<&SessionFacts> {
        self.sessions.get(session_id).map(|record| &record.facts)
    }

    /// The bootstrapped local owner, if one has been bootstrapped.
    ///
    /// A runtime has exactly one owner for its lifetime. The owner is the
    /// only actor that may enroll actors, approve an external delivery, or
    /// resolve a session.
    pub fn owner_actor(&self) -> Option<ActorId> {
        self.actors
            .iter()
            .find(|(_, record)| record.kind == ActorKind::HumanOwner && !record.revoked)
            .map(|(actor, _)| actor.clone())
    }

    /// Prove an actor is enrolled and not revoked.
    ///
    /// The daemon uses this to bind a request to an authenticated identity
    /// before it runs an operation on that identity's behalf.
    pub fn is_active(&self, actor: &ActorId) -> bool {
        self.actors.get(actor).is_some_and(|record| !record.revoked)
    }

    /// Every session this actor may observe, as metadata only.
    ///
    /// The list is filtered by the same visibility rules the reference model
    /// applies to a read, so an actor never learns a session it may not see.
    pub fn sessions_for(&self, actor: &ActorId) -> Vec<SessionFacts> {
        if !self.is_active(actor) {
            return Vec::new();
        }
        let mut sessions: Vec<SessionFacts> = self
            .sessions
            .values()
            .filter(|record| {
                self.visibility(actor, &record.facts.session_id)
                    .is_ok_and(|visibility| {
                        visibility != Visibility::Metadata || {
                            // A participant sees metadata only, so it is still
                            // visible. An actor with no relationship at all sees
                            // nothing, which `visibility` reports as `Metadata`
                            // too, so the relationship is checked explicitly.
                            let facts = &record.facts;
                            &facts.owner == actor
                                || facts.assignee.as_ref() == Some(actor)
                                || facts.participants.contains(actor)
                                || self.handoffs.values().any(|handoff| {
                                    handoff.facts.session_id == facts.session_id
                                        && &handoff.facts.to_actor == actor
                                })
                        }
                    })
            })
            .map(|record| record.facts.clone())
            .collect();
        sessions.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        sessions
    }

    pub fn handoff(&self, handoff_id: &HandoffId) -> Option<&HandoffFacts> {
        self.handoffs.get(handoff_id).map(|record| &record.facts)
    }

    pub fn delivery(&self, delivery_id: &DeliveryId) -> Option<&DeliveryStatus> {
        self.deliveries
            .get(delivery_id)
            .map(|record| &record.status)
    }

    /// The transient payload a delivery carries.
    ///
    /// The payload id is a reference, not a body: the caller still has to read
    /// the body itself, and the read re-checks the TTL and the memory state.
    pub fn delivery_payload_id(&self, delivery_id: &DeliveryId) -> Option<PayloadId> {
        self.deliveries
            .get(delivery_id)
            .map(|record| record.payload_id.clone())
    }

    /// Authorize one delivery to be handed to a channel adapter.
    ///
    /// This is the single gate in front of a send, and it is deliberately
    /// closed: a delivery may be sent only when **all** of the following hold
    /// at the moment of the call.
    ///
    /// - The delivery exists and belongs to this session.
    /// - The delivery is in the `Approved` state and no send is already in
    ///   flight for it.
    /// - It carries an owner approval that the owner **consumed**. An
    ///   approval that was granted but never consumed is not an
    ///   authorization: the owner has not yet committed to this one send.
    /// - That approval has not outlived its TTL.
    /// - The body the delivery would carry still has the digest the approval
    ///   is bound to.
    ///
    /// The last two checks are here, not in the record path, because the
    /// record path runs **after** the adapter has already been called. A
    /// check that only runs after the send is not a gate on the send.
    ///
    /// The returned value carries the destination and the bound digest, so
    /// the caller can verify the body it is about to send against the same
    /// digest the owner approved, without re-deriving the grant.
    ///
    /// This check does not reserve anything. The caller uses it to fail fast
    /// on the authorization question, and then calls [`Self::claim_send`]
    /// immediately before the adapter is called.
    pub fn authorize_send(
        &mut self,
        actor: &ActorId,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
        now: i64,
    ) -> Result<SendAuthorization, CollabError> {
        self.expire_due(now);
        self.verify_send(actor, session_id, delivery_id, now)
    }

    /// Take the one send a delivery's approval authorizes.
    ///
    /// This re-runs every check [`Self::authorize_send`] runs and then
    /// reserves the delivery's single send. The reservation is what enforces
    /// the approval's single-use property at the point of the side effect:
    /// two callers that race here produce one authorized send and one
    /// refusal, not two delivered messages.
    ///
    /// The reservation is separate from the check so that a refusal that
    /// happens *before* the platform is touched — a destination that is not
    /// allowlisted, a size that is too large — does not burn the owner's
    /// one approval. The caller takes the reservation as the last step
    /// before the adapter call, so nothing can fail between the reservation
    /// and the send.
    pub fn claim_send(
        &mut self,
        actor: &ActorId,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
        now: i64,
    ) -> Result<SendAuthorization, CollabError> {
        self.expire_due(now);
        let authorization = self.verify_send(actor, session_id, delivery_id, now)?;
        if let Some(record) = self.deliveries.get_mut(delivery_id) {
            record.send_in_flight = true;
        }
        Ok(authorization)
    }

    /// Every check that stands between a delivery and the platform.
    ///
    /// Both [`Self::authorize_send`] and [`Self::claim_send`] run exactly
    /// these checks, so a caller cannot get one without the other.
    fn verify_send(
        &mut self,
        actor: &ActorId,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
        now: i64,
    ) -> Result<SendAuthorization, CollabError> {
        self.require_active(actor)?;
        // Only the owner may send: only the owner can approve a delivery, so
        // an approval-bound send is an owner action.
        self.require_owner(actor)?;
        let record = self
            .deliveries
            .get(delivery_id)
            .ok_or(CollabError::SessionNotFound)?;
        if &record.session_id != session_id {
            return Err(CollabError::SessionNotFound);
        }
        let approval_id = record
            .approval_id
            .clone()
            .ok_or(CollabError::ApprovalRequired)?;
        let grant = self
            .grants
            .get(&approval_id)
            .ok_or(CollabError::ApprovalRequired)?;
        if !grant.consumed {
            // The owner approved the delivery but never consumed the
            // approval. The delivery is not authorized to be sent.
            //
            // This is the check the delivery state cannot make on its own:
            // "approved" is not "consumed", and the two are different
            // decisions by the owner.
            return Err(CollabError::ApprovalRequired);
        }
        if record.send_in_flight {
            // The one send this approval authorizes is already on its way.
            return Err(CollabError::ApprovalReplayed);
        }
        if record.status.state != DeliveryState::Approved {
            // The delivery already reached an outcome, so its one authorized
            // send is spent. A consumed approval never authorizes a second
            // send.
            if matches!(
                record.status.state,
                DeliveryState::Sent | DeliveryState::Rejected | DeliveryState::Unknown
            ) {
                return Err(CollabError::ApprovalReplayed);
            }
            return Err(CollabError::ApprovalRequired);
        }
        if now >= grant.expires_at {
            return Err(CollabError::ApprovalExpired);
        }
        // The body that would be sent must still be the body the owner
        // approved. A swapped body is refused here, before the adapter is
        // called.
        let payload_id = record.payload_id.clone();
        if self.payload_digest(&payload_id, now)? != grant.body_digest {
            return Err(CollabError::ApprovalBindingMismatch);
        }
        Ok(SendAuthorization {
            channel: record.status.channel.clone(),
            conversation_id: record.status.conversation_id.clone(),
            approval_id,
            body_digest: grant.body_digest.clone(),
        })
    }

    /// Read one transient payload body owned by an actor.
    ///
    /// The actor must own the payload: a Harness cannot read another actor's
    /// payload, even by guessing its id.
    pub fn read_payload_body(
        &mut self,
        actor: &ActorId,
        payload_id: &PayloadId,
        now: i64,
    ) -> Result<SecretBytes, CollabError> {
        self.expire_due(now);
        self.require_active(actor)?;
        let slot = self
            .payloads
            .get(payload_id)
            .ok_or(CollabError::InputUnavailable)?;
        if &slot.owner != actor {
            return Err(CollabError::VisibilityDenied);
        }
        if now >= slot.expires_at {
            return Err(CollabError::InputUnavailable);
        }
        Ok(slot.body.clone())
    }

    pub fn approval(&self, approval_id: &ApprovalId) -> Option<&ApprovalGrant> {
        self.grants.get(approval_id)
    }

    /// The visibility an actor currently has for a session.
    pub fn visibility(
        &self,
        actor: &ActorId,
        session_id: &SessionId,
    ) -> Result<Visibility, CollabError> {
        self.require_active(actor)?;
        let record = self
            .sessions
            .get(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        let facts = &record.facts;
        if &facts.owner == actor {
            return Ok(Visibility::SourceBody);
        }
        if facts.assignee.as_ref() == Some(actor) {
            return Ok(Visibility::SourceBody);
        }
        if facts.participants.contains(actor) {
            return Ok(Visibility::Metadata);
        }
        let accepted = self.handoffs.values().any(|handoff| {
            handoff.facts.session_id == *session_id
                && &handoff.facts.to_actor == actor
                && handoff.facts.state == HandoffState::Accepted
        });
        if accepted {
            return Ok(Visibility::HandoffPayload);
        }
        Ok(Visibility::Metadata)
    }

    /// Read the transient body of the session's source message. The read is
    /// re-checked against the current visibility and the current memory
    /// state, so an evicted or restarted body fails closed.
    pub fn read_source_body(
        &mut self,
        actor: &ActorId,
        session_id: &SessionId,
        now: i64,
    ) -> Result<SecretBytes, CollabError> {
        self.expire_due(now);
        let visibility = self.visibility(actor, session_id)?;
        if visibility != Visibility::SourceBody {
            return Err(CollabError::VisibilityDenied);
        }
        self.require_session_active(session_id)?;
        let record = self
            .sessions
            .get(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        let body = record
            .source_body
            .as_ref()
            .ok_or(CollabError::InputUnavailable)?;
        Ok(body.body.clone())
    }

    /// Read the payload of an accepted handoff. Only the addressed actor may
    /// read it, and only after the handoff was accepted.
    pub fn read_handoff_payload(
        &mut self,
        actor: &ActorId,
        session_id: &SessionId,
        handoff_id: &HandoffId,
        now: i64,
    ) -> Result<SecretBytes, CollabError> {
        self.expire_due(now);
        self.require_active(actor)?;
        self.require_session_active(session_id)?;
        let handoff = self
            .handoffs
            .get(handoff_id)
            .ok_or(CollabError::HandoffNotFound)?;
        if &handoff.facts.session_id != session_id {
            return Err(CollabError::HandoffNotFound);
        }
        if &handoff.facts.to_actor != actor {
            return Err(CollabError::HandoffNotTarget);
        }
        if handoff.facts.state == HandoffState::Expired {
            return Err(CollabError::HandoffExpired);
        }
        if handoff.facts.state != HandoffState::Accepted {
            return Err(CollabError::InvalidTransition);
        }
        let slot = self
            .payloads
            .get(&handoff.payload_id)
            .ok_or(CollabError::InputUnavailable)?;
        if now >= slot.expires_at {
            return Err(CollabError::InputUnavailable);
        }
        Ok(slot.body.clone())
    }

    /// Read a returned handoff result for the session owner. The result body is
    /// transient and can be copied into a fresh owner payload for delivery.
    pub fn read_handoff_result_payload(
        &mut self,
        owner: &ActorId,
        session_id: &SessionId,
        handoff_id: &HandoffId,
        now: i64,
    ) -> Result<SecretBytes, CollabError> {
        self.expire_due(now);
        self.require_active(owner)?;
        self.require_session_active(session_id)?;
        let session = self
            .sessions
            .get(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        if &session.facts.owner != owner {
            return Err(CollabError::VisibilityDenied);
        }
        let handoff = self
            .handoffs
            .get(handoff_id)
            .ok_or(CollabError::HandoffNotFound)?;
        if &handoff.facts.session_id != session_id {
            return Err(CollabError::HandoffNotFound);
        }
        if handoff.facts.state != HandoffState::Returned {
            return Err(CollabError::InvalidTransition);
        }
        let payload_id = handoff
            .result_payload
            .as_ref()
            .ok_or(CollabError::InputUnavailable)?;
        let slot = self
            .payloads
            .get(payload_id)
            .ok_or(CollabError::InputUnavailable)?;
        if now >= slot.expires_at {
            return Err(CollabError::InputUnavailable);
        }
        Ok(slot.body.clone())
    }

    fn apply(
        &mut self,
        actor: &ActorId,
        operation: &CollabOperation,
        expected_revision: Option<u64>,
        now: i64,
    ) -> Result<CollabResult, CollabError> {
        match operation {
            CollabOperation::CreateSession {
                session_id,
                source,
                deadline_at,
            } => {
                self.require_owner(actor)?;
                source.validate()?;
                if deadline_at.is_some_and(|deadline| now >= deadline) {
                    return Err(CollabError::InvalidInput(
                        "session deadline must be in the future".into(),
                    ));
                }
                if self.sessions.contains_key(session_id) {
                    return Err(CollabError::InvalidInput("session already exists".into()));
                }
                let facts = SessionFacts {
                    session_id: session_id.clone(),
                    source: source.clone(),
                    owner: actor.clone(),
                    assignee: None,
                    participants: Vec::new(),
                    state: SessionState::Proposed,
                    revision: 1,
                    created_at: now,
                    updated_at: now,
                    deadline_at: *deadline_at,
                    last_handoff: None,
                    delivery: None,
                };
                self.sessions.insert(
                    session_id.clone(),
                    SessionRecord {
                        facts,
                        source_body: None,
                    },
                );
                Ok(self.session_result(session_id, actor))
            }
            CollabOperation::Assign {
                session_id,
                actor: target,
            } => {
                self.require_owner(actor)?;
                self.require_active(target)?;
                self.require_session_active(session_id)?;
                {
                    let record = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, record.facts.revision)?;
                    if !matches!(
                        record.facts.state,
                        SessionState::Proposed | SessionState::Assigned
                    ) {
                        return Err(CollabError::InvalidTransition);
                    }
                    record.facts.assignee = Some(target.clone());
                    record.facts.state = SessionState::Assigned;
                    record.facts.revision += 1;
                    record.facts.updated_at = now;
                }
                Ok(self.session_result(session_id, actor))
            }
            CollabOperation::AddParticipant {
                session_id,
                actor: target,
            } => {
                self.require_owner(actor)?;
                self.require_active(target)?;
                self.require_session_active(session_id)?;
                {
                    let record = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, record.facts.revision)?;
                    if record.facts.state.terminal() {
                        return Err(CollabError::InvalidTransition);
                    }
                    if !record.facts.participants.contains(target) {
                        record.facts.participants.push(target.clone());
                        record.facts.revision += 1;
                        record.facts.updated_at = now;
                    }
                }
                Ok(self.session_result(session_id, actor))
            }
            CollabOperation::ProposeHandoff {
                session_id,
                handoff_id,
                to_actor,
                payload_id,
                deadline_at,
            } => {
                self.require_active(to_actor)?;
                self.require_session_active(session_id)?;
                self.require_payload_owner(actor, payload_id, now)?;
                if self.handoffs.contains_key(handoff_id) {
                    return Err(CollabError::InvalidInput("handoff already exists".into()));
                }
                let source = {
                    let record = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, record.facts.revision)?;
                    if record.facts.state != SessionState::Assigned {
                        return Err(CollabError::InvalidTransition);
                    }
                    if record.facts.assignee.as_ref() != Some(actor) {
                        return Err(CollabError::VisibilityDenied);
                    }
                    record.facts.source.clone()
                };
                let expires_at = deadline_at
                    .map_or(now.saturating_add(HANDOFF_TTL_MS), |deadline| {
                        deadline.min(now.saturating_add(HANDOFF_TTL_MS))
                    });
                if expires_at <= now {
                    return Err(CollabError::InvalidInput(
                        "handoff deadline must be in the future".into(),
                    ));
                }
                let facts = HandoffFacts {
                    handoff_id: handoff_id.clone(),
                    session_id: session_id.clone(),
                    from_actor: actor.clone(),
                    to_actor: to_actor.clone(),
                    source_refs: vec![source],
                    expected_output: ExpectedOutput::Text,
                    deadline_at: deadline_at.map(|deadline| deadline.min(expires_at)),
                    created_at: now,
                    expires_at,
                    state: HandoffState::Proposed,
                    revision: 1,
                };
                self.handoffs.insert(
                    handoff_id.clone(),
                    HandoffRecord {
                        facts,
                        payload_id: payload_id.clone(),
                        result_payload: None,
                    },
                );
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.last_handoff = Some(handoff_id.clone());
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Handoff {
                    facts: self
                        .handoffs
                        .get(handoff_id)
                        .expect("handoff was inserted")
                        .facts
                        .clone(),
                })
            }
            CollabOperation::AcceptHandoff {
                session_id,
                handoff_id,
            } => {
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                let facts = {
                    let handoff = self.handoff_mut(session_id, handoff_id)?;
                    if &handoff.facts.to_actor != actor {
                        return Err(CollabError::HandoffNotTarget);
                    }
                    if handoff.facts.state == HandoffState::Expired {
                        return Err(CollabError::HandoffExpired);
                    }
                    if handoff.facts.state != HandoffState::Proposed {
                        return Err(CollabError::InvalidTransition);
                    }
                    if now >= handoff.facts.expires_at {
                        handoff.facts.state = HandoffState::Expired;
                        return Err(CollabError::HandoffExpired);
                    }
                    handoff.facts.state = HandoffState::Accepted;
                    handoff.facts.revision += 1;
                    handoff.facts.clone()
                };
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Handoff { facts })
            }
            CollabOperation::ReturnHandoff {
                session_id,
                handoff_id,
                payload_id,
            } => {
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                {
                    let handoff = self
                        .handoffs
                        .get(handoff_id)
                        .ok_or(CollabError::HandoffNotFound)?;
                    if &handoff.facts.session_id != session_id {
                        return Err(CollabError::HandoffNotFound);
                    }
                    if &handoff.facts.to_actor != actor {
                        return Err(CollabError::HandoffNotTarget);
                    }
                    if handoff.facts.state == HandoffState::Expired {
                        return Err(CollabError::HandoffExpired);
                    }
                    if handoff.facts.state != HandoffState::Accepted {
                        return Err(CollabError::InvalidTransition);
                    }
                }
                self.require_payload_owner(actor, payload_id, now)?;
                {
                    let handoff = self.handoff_mut(session_id, handoff_id)?;
                    handoff.facts.state = HandoffState::Returned;
                    handoff.facts.revision += 1;
                    handoff.result_payload = Some(payload_id.clone());
                }
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.state = SessionState::AwaitingApproval;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Handoff {
                    facts: self
                        .handoffs
                        .get(handoff_id)
                        .expect("handoff exists")
                        .facts
                        .clone(),
                })
            }
            CollabOperation::DeclineHandoff {
                session_id,
                handoff_id,
            } => {
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                let facts = {
                    let handoff = self.handoff_mut(session_id, handoff_id)?;
                    if &handoff.facts.to_actor != actor {
                        return Err(CollabError::HandoffNotTarget);
                    }
                    if handoff.facts.state == HandoffState::Expired {
                        return Err(CollabError::HandoffExpired);
                    }
                    if !matches!(
                        handoff.facts.state,
                        HandoffState::Proposed | HandoffState::Accepted
                    ) {
                        return Err(CollabError::InvalidTransition);
                    }
                    handoff.facts.state = HandoffState::Declined;
                    handoff.facts.revision += 1;
                    handoff.facts.clone()
                };
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Handoff { facts })
            }
            CollabOperation::ProposeDelivery {
                session_id,
                delivery_id,
                payload_id,
                channel,
                conversation_id,
            } => {
                self.require_owner(actor)?;
                self.require_session_active(session_id)?;
                if self.deliveries.contains_key(delivery_id) {
                    return Err(CollabError::InvalidInput("delivery already exists".into()));
                }
                let body_digest = self.payload_digest_owned(actor, payload_id, now)?;
                let _source = {
                    let record = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, record.facts.revision)?;
                    if !matches!(
                        record.facts.state,
                        SessionState::Assigned | SessionState::AwaitingApproval
                    ) {
                        return Err(CollabError::InvalidTransition);
                    }
                    if record.facts.source.channel != *channel
                        || record.facts.source.conversation_id != *conversation_id
                    {
                        return Err(CollabError::DestinationMismatch);
                    }
                    record.facts.source.clone()
                };
                let status = DeliveryStatus {
                    delivery_id: delivery_id.clone(),
                    channel: channel.clone(),
                    conversation_id: conversation_id.clone(),
                    body_digest,
                    state: DeliveryState::Proposed,
                    sent_ref: None,
                };
                self.deliveries.insert(
                    delivery_id.clone(),
                    DeliveryRecord {
                        session_id: session_id.clone(),
                        status: status.clone(),
                        payload_id: payload_id.clone(),
                        approval_id: None,
                        send_in_flight: false,
                    },
                );
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.state = SessionState::AwaitingApproval;
                    session.facts.delivery = Some(status.clone());
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Delivery { status })
            }
            CollabOperation::ApproveDelivery {
                session_id,
                delivery_id,
            } => {
                self.require_owner(actor)?;
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                let expired_approval = {
                    let delivery = self
                        .deliveries
                        .get(delivery_id)
                        .ok_or(CollabError::SessionNotFound)?;
                    if delivery.session_id != *session_id {
                        return Err(CollabError::SessionNotFound);
                    }
                    match delivery.status.state {
                        DeliveryState::Proposed => None,
                        DeliveryState::Approved => {
                            let approval_id = delivery
                                .approval_id
                                .clone()
                                .ok_or(CollabError::ApprovalRequired)?;
                            match self.grants.get(&approval_id) {
                                Some(grant) if grant.consumed => {
                                    return Err(CollabError::ApprovalReplayed);
                                }
                                Some(grant) if now < grant.expires_at => {
                                    return Err(CollabError::InvalidTransition);
                                }
                                _ => Some(approval_id),
                            }
                        }
                        _ => return Err(CollabError::InvalidTransition),
                    }
                };
                if let Some(approval_id) = expired_approval {
                    self.grants.remove(&approval_id);
                    let status = {
                        let delivery = self
                            .deliveries
                            .get_mut(delivery_id)
                            .expect("delivery exists");
                        delivery.status.state = DeliveryState::Proposed;
                        delivery.approval_id = None;
                        delivery.status.clone()
                    };
                    let session = self.session_mut(session_id)?;
                    session.facts.delivery = Some(status);
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                let payload_id = self
                    .deliveries
                    .get(delivery_id)
                    .ok_or(CollabError::SessionNotFound)?
                    .payload_id
                    .clone();
                let body_digest = self.payload_digest(&payload_id, now)?;
                self.approval_counter += 1;
                let grant = ApprovalGrant {
                    approval_id: ApprovalId::new(format!("approval-{}", self.approval_counter))?,
                    session_id: session_id.clone(),
                    delivery_id: delivery_id.clone(),
                    body_digest,
                    approved_at: now,
                    expires_at: now.saturating_add(APPROVAL_TTL_MS),
                    consumed: false,
                };
                let status = {
                    let delivery = self
                        .deliveries
                        .get_mut(delivery_id)
                        .expect("delivery exists");
                    delivery.status.state = DeliveryState::Approved;
                    delivery.approval_id = Some(grant.approval_id.clone());
                    delivery.status.clone()
                };
                self.grants.insert(grant.approval_id.clone(), grant.clone());
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.delivery = Some(status);
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Approval { grant })
            }
            CollabOperation::ConsumeApproval {
                session_id,
                delivery_id,
            } => {
                self.require_owner(actor)?;
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                let approval_id = {
                    let delivery = self
                        .deliveries
                        .get(delivery_id)
                        .ok_or(CollabError::SessionNotFound)?;
                    if delivery.session_id != *session_id {
                        return Err(CollabError::SessionNotFound);
                    }
                    delivery
                        .approval_id
                        .clone()
                        .ok_or(CollabError::ApprovalRequired)?
                };
                let grant = self
                    .grants
                    .get(&approval_id)
                    .ok_or(CollabError::ApprovalRequired)?;
                if grant.consumed {
                    return Err(CollabError::ApprovalReplayed);
                }
                if now >= grant.expires_at {
                    return Err(CollabError::ApprovalExpired);
                }
                let payload_id = self
                    .deliveries
                    .get(delivery_id)
                    .map(|delivery| delivery.payload_id.clone())
                    .ok_or(CollabError::SessionNotFound)?;
                let body_digest = self.payload_digest(&payload_id, now)?;
                if grant.body_digest != body_digest {
                    return Err(CollabError::ApprovalBindingMismatch);
                }
                if let Some(grant) = self.grants.get_mut(&approval_id) {
                    grant.consumed = true;
                }
                {
                    let session = self.session_mut(session_id)?;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                Ok(CollabResult::Acknowledged)
            }
            CollabOperation::RecordDelivery {
                session_id,
                delivery_id,
                sent,
                unknown,
                rejected,
            } => {
                self.require_owner(actor)?;
                self.check_session_revision(session_id, expected_revision)?;
                self.require_session_active(session_id)?;
                let (approval_id, payload_id) = self
                    .deliveries
                    .get(delivery_id)
                    .ok_or(CollabError::SessionNotFound)
                    .and_then(|delivery| {
                        if delivery.session_id != *session_id {
                            return Err(CollabError::SessionNotFound);
                        }
                        Ok((
                            delivery
                                .approval_id
                                .clone()
                                .ok_or(CollabError::ApprovalRequired)?,
                            delivery.payload_id.clone(),
                        ))
                    })?;
                let approval = self
                    .grants
                    .get(&approval_id)
                    .ok_or(CollabError::ApprovalRequired)?;
                if !approval.consumed {
                    return Err(CollabError::ApprovalRequired);
                }
                if !unknown
                    && !rejected
                    && self.payload_digest(&payload_id, now)? != approval.body_digest
                {
                    return Err(CollabError::ApprovalBindingMismatch);
                }
                let status = {
                    let delivery = self
                        .deliveries
                        .get_mut(delivery_id)
                        .ok_or(CollabError::SessionNotFound)?;
                    if delivery.status.state != DeliveryState::Approved {
                        return Err(CollabError::InvalidTransition);
                    }
                    let mut status = delivery.status.clone();
                    if *unknown {
                        if sent.is_some() || *rejected {
                            return Err(CollabError::InvalidInput(
                                "an unknown delivery cannot include another outcome".into(),
                            ));
                        }
                        status.state = DeliveryState::Unknown;
                    } else if *rejected {
                        if sent.is_some() {
                            return Err(CollabError::InvalidInput(
                                "a rejected delivery cannot include a sent reference".into(),
                            ));
                        }
                        status.state = DeliveryState::Rejected;
                    } else {
                        let sent_ref = sent.clone().ok_or(CollabError::InvalidInput(
                            "a delivery result needs a sent reference".into(),
                        ))?;
                        if sent_ref.channel != status.channel
                            || sent_ref.conversation_id != status.conversation_id
                        {
                            return Err(CollabError::DestinationMismatch);
                        }
                        status.state = DeliveryState::Sent;
                        status.sent_ref = Some(sent_ref);
                    }
                    status.validate()?;
                    delivery.status = status.clone();
                    // The delivery reached a terminal outcome, so the one
                    // send its approval authorized is spent.
                    delivery.send_in_flight = false;
                    status
                };
                {
                    let session = self.session_mut(session_id)?;
                    if status.state == DeliveryState::Unknown {
                        session.facts.state = SessionState::Blocked;
                    }
                    session.facts.delivery = Some(status.clone());
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                if status.state == DeliveryState::Unknown {
                    self.clear_source_body(session_id);
                    self.invalidate_open_handoffs(session_id, HandoffState::Cancelled);
                }
                Ok(CollabResult::Delivery { status })
            }
            CollabOperation::ResolveSession { session_id } => {
                self.require_owner(actor)?;
                self.require_session_active(session_id)?;
                {
                    let session = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, session.facts.revision)?;
                    if session.facts.state.terminal() {
                        return Err(CollabError::InvalidTransition);
                    }
                    let Some(status) = &session.facts.delivery else {
                        return Err(CollabError::InvalidTransition);
                    };
                    if status.state != DeliveryState::Sent {
                        return Err(CollabError::InvalidTransition);
                    }
                    session.facts.state = SessionState::Resolved;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                self.clear_source_body(session_id);
                Ok(self.session_result(session_id, actor))
            }
            CollabOperation::BlockSession { session_id } => {
                self.require_owner(actor)?;
                self.require_session_active(session_id)?;
                {
                    let session = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, session.facts.revision)?;
                    if session.facts.state.terminal() {
                        return Err(CollabError::InvalidTransition);
                    }
                    session.facts.state = SessionState::Blocked;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                self.clear_source_body(session_id);
                self.invalidate_open_handoffs(session_id, HandoffState::Cancelled);
                Ok(self.session_result(session_id, actor))
            }
            CollabOperation::CancelSession { session_id } => {
                self.require_owner(actor)?;
                self.require_session_active(session_id)?;
                {
                    let session = self.session_mut(session_id)?;
                    Self::check_revision(expected_revision, session.facts.revision)?;
                    if session.facts.state.terminal() {
                        return Err(CollabError::InvalidTransition);
                    }
                    session.facts.state = SessionState::Cancelled;
                    session.facts.revision += 1;
                    session.facts.updated_at = now;
                }
                self.clear_source_body(session_id);
                self.invalidate_open_handoffs(session_id, HandoffState::Cancelled);
                Ok(self.session_result(session_id, actor))
            }
        }
    }

    fn session_result(&self, session_id: &SessionId, actor: &ActorId) -> CollabResult {
        let facts = self
            .sessions
            .get(session_id)
            .expect("session exists")
            .facts
            .clone();
        let visibility = self
            .visibility(actor, session_id)
            .unwrap_or(Visibility::Metadata);
        CollabResult::Session {
            facts: Box::new(facts),
            visibility,
        }
    }

    fn check_session_revision(
        &self,
        session_id: &SessionId,
        expected_revision: Option<u64>,
    ) -> Result<(), CollabError> {
        let record = self
            .sessions
            .get(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        Self::check_revision(expected_revision, record.facts.revision)
    }

    fn require_session_active(&self, session_id: &SessionId) -> Result<(), CollabError> {
        let state = self
            .sessions
            .get(session_id)
            .ok_or(CollabError::SessionNotFound)?
            .facts
            .state;
        if state == SessionState::Expired {
            return Err(CollabError::SessionExpired);
        }
        if state.terminal() {
            return Err(CollabError::InvalidTransition);
        }
        Ok(())
    }

    fn clear_source_body(&mut self, session_id: &SessionId) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.source_body = None;
        }
    }

    fn invalidate_open_handoffs(&mut self, session_id: &SessionId, state: HandoffState) {
        let mut payloads = Vec::new();
        for handoff in self.handoffs.values_mut() {
            if handoff.facts.session_id == *session_id
                && matches!(
                    handoff.facts.state,
                    HandoffState::Proposed | HandoffState::Accepted
                )
            {
                handoff.facts.state = state;
                handoff.facts.revision += 1;
                payloads.push(handoff.payload_id.clone());
                if let Some(result_payload) = &handoff.result_payload {
                    payloads.push(result_payload.clone());
                }
            }
        }
        for payload_id in payloads {
            self.payloads.remove(&payload_id);
        }
    }

    fn check_revision(
        expected_revision: Option<u64>,
        current_revision: u64,
    ) -> Result<(), CollabError> {
        match expected_revision {
            Some(expected) if expected != current_revision => Err(CollabError::RevisionConflict),
            _ => Ok(()),
        }
    }

    fn payload_digest(&self, payload_id: &PayloadId, now: i64) -> Result<String, CollabError> {
        let slot = self
            .payloads
            .get(payload_id)
            .ok_or(CollabError::InputUnavailable)?;
        if now >= slot.expires_at {
            return Err(CollabError::InputUnavailable);
        }
        Ok(slot.digest.clone())
    }

    fn require_payload_owner(
        &self,
        actor: &ActorId,
        payload_id: &PayloadId,
        now: i64,
    ) -> Result<(), CollabError> {
        self.payload_digest_owned(actor, payload_id, now)
            .map(|_| ())
    }

    fn payload_digest_owned(
        &self,
        actor: &ActorId,
        payload_id: &PayloadId,
        now: i64,
    ) -> Result<String, CollabError> {
        let digest = self.payload_digest(payload_id, now)?;
        let payload = self
            .payloads
            .get(payload_id)
            .ok_or(CollabError::InputUnavailable)?;
        if &payload.owner != actor {
            return Err(CollabError::VisibilityDenied);
        }
        Ok(digest)
    }

    fn require_owner(&self, actor: &ActorId) -> Result<(), CollabError> {
        let record = self
            .actors
            .get(actor)
            .ok_or(CollabError::ActorNotEnrolled)?;
        if record.kind != ActorKind::HumanOwner {
            return Err(CollabError::VisibilityDenied);
        }
        Ok(())
    }

    fn require_active(&self, actor: &ActorId) -> Result<(), CollabError> {
        let record = self
            .actors
            .get(actor)
            .ok_or(CollabError::ActorNotEnrolled)?;
        if record.revoked {
            return Err(CollabError::ActorRevoked);
        }
        Ok(())
    }

    fn session_mut(&mut self, session_id: &SessionId) -> Result<&mut SessionRecord, CollabError> {
        self.sessions
            .get_mut(session_id)
            .ok_or(CollabError::SessionNotFound)
    }

    fn handoff_mut(
        &mut self,
        session_id: &SessionId,
        handoff_id: &HandoffId,
    ) -> Result<&mut HandoffRecord, CollabError> {
        let handoff = self
            .handoffs
            .get_mut(handoff_id)
            .ok_or(CollabError::HandoffNotFound)?;
        if &handoff.facts.session_id != session_id {
            return Err(CollabError::HandoffNotFound);
        }
        Ok(handoff)
    }
}

/// Attach a transient source body to a session, as the daemon does when the
/// owner creates a session over a message that is still in the memory ring.
pub fn attach_source_body(
    authority: &mut CollabAuthority,
    session_id: &SessionId,
    body: SecretBytes,
) -> Result<(), CollabError> {
    let record = authority
        .sessions
        .get_mut(session_id)
        .ok_or(CollabError::SessionNotFound)?;
    record.source_body = Some(SourceBodySlot {
        body,
        expires_at: record.facts.updated_at.saturating_add(PAYLOAD_TTL_MS),
    });
    Ok(())
}

fn operation_digest(request: &CollabRequest) -> String {
    let encoded = serde_json::to_string(&(
        &request.actor,
        request.expected_revision,
        &request.operation,
    ))
    .unwrap_or_default();
    hash_bytes(encoded.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActorKind, CollabOperation, SourceRef};

    fn id(value: &str) -> ActorId {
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

    fn operation_id(value: &str) -> OperationId {
        OperationId::new(value).unwrap()
    }

    fn delivery_id(value: &str) -> DeliveryId {
        DeliveryId::new(value).unwrap()
    }

    fn setup() -> (CollabAuthority, ActorId, ActorId, ActorId) {
        let mut authority = CollabAuthority::new();
        let owner = id("actor-owner");
        let first = id("actor-claude");
        let second = id("actor-codex");
        authority.bootstrap_owner(owner.clone()).unwrap();
        authority
            .enroll_actor(
                &owner,
                first.clone(),
                ActorKind::Harness,
                Some("claude-code"),
            )
            .unwrap();
        authority
            .enroll_actor(&owner, second.clone(), ActorKind::Harness, Some("codex"))
            .unwrap();
        (authority, owner, first, second)
    }

    fn request(actor: &ActorId, operation: &str, body: CollabOperation) -> CollabRequest {
        CollabRequest {
            contract: crate::COLLAB_CONTRACT_VERSION,
            operation_id: operation_id(operation),
            actor: actor.clone(),
            expected_revision: None,
            operation: body,
        }
    }

    fn create_session(authority: &mut CollabAuthority, owner: &ActorId, source: SourceRef) {
        authority
            .execute(
                &request(
                    owner,
                    "op-create",
                    CollabOperation::CreateSession {
                        session_id: session_id("session-1"),
                        source,
                        deadline_at: None,
                    },
                ),
                1_000,
            )
            .unwrap();
    }

    fn assign(authority: &mut CollabAuthority, owner: &ActorId, target: &ActorId) {
        authority
            .execute(
                &request(
                    owner,
                    "op-assign",
                    CollabOperation::Assign {
                        session_id: session_id("session-1"),
                        actor: target.clone(),
                    },
                ),
                1_010,
            )
            .unwrap();
    }

    fn propose_handoff(authority: &mut CollabAuthority, from: &ActorId, to: &ActorId) {
        authority
            .put_payload(
                from,
                payload_id("payload-1"),
                SecretBytes::from_text("body"),
                1_020,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    from,
                    "op-handoff",
                    CollabOperation::ProposeHandoff {
                        session_id: session_id("session-1"),
                        handoff_id: handoff_id("handoff-1"),
                        to_actor: to.clone(),
                        payload_id: payload_id("payload-1"),
                        deadline_at: None,
                    },
                ),
                1_030,
            )
            .unwrap();
    }

    #[test]
    fn owner_assigns_and_harness_hands_off_to_another_harness() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        authority
            .execute(
                &request(
                    &second,
                    "op-accept",
                    CollabOperation::AcceptHandoff {
                        session_id: session_id("session-1"),
                        handoff_id: handoff_id("handoff-1"),
                    },
                ),
                1_040,
            )
            .unwrap();
        assert_eq!(
            authority
                .read_handoff_payload(
                    &second,
                    &session_id("session-1"),
                    &handoff_id("handoff-1"),
                    1_050
                )
                .unwrap()
                .as_bytes(),
            b"body"
        );
    }

    #[test]
    fn only_the_addressed_actor_can_accept_or_read_a_handoff() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        assert_eq!(
            authority
                .execute(
                    &request(
                        &first,
                        "op-accept-wrong",
                        CollabOperation::AcceptHandoff {
                            session_id: session_id("session-1"),
                            handoff_id: handoff_id("handoff-1"),
                        },
                    ),
                    1_040,
                )
                .unwrap_err(),
            CollabError::HandoffNotTarget
        );
    }

    #[test]
    fn an_accepted_handoff_target_cannot_read_the_source_body() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        attach_source_body(
            &mut authority,
            &session_id("session-1"),
            SecretBytes::from_text("source body"),
        )
        .unwrap();
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        authority
            .execute(
                &request(
                    &second,
                    "op-accept-source-read",
                    CollabOperation::AcceptHandoff {
                        session_id: session_id("session-1"),
                        handoff_id: handoff_id("handoff-1"),
                    },
                ),
                1_040,
            )
            .unwrap();
        assert_eq!(
            authority
                .read_source_body(&second, &session_id("session-1"), 1_050)
                .unwrap_err(),
            CollabError::VisibilityDenied
        );
    }

    #[test]
    fn terminal_sessions_clear_source_bodies() {
        let (mut authority, owner, _first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        attach_source_body(
            &mut authority,
            &session_id("session-1"),
            SecretBytes::from_text("source body"),
        )
        .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-cancel-source",
                    CollabOperation::CancelSession {
                        session_id: session_id("session-1"),
                    },
                ),
                1_010,
            )
            .unwrap();
        assert!(
            authority
                .sessions
                .get(&session_id("session-1"))
                .unwrap()
                .source_body
                .is_none()
        );

        let (mut authority, owner, _first, _second) = setup();
        authority
            .execute(
                &request(
                    &owner,
                    "op-create-expiring-source",
                    CollabOperation::CreateSession {
                        session_id: session_id("session-1"),
                        source: SourceRef::new("feishu", "conv-1", "msg-1"),
                        deadline_at: Some(1_100),
                    },
                ),
                1_000,
            )
            .unwrap();
        attach_source_body(
            &mut authority,
            &session_id("session-1"),
            SecretBytes::from_text("source body"),
        )
        .unwrap();
        authority.expire_due(1_100);
        assert!(
            authority
                .sessions
                .get(&session_id("session-1"))
                .unwrap()
                .source_body
                .is_none()
        );
    }

    #[test]
    fn approval_is_single_use_and_bound_to_the_exact_body() {
        let (mut authority, owner, first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        authority
            .put_payload(
                &owner,
                payload_id("payload-out"),
                SecretBytes::from_text("final body"),
                1_020,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-propose-delivery",
                    CollabOperation::ProposeDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                        payload_id: payload_id("payload-out"),
                        channel: "feishu".into(),
                        conversation_id: "conv-1".into(),
                    },
                ),
                1_030,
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
                1_040,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-consume",
                    CollabOperation::ConsumeApproval {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                    },
                ),
                1_050,
            )
            .unwrap();
        assert_eq!(
            authority
                .execute(
                    &request(
                        &owner,
                        "op-consume-again",
                        CollabOperation::ConsumeApproval {
                            session_id: session_id("session-1"),
                            delivery_id: delivery_id("delivery-1"),
                        },
                    ),
                    1_060,
                )
                .unwrap_err(),
            CollabError::ApprovalReplayed
        );
    }

    /// Propose a delivery, and return the owner and the delivery id.
    fn propose_delivery(
        authority: &mut CollabAuthority,
        owner: &ActorId,
    ) -> (ActorId, DeliveryId) {
        create_session(
            authority,
            owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(authority, owner, owner);
        authority
            .put_payload(
                owner,
                payload_id("payload-out"),
                SecretBytes::from_text("final body"),
                1_020,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    owner,
                    "op-propose-delivery",
                    CollabOperation::ProposeDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                        payload_id: payload_id("payload-out"),
                        channel: "feishu".into(),
                        conversation_id: "conv-1".into(),
                    },
                ),
                1_030,
            )
            .unwrap();
        (owner.clone(), delivery_id("delivery-1"))
    }

    /// An approval that was granted but never consumed does not authorize a
    /// send.
    ///
    /// The delivery state says `approved` in this state, so a gate that only
    /// looks at the state lets the message through. The gate that decides
    /// does not.
    #[test]
    fn an_approved_but_unconsumed_approval_does_not_authorize_a_send() {
        let (mut authority, owner, _first, _second) = setup();
        let (owner, delivery) = propose_delivery(&mut authority, &owner);
        authority
            .execute(
                &request(
                    &owner,
                    "op-approve",
                    CollabOperation::ApproveDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_040,
            )
            .unwrap();
        // The delivery state is `approved` even though the approval was
        // never consumed. This is the half state the gate must refuse.
        assert_eq!(
            authority.delivery(&delivery).unwrap().state,
            DeliveryState::Approved
        );
        assert_eq!(
            authority
                .authorize_send(&owner, &session_id("session-1"), &delivery, 1_050)
                .unwrap_err(),
            CollabError::ApprovalRequired
        );
    }

    /// A consumed approval authorizes exactly one send.
    #[test]
    fn a_consumed_approval_authorizes_a_send() {
        let (mut authority, owner, _first, _second) = setup();
        let (owner, delivery) = propose_delivery(&mut authority, &owner);
        authority
            .execute(
                &request(
                    &owner,
                    "op-approve",
                    CollabOperation::ApproveDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_040,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-consume",
                    CollabOperation::ConsumeApproval {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_050,
            )
            .unwrap();
        let authorization = authority
            .authorize_send(&owner, &session_id("session-1"), &delivery, 1_060)
            .unwrap();
        assert_eq!(authorization.channel, "feishu");
        assert_eq!(authorization.conversation_id, "conv-1");
        assert_eq!(authorization.body_digest, hash_bytes(b"final body"));
    }

    /// A consumed approval that outlived its TTL does not authorize a send.
    #[test]
    fn an_expired_consumed_approval_does_not_authorize_a_send() {
        let (mut authority, owner, _first, _second) = setup();
        let (owner, delivery) = propose_delivery(&mut authority, &owner);
        authority
            .execute(
                &request(
                    &owner,
                    "op-approve",
                    CollabOperation::ApproveDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_040,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-consume",
                    CollabOperation::ConsumeApproval {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_050,
            )
            .unwrap();
        assert_eq!(
            authority
                .authorize_send(
                    &owner,
                    &session_id("session-1"),
                    &delivery,
                    1_050 + APPROVAL_TTL_MS
                )
                .unwrap_err(),
            CollabError::ApprovalExpired
        );
    }

    /// The body the delivery would carry must still be the body the owner
    /// approved, and that is checked before the send, not after it.
    #[test]
    fn a_swapped_body_does_not_authorize_a_send() {
        let (mut authority, owner, _first, _second) = setup();
        let (owner, delivery) = propose_delivery(&mut authority, &owner);
        authority
            .execute(
                &request(
                    &owner,
                    "op-approve",
                    CollabOperation::ApproveDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_040,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-consume",
                    CollabOperation::ConsumeApproval {
                        session_id: session_id("session-1"),
                        delivery_id: delivery.clone(),
                    },
                ),
                1_050,
            )
            .unwrap();
        // The payload slot's digest no longer matches the bound digest, so
        // the gate refuses before any adapter is called.
        authority
            .payloads
            .get_mut(&payload_id("payload-out"))
            .unwrap()
            .digest = hash_bytes(b"a different body");
        assert_eq!(
            authority
                .authorize_send(&owner, &session_id("session-1"), &delivery, 1_060)
                .unwrap_err(),
            CollabError::ApprovalBindingMismatch
        );
    }

    /// A Harness may not send a delivery, even with a consumed approval.
    #[test]
    fn a_harness_may_not_authorize_a_send() {
        let (mut authority, owner, first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        authority
            .put_payload(
                &owner,
                payload_id("payload-out"),
                SecretBytes::from_text("final body"),
                1_020,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-propose-harness-delivery",
                    CollabOperation::ProposeDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                        payload_id: payload_id("payload-out"),
                        channel: "feishu".into(),
                        conversation_id: "conv-1".into(),
                    },
                ),
                1_030,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-approve-harness-delivery",
                    CollabOperation::ApproveDelivery {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                    },
                ),
                1_040,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &owner,
                    "op-consume-harness-delivery",
                    CollabOperation::ConsumeApproval {
                        session_id: session_id("session-1"),
                        delivery_id: delivery_id("delivery-1"),
                    },
                ),
                1_050,
            )
            .unwrap();
        assert_eq!(
            authority
                .authorize_send(
                    &first,
                    &session_id("session-1"),
                    &delivery_id("delivery-1"),
                    1_060
                )
                .unwrap_err(),
            CollabError::VisibilityDenied
        );
    }

    #[test]
    fn revision_conflict_is_rejected() {
        let (mut authority, owner, _first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        let mut stale = request(
            &owner,
            "op-assign-stale",
            CollabOperation::Assign {
                session_id: session_id("session-1"),
                actor: id("actor-claude"),
            },
        );
        stale.expected_revision = Some(99);
        assert_eq!(
            authority.execute(&stale, 1_010).unwrap_err(),
            CollabError::RevisionConflict
        );
    }

    #[test]
    fn revoked_actor_cannot_act() {
        let (mut authority, owner, first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        authority.revoke_actor(&owner, &first).unwrap();
        assert_eq!(
            authority
                .execute(
                    &request(
                        &first,
                        "op-assign-revoked",
                        CollabOperation::Assign {
                            session_id: session_id("session-1"),
                            actor: first.clone(),
                        },
                    ),
                    1_010,
                )
                .unwrap_err(),
            CollabError::ActorRevoked
        );
    }

    #[test]
    fn restart_drops_payloads_and_approvals_but_keeps_metadata() {
        let (mut authority, owner, first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        authority
            .put_payload(
                &owner,
                payload_id("payload-out"),
                SecretBytes::from_text("final body"),
                1_020,
            )
            .unwrap();
        authority.restart();
        assert_eq!(
            authority
                .execute(
                    &request(
                        &owner,
                        "op-propose-after-restart",
                        CollabOperation::ProposeDelivery {
                            session_id: session_id("session-1"),
                            delivery_id: delivery_id("delivery-1"),
                            payload_id: payload_id("payload-out"),
                            channel: "feishu".into(),
                            conversation_id: "conv-1".into(),
                        },
                    ),
                    1_030,
                )
                .unwrap_err(),
            CollabError::InputUnavailable
        );
        assert!(authority.session(&session_id("session-1")).is_some());
    }

    #[test]
    fn owner_can_read_a_returned_handoff_result() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        authority
            .execute(
                &request(
                    &second,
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
                &second,
                payload_id("payload-result"),
                SecretBytes::from_text("result body"),
                1_050,
            )
            .unwrap();
        authority
            .execute(
                &request(
                    &second,
                    "op-return",
                    CollabOperation::ReturnHandoff {
                        session_id: session_id("session-1"),
                        handoff_id: handoff_id("handoff-1"),
                        payload_id: payload_id("payload-result"),
                    },
                ),
                1_060,
            )
            .unwrap();
        assert_eq!(
            authority
                .read_handoff_result_payload(
                    &owner,
                    &session_id("session-1"),
                    &handoff_id("handoff-1"),
                    1_070,
                )
                .unwrap()
                .as_bytes(),
            b"result body"
        );
        assert_eq!(
            authority
                .read_handoff_result_payload(
                    &first,
                    &session_id("session-1"),
                    &handoff_id("handoff-1"),
                    1_070,
                )
                .unwrap_err(),
            CollabError::VisibilityDenied
        );
    }

    #[test]
    fn terminal_sessions_invalidate_open_handoffs_and_payloads() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        authority
            .execute(
                &request(
                    &owner,
                    "op-cancel",
                    CollabOperation::CancelSession {
                        session_id: session_id("session-1"),
                    },
                ),
                1_040,
            )
            .unwrap();
        assert_eq!(
            authority.handoff(&handoff_id("handoff-1")).unwrap().state,
            HandoffState::Cancelled
        );
        assert_eq!(
            authority
                .execute(
                    &request(
                        &second,
                        "op-accept-after-cancel",
                        CollabOperation::AcceptHandoff {
                            session_id: session_id("session-1"),
                            handoff_id: handoff_id("handoff-1"),
                        },
                    ),
                    1_050,
                )
                .unwrap_err(),
            CollabError::InvalidTransition
        );
        assert_eq!(
            authority
                .read_handoff_payload(
                    &second,
                    &session_id("session-1"),
                    &handoff_id("handoff-1"),
                    1_050,
                )
                .unwrap_err(),
            CollabError::InvalidTransition
        );
    }

    #[test]
    fn handoff_deadline_is_bounded_and_payload_ids_are_single_use() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        authority
            .put_payload(
                &first,
                payload_id("payload-1"),
                SecretBytes::from_text("body"),
                1_020,
            )
            .unwrap();
        assert_eq!(
            authority
                .put_payload(
                    &first,
                    payload_id("payload-1"),
                    SecretBytes::from_text("replacement"),
                    1_021,
                )
                .unwrap_err(),
            CollabError::InvalidInput("payload id already used".into())
        );
        authority
            .execute(
                &request(
                    &first,
                    "op-handoff-deadline",
                    CollabOperation::ProposeHandoff {
                        session_id: session_id("session-1"),
                        handoff_id: handoff_id("handoff-1"),
                        to_actor: second,
                        payload_id: payload_id("payload-1"),
                        deadline_at: Some(1_100),
                    },
                ),
                1_030,
            )
            .unwrap();
        assert_eq!(
            authority
                .handoff(&handoff_id("handoff-1"))
                .unwrap()
                .expires_at,
            1_100
        );
        assert_eq!(
            authority
                .execute(
                    &request(
                        &authority
                            .handoff(&handoff_id("handoff-1"))
                            .unwrap()
                            .to_actor,
                        "op-accept-deadline",
                        CollabOperation::AcceptHandoff {
                            session_id: session_id("session-1"),
                            handoff_id: handoff_id("handoff-1"),
                        },
                    ),
                    1_101,
                )
                .unwrap_err(),
            CollabError::HandoffExpired
        );
    }

    #[test]
    fn source_body_expires_with_the_transient_payload_bound() {
        let (mut authority, owner, _first, _second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        attach_source_body(
            &mut authority,
            &session_id("session-1"),
            SecretBytes::from_text("source body"),
        )
        .unwrap();
        assert_eq!(
            authority
                .read_source_body(&owner, &session_id("session-1"), 1_000 + PAYLOAD_TTL_MS + 1,)
                .unwrap_err(),
            CollabError::InputUnavailable
        );
    }

    #[test]
    fn ttl_expires_a_handoff() {
        let (mut authority, owner, first, second) = setup();
        create_session(
            &mut authority,
            &owner,
            SourceRef::new("feishu", "conv-1", "msg-1"),
        );
        assign(&mut authority, &owner, &first);
        propose_handoff(&mut authority, &first, &second);
        let expired = authority.expire_due(1_030 + HANDOFF_TTL_MS + 1);
        assert!(expired.is_empty(), "the session has no deadline");
        assert_eq!(
            authority.handoff(&handoff_id("handoff-1")).unwrap().state,
            HandoffState::Expired
        );
        assert_eq!(
            authority
                .execute(
                    &request(
                        &second,
                        "op-accept-late",
                        CollabOperation::AcceptHandoff {
                            session_id: session_id("session-1"),
                            handoff_id: handoff_id("handoff-1"),
                        },
                    ),
                    1_030 + HANDOFF_TTL_MS + 2,
                )
                .unwrap_err(),
            CollabError::HandoffExpired
        );
    }

    #[test]
    fn a_replayed_operation_id_with_the_same_payload_is_idempotent() {
        let (mut authority, owner, _first, _second) = setup();
        let operation = CollabOperation::CreateSession {
            session_id: session_id("session-1"),
            source: SourceRef::new("feishu", "conv-1", "msg-1"),
            deadline_at: None,
        };
        let first = request(&owner, "op-create", operation.clone());
        let result = authority.execute(&first, 1_000).unwrap();
        let replay = authority.execute(&first, 1_001).unwrap();
        assert_eq!(result, replay);
    }

    #[test]
    fn restart_drops_the_in_memory_operation_idempotency_table() {
        let (mut authority, owner, _first, _second) = setup();
        let request = request(
            &owner,
            "op-create",
            CollabOperation::CreateSession {
                session_id: session_id("session-1"),
                source: SourceRef::new("feishu", "conv-1", "msg-1"),
                deadline_at: None,
            },
        );
        authority.execute(&request, 1_000).unwrap();
        authority.restart();
        assert_eq!(
            authority.execute(&request, 1_001).unwrap_err(),
            CollabError::InvalidInput("session already exists".into())
        );
    }

    #[test]
    fn a_reused_operation_id_with_a_different_payload_is_rejected() {
        let (mut authority, owner, _first, _second) = setup();
        let first = request(
            &owner,
            "op-create",
            CollabOperation::CreateSession {
                session_id: session_id("session-1"),
                source: SourceRef::new("feishu", "conv-1", "msg-1"),
                deadline_at: None,
            },
        );
        authority.execute(&first, 1_000).unwrap();
        let reused = request(
            &owner,
            "op-create",
            CollabOperation::CreateSession {
                session_id: session_id("session-2"),
                source: SourceRef::new("feishu", "conv-1", "msg-2"),
                deadline_at: None,
            },
        );
        assert_eq!(
            authority.execute(&reused, 1_001).unwrap_err(),
            CollabError::OperationIdReused
        );
    }
}
