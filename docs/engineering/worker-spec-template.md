# Worker spec and timing card

Copy this before dispatch. Keep work notes in the authorized task system. Only
export the numeric PR ID, booleans, and UTC timestamps below; never export spec,
review, or message text, credentials, or private identifiers.

## Dispatch card

- **Outcome and acceptance evidence:** …
- **Acceptance-trap preflight (3 likely traps; if fewer, explain why):**
  1. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
  2. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
  3. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
- **Base SHA / worktree / branch:** …
- **Allowed paths, shared-file owner, non-goals:** …
- **Independent research question / dependency gates / integration order:** …
- **Lightweight validation / heavy-slot owner and exact command:** …
- **First reviewer / PR watch owner / authorized merge owner:** …
- **First reviewable head and timestamp / current reviewed head:** …
- **base_sha / head_sha / cutoff SHA / head-change class / patch-id equivalence (if pure base sync):** …

A worker may start when the outcome, allowed paths, dependency gates and evidence
are clear. A heavy command may start only after the coordinator grants the single
slot. Before requesting merge, record the exact-head review and `just check`
evidence; repeat validation when the head changes.

## Optional local timing ledger

Export one JSON array keyed by PR number. The example covers every field; omit
unknown fields, rather than writing placeholder dates, `null` or zero. Record
fresh UTC timestamps at the event (`date -u +%Y-%m-%dT%H:%M:%SZ` when recording
manually). Verify event attribution and SHA in the task record before export.

```json
[
  {
    "number": 91,
    "requested_at": "2026-12-01T09:30:00Z",
    "spec_ready_at": "2026-12-01T09:35:00Z",
    "queued_at": "2026-12-01T09:35:00Z",
    "worker_started_at": "2026-12-01T09:40:00Z",
    "first_handoff_at": "2026-12-01T10:00:00Z",
    "review_started_at": "2026-12-01T10:05:00Z",
    "first_review_pass": false,
    "rework_rounds": 1,
    "base_sync_count": 0,
    "base_sync_equivalence": true,
    "reviewed_at": "2026-12-01T10:10:00Z",
    "fix_requested_at": "2026-12-01T10:20:00Z",
    "fix_ready_at": "2026-12-01T10:37:00Z",
    "review_cycle_complete": true,
    "blocked": [{"start": "2026-12-01T10:22:00Z", "end": "2026-12-01T10:30:00Z"}]
  }
]
```

Use `review_cycle_complete: true` only if the owner can account for change
requests from all review channels through merge. Supply `blocked` only if the
full request-to-merge window was tracked, including `requested_at`. Sort spans
by start and merge overlaps;
`[]` denotes a fully observed PR with no blocked interval.

Pass the local ledger as the fourth argument to the collector documented in
[Development speed](development-speed.md). The report emits derived metrics,
not the ledger itself. Unmatched PR numbers are ignored for that window. Matched
rows must follow lifecycle order and stay within the request-to-merge bounds;
invalid matched metadata fails collection rather than producing a duration.
