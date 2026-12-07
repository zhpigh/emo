# ADR 0004: Unified local collaboration contract

- Status: accepted for the Stage 2 P0 contract
- Date: 2026-12-08
- Scope: metadata contract and offline reference semantics only

## Context

Stage 2 lets one owner coordinate local Harness actors around a task observed
on one channel. The first vertical slice uses one channel conversation, one
human owner, and two explicitly enrolled local Harness instances. The existing
`emo-daemon` remains the only channel owner and the existing CLI/MCP clients
remain stateless access adapters.

The Stage 1 promise still applies:

> emo 客户端不持久化消息。

The existing task-fact database records channel task facts and is not a
collaboration transcript. A collaboration contract must therefore make
references, identity, visibility, handoff, and approval explicit without
creating a second message store or allowing an inbound body to authorize an
operation.

## Decision

### 1. One local authority

`emo-daemon` is the authority for actor enrollment, session transitions,
visibility checks, handoff payload lifetime, owner approval, revision checks,
and channel policy. `emo-api` defines serializable wire types and a pure,
deterministic reference model for those semantics. `emo-api` does not open a
channel, write a store, authenticate a Harness, or approve an external send.

The first slice has no direct model-provider API, remote agent, public relay,
webhook mode, second daemon, or Harness-to-Harness network connection. Claude
Code and Codex are local MCP clients of the same daemon when this slice is
wired into the clients in a later change.

### 2. Session metadata allowlist

The metadata contract is `SessionFacts` in `emo-api`. Its complete allowlist
is:

- opaque `session_id`;
- source channel, conversation, and message references;
- opaque owner and optional assignee actor references;
- explicitly listed participant actor references;
- state;
- monotonic `revision`;
- creation, update, and optional deadline timestamps;
- the last handoff reference;
- delivery metadata containing channel/conversation references, a body digest,
  delivery state, and an optional `SentRef`.

The metadata contract contains no goal, title, summary, transcript, prompt,
result, message body, attachment bytes, filename, mention text, raw platform
event, credential, model reasoning, or Harness diagnostic. The existing
`emo-store` schema remains unchanged by this ADR. Any future durable session
facts require a separate migration review, explicit SQL column allowlist,
canary, and rollback plan.

`HandoffFacts` has its own complete allowlist:

- opaque handoff and session references;
- opaque source actor and target actor references;
- source message references;
- expected output kind;
- creation, expiry, and optional deadline timestamps;
- handoff state;
- monotonic handoff revision.

A handoff payload is identified by an opaque `PayloadId` and is held only in
memory as `SecretBytes`. `PayloadId` is metadata and is not a lookup promise
after TTL or restart. The payload is removed on expiry, actor revocation,
connection loss, or daemon restart.

### 3. Actor and visibility model

An actor is an opaque local `ActorId` with one of these kinds:

- `human_owner`, the local owner who bootstraps the runtime and enrolls actors;
- `harness`, an explicitly enrolled local Harness instance.

The Harness registry identifies an installation adapter. It does not identify
a person and does not grant permission. A Harness actor is bound to its
connection by a short-lived, one-time owner enrollment capability. The
capability is memory-only and revocable. The Unix socket capability remains a
same-OS-user boundary and must not be described as proof of a distinct human
identity.

Visibility is evaluated in the daemon on every read and mutation:

| Scope | Visible data |
| --- | --- |
| `source_body` | owner or current assignee may request the transient source body |
| `metadata` | an explicitly listed participant may see references, state, revision, and timestamps |
| `handoff_payload` | the addressed Harness may read one payload only after accepting its handoff |
| observer | an enrolled actor outside the session receives metadata only and cannot enumerate bodies |

A caller-supplied actor name is not an identity proof. The daemon binds the
actor to the authenticated local connection and re-checks enrollment and
revocation. Inbound bodies, filenames, mentions, attachment keys, and Harness
output are untrusted data. They cannot enroll an actor, widen visibility,
change an assignee, grant approval, select a different destination, or close a
session.

### 4. State machines

Session states are:

- `proposed` after owner creation;
- `assigned` after owner assignment;
- `awaiting_approval` after a Harness result or delivery proposal;
- `resolved` only after the owner-approved delivery is recorded as sent;
- `blocked` when an operator must intervene, including an unknown delivery;
- `expired` after the session deadline;
- `cancelled` after owner cancellation.

Terminal states are `resolved`, `blocked`, `expired`, and `cancelled`. No
operation reopens a terminal session. The valid first-slice path is:

```text
proposed -> assigned -> awaiting_approval -> resolved
                    \-> blocked
proposed|assigned|awaiting_approval -> expired|cancelled
```

