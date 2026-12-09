//! The daemon-side runtime session authority for the Stage 2 collaboration
//! contract.
//!
//! The resident daemon is the only process that owns collaboration sessions.
//! This module hosts the in-memory [`CollabAuthority`] inside the daemon and
//! binds every operation to the identity the daemon already established for
//! the caller.
//!
//! Two rules govern this module, and both are enforced here rather than by
//! the callers:
//!
//! 1. **The caller-supplied `actor` field is transport, never identity.**
//!    A request may carry an actor string, but the daemon resolves the acting
//!    identity from the bound session actor and ignores the transport field.
//!    A client that claims to be the owner is refused.
//!
//! 2. **Session state is memory only.** Nothing here writes to the store, and
//!    no message body is ever serialized: transient payloads stay in
//!    [`SecretBytes`], which has no `Serialize` implementation.
//!
//! The reference model itself lives in the `emo-collab` crate, which depends
//! on neither this crate nor `emo-api`. That is what lets the daemon host the
//! authority without a dependency cycle.

use std::collections::BTreeMap;

use emo_collab::session::CollabAuthority;
use emo_collab::{
    ActorId, ActorKind, CollabError, CollabOperation, CollabRequest, CollabResult, DeliveryId,
    HandoffId, OperationId, PayloadId, SessionId,
};
use emo_core::{SecretBytes, now_unix_ms};

/// The bound identity of the caller that the daemon authenticated.
///
/// The daemon binds an actor to a local client when the connection is
/// established. A request that carries only a transport `actor` field is not
/// authenticated by that field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundActor {
    /// The local human owner. Only the owner may enroll actors, approve an
    /// external delivery, or resolve a session.
    Owner(ActorId),
    /// An enrolled local Harness client.
    Harness(ActorId),
}

/// Why a collaboration request was refused before it reached the authority.
///
/// These are transport-level refusals. They never carry message content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollabRefusal {
    /// The caller supplied an actor that is not the identity bound to the
    /// connection. A caller may not act as another actor.
    ActorMismatch,
    /// The caller is bound to a harness identity and tried an owner-only
    /// operation.
    NotOwner,
    /// The bound actor is not enrolled, or was revoked.
    NotEnrolled,
    /// The bound identity is not valid for this runtime.
    UnknownActor,
}

impl CollabRefusal {
    /// The stable machine code for this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ActorMismatch => "collab_actor_mismatch",
            Self::NotOwner => "collab_not_owner",
            Self::NotEnrolled => "collab_actor_not_enrolled",
            Self::UnknownActor => "collab_unknown_actor",
        }
    }
}

/// The daemon-hosted session authority.
#[derive(Debug, Default)]
pub struct SessionAuthority {
    authority: CollabAuthority,
    /// The enrolled harness actors, mapped to the adapter id they registered.
    /// A harness is identified by its adapter id plus a per-instance nonce, so
    /// two instances of the same adapter are two distinct actors.
    harness_actors: BTreeMap<String, ActorId>,
    /// The per-actor credential digest, mapped to the actor it identifies.
    ///
    /// The credential is presented by the client on the connection. It is the
    /// binding between a connection and an identity: the daemon resolves the
    /// credential to an actor and then acts as that actor. The request body
    /// never establishes identity on its own.
    credentials: BTreeMap<ActorId, String>,
}

impl SessionAuthority {
    /// Create an empty authority. The owner is bootstrapped on the first
    /// owner binding, not here, so a runtime that never serves a local owner
    /// never claims to have one.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the local human owner and bootstrap the authority.
    ///
    /// This is idempotent for the same owner and fails for a different one:
    /// a runtime has exactly one owner for its lifetime.
    pub fn bind_owner(&mut self, owner: &ActorId) -> Result<(), CollabRefusal> {
        if let Some(existing) = self.owner() {
            return if &existing == owner {
                Ok(())
            } else {
                Err(CollabRefusal::UnknownActor)
            };
        }
        self.authority
            .bootstrap_owner(owner.clone())
            .map_err(|_| CollabRefusal::UnknownActor)
    }

    /// The bound owner, if one has been bound.
    pub fn owner(&self) -> Option<ActorId> {
        self.authority.owner_actor()
    }

