# emo-api

`crates/emo-api` is the shared typed access layer. It owns serializable
request, result, and error types so `emo-cli` and `emo-mcp` cannot drift into
two different contracts.

It is a leaf crate. It does not open a channel, own a store, authenticate a
client, or approve an external send. `emo-daemon` does not depend on it, so
there is no dependency cycle and the daemon stays the sole policy authority.

## Stage 1 use cases

- daemon status;
- channel capability listing;
- message read;
- message send;
- daemon-side message wait;
- wait cancellation.

## Stage 2 collaboration contract

The Stage 2 P0 slice adds the local collaboration contract. The normative
decision is [ADR 0004](../adr/0004-unified-collaboration-contract.md). This
page describes the code.

### Types

- `SessionId`, `HandoffId`, `ActorId`, `OperationId`, `PayloadId`,
  `DeliveryId`, `ApprovalId`: opaque references. Each is non-empty and at
  most 128 bytes.
- `ActorKind`: `human_owner` or `harness`.
- `Visibility`: `metadata`, `source_body`, `handoff_payload`.
- `SessionState`: `proposed`, `assigned`, `awaiting_approval`, `resolved`,
  `blocked`, `expired`, `cancelled`.
- `HandoffState`: `proposed`, `accepted`, `returned`, `declined`, `expired`,
  `cancelled`.
- `DeliveryState`: `proposed`, `approved`, `sent`, `rejected`, `unknown`.
- `SessionFacts`, `HandoffFacts`, `DeliveryStatus`, `ApprovalGrant`: the
  complete metadata allowlist. There is no goal, title, summary, transcript,
  prompt, result, body, filename, mention, or raw event field.
- `CollabOperation`: the revisioned operation set.
- `CollabRequest`: operation id, calling actor, optional expected revision,
  and the operation.
- `CollabResult`: the metadata a caller may see.
- `CollabError`: the typed failure set with stable codes.

`COLLAB_CONTRACT_VERSION` is `1`. The contract sits alongside the existing
newline JSON IPC protocol; it does not change that protocol, the channel
envelopes, `MessageView`, or any published CLI or MCP behavior.

### Reference model

`emo_api::session::CollabAuthority` is a pure, offline reference
implementation of the transition table, the visibility rules, the
compare-and-swap revision check, the single-use owner approval, the TTL
bounds, and the restart semantics. It performs no I/O, holds no channel, and
persists nothing. It exists so the semantics can be tested deterministically
with a caller-supplied clock, without credentials or network access.

The resident daemon remains the only runtime authority. The daemon must bind
the calling actor to the authenticated local connection; the actor in a
`CollabRequest` is a transport field, never an identity proof.

### Failure semantics

| Condition | Code |
| --- | --- |
| Session does not exist | `session_not_found` |
| Actor was never enrolled | `actor_not_enrolled` |
| Actor was revoked | `actor_revoked` |
| Actor may not see the session or body | `visibility_denied` |
| Transition is not valid for the current state | `invalid_transition` |
| Expected revision does not match | `revision_conflict` |
| Actor is not the handoff addressee | `handoff_not_target` |
| Handoff outlived its TTL | `handoff_expired` |
| Transient body or payload is gone | `input_unavailable` |
| Owner approval is missing | `approval_required` |
| Owner approval was already consumed | `approval_replayed` |
| Owner approval outlived its TTL | `approval_expired` |
| Owner approval is bound to a different body | `approval_binding_mismatch` |
| Destination does not match the session source | `destination_mismatch` |
| Session outlived its deadline | `session_expired` |
| Delivery outcome is unknown | `delivery_outcome_unknown` |
| Operation id was reused for a different operation | `operation_id_reused` |
| Contract version is unsupported | `unsupported_contract` |

`actor_revoked`, `approval_replayed`, `approval_expired`,
`approval_binding_mismatch`, and `delivery_outcome_unknown` are never
retryable. An unknown delivery outcome must not trigger an automatic resend
or a silent re-approval.

### Bounds

- transient payload TTL: five minutes;
- handoff TTL: fifteen minutes;
- owner approval TTL: two minutes.

A daemon restart drops every payload, every approval, every in-memory body,
and the in-memory operation-idempotency table. Metadata that is already
authorized for persistence survives. The next body read returns
`input_unavailable`.

## Tests

- `tests/collaboration_contract.rs` covers the metadata allowlist, visibility,
  unauthorized reads, unauthorized sends, destination changes, approval
  replay and expiry, actor revocation, revision conflicts, and restart and
  TTL failures.
- `tests/collaboration_canary.rs` proves a collaboration body never reaches a
  written artifact and that the written facts carry references and digests
  only.
- `crates/emo-store/tests/architecture.rs` fails if a collaboration metadata
  struct gains a body-carrying field.