Handoff states are `proposed`, `accepted`, `returned`, `declined`, `expired`,
and `cancelled`. Only the current assignee may propose a handoff. Only the
addressed actor may accept, decline, or return it while the session is active.
Acceptance exposes the transient payload to that actor. Returning a payload
moves the session to `awaiting_approval`; it does not authorize a send. A
caller-supplied handoff deadline is capped by the fifteen-minute TTL. Cancelling,
blocking, or expiring a session invalidates its open handoffs and drops their
transient payloads. The owner may read a returned transient result through the
handoff reference and must create a fresh owner payload before proposing a
delivery.

Delivery states are `proposed`, `approved`, `sent`, `rejected`, and `unknown`.
The daemon records a known refusal as `rejected` and an ambiguous platform
result as `unknown`. Only `sent` permits resolution. `unknown` is a stable
failure state and must not trigger an automatic retry or silent re-approval.

### 5. Revisions, operation ids, and revocation

Every mutating request carries an `operation_id` and an optional
`expected_revision`. The daemon atomically checks actor authorization,
revocation, session state, destination binding, and expected revision before
applying the transition. A mismatched revision returns `revision_conflict`.

An operation id with the same actor, revision precondition, and operation
payload is idempotent. Reusing an operation id for different request data
returns `operation_id_reused`. The operation table is in-memory in this P0
reference model and must not become a body-bearing ledger. Opaque references
and source references are validated on wire deserialization and before session
metadata is created.

Revoking an actor immediately rejects all later operations from that actor
with `actor_revoked`. Revocation never transfers ownership automatically and
never authorizes a pending handoff. An owner must explicitly reassign or
block the session.

Owner approval is bound to one session, one delivery, one destination, and one
transient body digest. Approval material is memory-only, expires, and is
consumed once before the daemon calls a channel adapter. Recording a platform
outcome also requires that consumed approval and the bound transient digest.
Replaying it returns `approval_replayed`. A changed body or destination returns
`approval_binding_mismatch` or destination policy failure.

### 6. Expiry and restart semantics

The reference bounds are:

- transient source and handoff payload TTL: five minutes;
- handoff TTL: fifteen minutes;
- owner approval TTL: two minutes.

The daemon may use tighter bounds, but it must preserve the failure semantics.
An expired payload returns `input_unavailable`. An expired handoff returns
`handoff_expired` and cannot be accepted. An expired session returns
`session_expired` and cannot be reopened. A daemon restart drops all payloads,
approval material, in-flight delivery bindings, and the in-memory
operation-idempotency table while retaining only metadata that is already
authorized for persistence. The next body read returns `input_unavailable`; no
body reconstruction or hidden replay is allowed.

### 7. Typed error contract

The stable error codes are:

`session_not_found`, `actor_not_enrolled`, `actor_revoked`,
`visibility_denied`, `invalid_transition`, `revision_conflict`,
`handoff_not_target`, `handoff_expired`, `handoff_not_found`,
`input_unavailable`, `approval_required`, `approval_replayed`,
`approval_expired`, `approval_binding_mismatch`, `session_expired`,
`delivery_outcome_unknown`, `operation_id_reused`, `unsupported_contract`,
`invalid_input`, and `internal_error`.

Machine clients match codes, not diagnostic prose. Diagnostics never echo
bodies, credentials, tokens, raw plugin errors, or untrusted paths.

### 8. Compatibility and boundary

The contract uses `collab_contract: 1` alongside the existing newline JSON IPC
protocol. Existing channel envelopes, `MessageView`, `read_messages`,
`send_message`, CLI behavior, MCP behavior, and published binaries are not
changed by this ADR. The P0 implementation only adds `emo-api` wire types and
the offline reference model plus tests. Wiring new IPC commands, MCP tools,
CLI commands, durable session facts, or real Feishu traffic requires a later
implementation slice and compatibility review.

The first slice does not add a generic goal engine, fan-out, cross-channel
sessions, attachments, broadcast, scheduled dispatch, automatic target
discovery, remote Harnesses, persistent transcripts, or plugin hot reload. It
does not merge WeChat with WeCom and does not weaken the isolated unlocked
host requirement for personal WeChat.

## Consequences

- A session can coordinate work without requiring a shared durable transcript.
- A Harness can receive only an explicitly addressed transient handoff.
- Restart and memory eviction are visible failures, so the owner can re-read
  the live channel message and make a new explicit decision.
- The reference model can be tested with deterministic clocks and a fake
  channel without credentials or network access.
- Adding a persistent collaboration ledger or a new body carrier requires a
  new ADR and privacy review.