    /// Enroll a local harness actor under an adapter id.
    ///
    /// The adapter id names the Harness product (`claude-code`, `codex`). Two
    /// instances of the same adapter are two distinct actors: the caller
    /// supplies a per-instance nonce that becomes part of the actor id.
    pub fn enroll_harness(
        &mut self,
        owner: &ActorId,
        actor: &ActorId,
        adapter_id: &str,
    ) -> Result<(), CollabRefusal> {
        self.require_owner(owner)?;
        if self.harness_actors.contains_key(adapter_id) {
            return Err(CollabRefusal::NotEnrolled);
        }
        self.authority
            .enroll_actor(owner, actor.clone(), ActorKind::Harness, Some(adapter_id))
            .map_err(map_refusal)?;
        self.harness_actors
            .insert(adapter_id.to_owned(), actor.clone());
        Ok(())
    }

    /// Resolve the actor bound to a registered adapter id.
    pub fn actor_for_adapter(&self, adapter_id: &str) -> Option<&ActorId> {
        self.harness_actors.get(adapter_id)
    }

    /// Bind a credential to an actor.
    ///
    /// The credential is stored only as a digest. The plaintext lives in the
    /// run directory, in a private file, and is presented by the client on
    /// every collaboration request.
    pub fn bind_credential(&mut self, actor: &ActorId, credential: &str) {
        self.credentials
            .insert(actor.clone(), emo_core::hash_bytes(credential.as_bytes()));
    }

    /// Resolve the actor a presented credential identifies.
    ///
    /// A credential that identifies no actor identifies nobody: the caller is
    /// refused rather than treated as the owner.
    pub fn actor_for_credential(&self, credential: &str) -> Option<ActorId> {
        let digest = emo_core::hash_bytes(credential.as_bytes());
        self.credentials
            .iter()
            .find(|(_, stored)| stored.as_str() == digest)
            .map(|(actor, _)| actor.clone())
    }

    /// Revoke an enrolled actor. The daemon stops acting on its behalf.
    pub fn revoke_actor(&mut self, owner: &ActorId, actor: &ActorId) -> Result<(), CollabRefusal> {
        self.require_owner(owner)?;
        self.authority
            .revoke_actor(owner, actor)
            .map_err(map_refusal)
    }

    /// Run one collaboration operation on behalf of the bound actor.
    ///
    /// The `transport_actor` field of the request is ignored for identity. The
    /// acting identity comes from `bound`. When the transport names a
    /// different actor, the request is refused instead of silently running as
    /// the bound one: a caller that misstates its identity is a caller that
    /// must not proceed.
    pub fn execute(
        &mut self,
        bound: &BoundActor,
        request: &CollabRequest,
    ) -> Result<CollabResult, CollabError> {
        let actor = self.resolve(bound)?;
        if request.actor != actor {
            return Err(CollabError::InvalidInput(
                "the transport actor does not match the bound identity".into(),
            ));
        }
        // Rebind the acting identity to the bound actor before executing.
        // The reference model re-checks enrollment, revocation, ownership, and
        // visibility on every operation.
        let mut bound_request = request.clone();
        bound_request.actor = actor;
        self.authority.execute(&bound_request, now_unix_ms())
    }

    /// Store one transient collaboration payload on behalf of the bound actor.
    ///
    /// The body exists only in the daemon's bounded memory and only for the
    /// payload TTL. It is never written to the store, never logged, and never
    /// serialized into a session fact. The actor that stores a payload owns it:
    /// only that actor may propose a handoff or a delivery that references it.
    pub fn put_payload(
        &mut self,
        bound: &BoundActor,
        payload_id: &PayloadId,
        body: SecretBytes,
    ) -> Result<(), CollabError> {
        let actor = self.resolve(bound)?;
        self.authority
            .put_payload(&actor, payload_id.clone(), body, now_unix_ms())
    }

