## Summary

<!-- What changed and why? State the operator/developer outcome. -->

## Goal and success evidence

<!-- Falsifiable goal, baseline, acceptance evidence, and rollback condition. -->

## Scope and non-goals

<!-- Crates/surfaces changed; explicit exclusions. -->

## RSI stage

- [ ] Goal and acceptance criteria are written.
- [ ] Plan names risks, negative tests, and rollback.
- [ ] Implementation preserves the product invariants.
- [ ] Local and CI verification are complete.
- [ ] Independent review is complete or explicitly requested below.
- [ ] Repeated findings have a guard, ADR, baseline, or owned checklist item.
- [ ] Retrospective/backlog follow-up is recorded when applicable.

## Risk and invariant check

- [ ] No message body/text/content/payload is persisted or logged.
- [ ] No credential or telemetry is introduced.
- [ ] One resident daemon owns channel connections; CLI/MCP remain stateless.
- [ ] Channel traffic remains outbound-only.
- [ ] Untrusted input fails closed and is bounded.
- [ ] WeChat and WeCom remain separate in id, config, credentials, state,
      destinations, docs, and status semantics.

Complete the detailed [independent review checklist](https://github.com/zhpigh/emo/blob/master/docs/engineering/review-checklist.md).
For N/A items, record the reason in the review notes.

## Verification

<!-- Exact commands and results. Required before ready-to-merge:

just check
cargo build --workspace

Include CI run URL and the exact head SHA. After merging current master,
rerun both commands and update this section. -->

- [ ] `just check`
- [ ] `cargo build --workspace`
- [ ] `Completion gate and workspace build` green on the exact current head SHA
- [ ] Current `master` merged, not behind or conflicting, and non-regression gate rerun
- [ ] No unresolved review threads; approval belongs to the current head
- [ ] Read-only `scripts/dev/check-merge-readiness.sh <pr-number>` result recorded

## Independent review focus

<!-- Name the independent reviewer and the highest-risk paths. A named reviewer
is required for security boundaries, credentials, store schema, channel
transports, and CI/gate changes. A push invalidates old review evidence; request
fresh review on the new head. Do not mark your own review as independent. Link
findings and responses. -->

## Docs, guards, and rollout

<!-- Docs/index/ADR/baseline updates; guard links; rollout and rollback. -->

## Follow-up backlog

<!-- Owner and verification for accepted risk or deferred work. -->

🤖 Generated with [Claude Code](https://claude.com/claude-code)
