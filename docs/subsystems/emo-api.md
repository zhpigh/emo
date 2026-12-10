# emo-api

`emo-api` is the typed application/capability layer shared by `emo-cli` and
`emo-mcp`. It contains no channel transport, credential handling, message store,
or policy decision. Those remain in the resident `emo-daemon`.

## Boundary

```text
emo-cli ──┐
          ├── emo-api ── local Unix-socket IPC ── emo-daemon ── channels
emo-mcp ──┘
```

The dependency direction is deliberate: adapters depend on `emo-api`, and
`emo-api` depends on `emo-core` plus `emo-daemon`. The daemon does not depend on
`emo-api`, so it cannot accidentally become a client of its own application
layer.

## Operations

`Application` normalizes and executes the shared use cases:

| Method | Result |
| --- | --- |
| `status` | Start time, memory-ring statistics, task-fact count, active waiters |
| `channels` | Configured channel capabilities |
| `read` | Recent in-memory messages matching conversation/cursor filters |
| `wait` / `wait_with_id` | Daemon-side wait for a match or deadline |
| `cancel` | Cancel an active wait by caller-supplied id |
| `send` | Explicit text/file send after client-side shape and file-root checks |

The daemon remains authoritative for the global send switch, channel and
destination allowlists, rate limits, attachment behavior, and channel support.
The explicit CLI command or MCP tool call is the send-confirmation boundary.

## JSON and errors

`emo-api` owns the stable CLI envelope, operation names, error codes, request-id
generation, and CLI exit-code mapping. See
[ADR 0018](../adr/0018-shared-access-layer.md) for the complete contract.

The envelope is emitted by the CLI adapter, not by MCP. MCP returns tool result
JSON and uses the same `error_code` values inside structured tool errors, so a
CLI and MCP caller can branch on the same classification.

## Wait behavior

`wait` sends `Command::WaitMessages` and holds one daemon-side waiter until a
matching ring message arrives, the deadline expires, another caller cancels the
wait id, the client disconnects, or the daemon stops. The daemon enforces 64
active waiters, a 1..=128-byte wait id, and a 1..=300000-ms timeout.

A deadline is a normal `WaitOutcome { messages, timed_out: true }`. Cancellation
and daemon shutdown are typed errors. Waiter slots are released before terminal
responses are queued, so a slow reader cannot pin the registry.

## Tests

`tests/wait.rs` uses a fake channel and a temporary `EMO_HOME` to cover immediate
matches, deadlines, conversation/cursor filtering, wake-up, cancellation,
client disconnect, daemon restart, waiter limits, and bounded subscription
overflow. The overflow cursor is advisory: messages published between overflow
removal and resubscription are not replayed and may be missed. Tests require no
channel credentials or network.

## Stage 2 collaboration contract

The Stage 2 P0 slice adds the local collaboration contract. The normative
decision is [ADR 0017](../adr/0017-unified-collaboration-contract.md). This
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
  `approved` means the owner granted the approval; the owner must also
  *consume* it before the delivery may be sent.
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

### Where the contract lives

The contract types and the deterministic reference model live in the
`emo-collab` crate, which depends on neither `emo-api` nor `emo-daemon`.
`emo-api` re-exports the whole contract, so `emo_api::SessionFacts`,
`emo_api::session::CollabAuthority`, and every other path keep working.

The crate split is what lets the daemon host the runtime authority. The
dependency direction is fixed: `emo-api` depends on `emo-daemon` for the local
IPC client, so the authority cannot live in `emo-api` without a cycle, and it
cannot live in `emo-daemon` either, because `emo-daemon` would then have to
depend on `emo-api`.

### Reference model

`emo_collab::session::CollabAuthority` is a pure, offline reference
implementation of the transition table, the visibility rules, the
compare-and-swap revision check, the single-use owner approval, the TTL
bounds, and the restart semantics. It performs no I/O, holds no channel, and
persists nothing. It exists so the semantics can be tested deterministically
with a caller-supplied clock, without credentials or network access.

The resident daemon remains the only runtime authority. The daemon binds the
calling actor to the authenticated local connection; the actor in a
`CollabRequest` is a transport field, never an identity proof. See
[the daemon's collaboration session section](emo-daemon.md#stage-2-collaboration-sessions)
for the runtime wiring.

### Client calls

`Application` exposes the typed collaboration calls:

| Method | Result |
| --- | --- |
| `collab` | The result of one collaboration operation |
| `collab_sessions` | The metadata of the sessions the credential-identified actor may observe |
| `collab_put_payload` | Stores one transient payload in daemon memory |
| `collab_attach_source` | Binds one inbound channel message body to a session |
| `collab_send` | Sends one delivery whose owner approval was consumed |

Every one of them takes the actor's credential as its argument. The credential
identifies the acting actor to the daemon; it is never derived from the
request body.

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
| Owner approval was granted but not consumed | `approval_required` |
| Owner approval already authorized a send | `approval_replayed` |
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
or a silent re-approval. Terminal session states reject later handoff and
delivery mutations.

### Bounds

- transient payload TTL: five minutes;
- handoff TTL: fifteen minutes;
- owner approval TTL: two minutes.

A daemon restart drops every payload, every approval, every in-memory body,
and the in-memory operation-idempotency table. Metadata that is already
authorized for persistence survives. The next body read returns
`input_unavailable`.

## Tests

- `crates/emo-collab/tests/collaboration_contract.rs` covers the metadata
  allowlist, visibility, unauthorized reads, unauthorized sends, destination
  changes, approval replay and expiry, actor revocation, revision conflicts,
  terminal-state invalidation, returned-result reads, and restart and TTL
  failures.
- `crates/emo-collab/tests/collaboration_canary.rs` proves a collaboration
  body never reaches a written artifact and that the written facts carry
  references and digests only.
- `crates/emo-daemon/tests/collab_e2e.rs` drives the same contract over the
  real IPC socket, against a real daemon and a real channel.
- `crates/emo-store/tests/architecture.rs` fails if a collaboration metadata
  struct gains a body-carrying field.