    /// Attach a channel message body to a session as its transient source
    /// body.
    ///
    /// The daemon reads the body from its own inbound ring, where it already
    /// lives in bounded memory, and binds it to the session the owner created
    /// over that exact source reference. Nothing is copied to disk and nothing
    /// is logged.
    pub fn attach_source_body(
        &mut self,
        bound: &BoundActor,
        session_id: &SessionId,
        body: SecretBytes,
    ) -> Result<(), CollabError> {
        let actor = self.resolve(bound)?;
        // Only the owner may bind a source body: a Harness must not be able
        // to point a session at a body it chose.
        let owner = self
            .authority
            .owner_actor()
            .ok_or(CollabError::ActorNotEnrolled)?;
        if owner != actor {
            return Err(CollabError::VisibilityDenied);
        }
        let session = self
            .authority
            .session(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        if session.owner != actor {
            return Err(CollabError::VisibilityDenied);
        }
        emo_collab::session::attach_source_body(&mut self.authority, session_id, body)
    }

    /// The metadata of one delivery, filtered for the bound actor.
    ///
    /// The bound actor is resolved first, so an unknown or revoked actor is
    /// refused even though the delivery metadata itself is public within the
    /// runtime.
    pub fn delivery(
        &self,
        bound: &BoundActor,
        delivery_id: &DeliveryId,
    ) -> Result<Option<emo_collab::DeliveryStatus>, CollabError> {
        self.resolve(bound)?;
        Ok(self.authority.delivery(delivery_id).cloned())
    }

    /// Authorize one delivery to be sent, for the daemon's own send path.
    ///
    /// The reference model decides: the delivery must be approved, the owner
    /// must have **consumed** that approval, the approval must be inside its
    /// TTL, and the body must still carry the digest the approval is bound
    /// to. The daemon does not re-derive any of that, because a check that
    /// the daemon performs separately is a check the daemon can forget.
    ///
    /// This reserves nothing. It fails fast on the authorization question so
    /// that a later refusal — a destination that is not allowlisted, a body
    /// that is too large — does not burn the owner's one approval.
    ///
    /// Only the owner may send, and the reference model enforces that too.
    pub fn authorize_delivery_send(
        &mut self,
        bound: &BoundActor,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
    ) -> Result<emo_collab::session::SendAuthorization, CollabError> {
        let actor = self.resolve(bound)?;
        self.authority
            .authorize_send(&actor, session_id, delivery_id, now_unix_ms())
    }

    /// Take the one send a delivery's approval authorizes.
    ///
    /// The caller calls this as the last step before the adapter is called.
    /// It re-runs every authorization check and then reserves the send, so
    /// the approval's single-use property is enforced at the point of the
    /// side effect rather than after it.
    pub fn claim_delivery_send(
        &mut self,
        bound: &BoundActor,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
    ) -> Result<emo_collab::session::SendAuthorization, CollabError> {
        let actor = self.resolve(bound)?;
        self.authority
            .claim_send(&actor, session_id, delivery_id, now_unix_ms())
    }

    /// Read the transient body of one delivery, for the daemon's own send
    /// path.
    ///
    /// The owner may read it. The read re-checks the approval state and the
    /// memory state at the time of the read, so an expired approval or an
    /// evicted payload fails closed.
    pub fn read_delivery_body(
        &mut self,
        bound: &BoundActor,
        session_id: &SessionId,
        delivery_id: &DeliveryId,
    ) -> Result<SecretBytes, CollabError> {
        let actor = self.resolve(bound)?;
        let session = self
            .authority
            .session(session_id)
            .ok_or(CollabError::SessionNotFound)?;
        if session.owner != actor {
            return Err(CollabError::VisibilityDenied);
        }
        let payload_id = self
            .authority
            .delivery_payload_id(delivery_id)
            .ok_or(CollabError::SessionNotFound)?;
        self.authority
            .read_payload_body(&actor, &payload_id, now_unix_ms())
    }

    /// Read the transient source body of a session, if the bound actor may.
    ///
    /// The read re-checks visibility and memory state at the time of the
    /// read, so an evicted, expired, or restarted body fails closed.
    pub fn read_source_body(
        &mut self,
        bound: &BoundActor,
        session_id: &SessionId,
    ) -> Result<emo_core::SecretBytes, CollabError> {
        let actor = self.resolve(bound)?;
        self.authority
            .read_source_body(&actor, session_id, now_unix_ms())
    }

    /// The metadata of one session, filtered for the bound actor.
    pub fn session(
        &self,
        bound: &BoundActor,
        session_id: &SessionId,
    ) -> Result<Option<emo_collab::SessionFacts>, CollabError> {
        // The bound actor is resolved so an unknown or revoked actor is
        // refused, even though the session metadata itself is public within
        // the runtime.
        self.resolve(bound)?;
        Ok(self.authority.session(session_id).cloned())
    }

    /// The current visibility of the bound actor in one session.
    pub fn visibility(
        &self,
        bound: &BoundActor,
        session_id: &SessionId,
    ) -> Result<emo_collab::Visibility, CollabError> {
        let actor = self.resolve(bound)?;
        self.authority.visibility(&actor, session_id)
    }

    /// Every session the bound actor may observe, as metadata only.
    pub fn sessions_for(
        &self,
        bound: &BoundActor,
    ) -> Result<Vec<emo_collab::SessionFacts>, CollabError> {
        let actor = self.resolve(bound)?;
        Ok(self.authority.sessions_for(&actor))
    }

    /// Drop every transient payload and approval. A daemon restart keeps no
    /// session body, so a restarted session fails closed and the owner must
    /// re-read the live channel message.
    pub fn restart(&mut self) {
        self.authority.restart();
    }

    /// Resolve a bound actor to the acting identity, proving it is enrolled
    /// and not revoked.
    fn resolve(&self, bound: &BoundActor) -> Result<ActorId, CollabError> {
        let actor = match bound {
            BoundActor::Owner(actor) | BoundActor::Harness(actor) => actor.clone(),
        };
        // `is_active` is what rejects an unknown or revoked actor. The owner
        // is bootstrapped, so it is active by construction.
        if !self.authority.is_active(&actor) {
            return Err(CollabError::ActorNotEnrolled);
        }
        Ok(actor)
    }

    /// Prove the caller is the bound owner.
    fn require_owner(&self, actor: &ActorId) -> Result<(), CollabRefusal> {
        match self.owner() {
            Some(owner) if &owner == actor => Ok(()),
            Some(_) => Err(CollabRefusal::NotOwner),
            None => Err(CollabRefusal::UnknownActor),
        }
    }
}

/// Map a reference-model error to a transport refusal.
fn map_refusal(error: CollabError) -> CollabRefusal {
    match error {
        CollabError::ActorNotEnrolled | CollabError::ActorRevoked => CollabRefusal::NotEnrolled,
        CollabError::InvalidInput(_) => CollabRefusal::ActorMismatch,
        _ => CollabRefusal::UnknownActor,
    }
}

/// The operation id an owner uses to enroll a harness actor.
pub fn enrollment_operation_id(adapter_id: &str) -> OperationId {
    OperationId::new(format!("enroll-{adapter_id}")).expect("enrollment id is not empty")
}

/// The operation id used to create a session.
pub fn create_session_operation_id(session_id: &SessionId) -> OperationId {
    OperationId::new(format!("create-{session_id}")).expect("session id is not empty")
}

/// The operation id used to propose a handoff.
pub fn propose_handoff_operation_id(handoff_id: &HandoffId) -> OperationId {
    OperationId::new(format!("handoff-{handoff_id}")).expect("handoff id is not empty")
}

/// The operation id used to accept a handoff.
pub fn accept_handoff_operation_id(handoff_id: &HandoffId) -> OperationId {
    OperationId::new(format!("accept-{handoff_id}")).expect("handoff id is not empty")
}

/// The operation id used to approve a delivery.
pub fn approve_delivery_operation_id(delivery_id: &DeliveryId) -> OperationId {
    OperationId::new(format!("approve-{delivery_id}")).expect("delivery id is not empty")
}

/// A collaboration operation built by the daemon on the caller's behalf.
pub fn operation(
    actor: ActorId,
    operation_id: OperationId,
    body: CollabOperation,
) -> CollabRequest {
    CollabRequest {
        contract: emo_collab::COLLAB_CONTRACT_VERSION,
        operation_id,
        actor,
        expected_revision: None,
        operation: body,
    }
}
