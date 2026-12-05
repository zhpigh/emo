# Performance backlog

Ranked next-slice candidates. Entries record measured intent, not decisions;
nothing here is implemented until its slice starts. Deep optimizations stay out
of the build until their ADR and owner decision exist.

## Deferred to later slices (from the performance RSI report)

| Candidate | Expected gain | Why deferred | Slice |
| --- | --- | --- | --- |
| `emo.batch` (whitelisted action sequences) | Very high: fewer model rounds per task | Whitelist contents need owner decision; permission model is nontrivial | Week 6 |
| Stable `conversation_ref` / `message_ref` handles | High: less token overhead, no repeated id parsing | `REF_EXPIRED` auto-remap semantics need owner decision | Week 5 |
| Incremental event subscription | High: replaces polling | Ordering, dedupe, and backpressure design needed | Week 7 |
| Parallel channel queries | Medium-high: max-of-channels replaces sum | Merge and rate-limit semantics per channel | Week 8 |
| Warmup / connection pool | Medium: cold-start improvement | Token refresh and platform connection limits | Week 8 |
| Fast mode (`detail=fast`) | Medium: skip optional rich metadata | Must never skip send confirmation; needs explicit parameter design | Week 9 |
| Per-stage timing spans + flame graphs | Indirect: closes the bottleneck-location step | Instrumentation cost must fit the desktop_status budget | Week 2 (follow-up) |
| A/B delta confidence intervals | Medium: statistical rigor for keep/reject | Simple deterministic tolerance ships first; bootstrap CI later | Week 10 |
| Experience templates (action sequences only) | Potentially high | Owner decision: persistence allowed? must never contain bodies | Unscheduled |

## Open questions requiring owner decisions

1. `emo.batch` action whitelist: which tools may be composed (ADR for batch
   mechanism pending owner input).
2. `REF_EXPIRED` handling: is automatic remapping allowed, or must every
   expired ref return an explicit error under the proposed "no silent
   re-lookup" boundary (no ADR accepted yet)?
3. Online-mode test accounts: ownership and quota for Feishu, DingTalk, QQ,
   WeCom test credentials.
4. GUI/AX channel in first-round benchmarks: which clients, and does the
   fragile AX path belong in the guarded SLO set?
5. e2e Harness choice: which Harness runs first (report suggests Claude Code,
   then Codex).

## How this file is maintained

Candidates are ranked by stage cost × call frequency once per-stage spans land
(see [perf-observability](perf-observability.md)). Until then,
whole-call p95/p99 deltas from benchmark reports drive ordering. An entry
leaves this list when its slice starts with its own ADR, and the ADR links
back here.
