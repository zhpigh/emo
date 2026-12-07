## Summary

<!-- What changed and why? State the operator/developer outcome. -->

## Goal and success evidence

<!-- Falsifiable goal, baseline, acceptance evidence, and rollback condition. -->

### Acceptance-trap preflight

<!-- Record the three most likely traps (or explain why fewer apply). Metadata and
failure categories only: never include message bodies/content, credentials,
account data, or real content. For each, fill every field; reviewer starts here. -->

1. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
2. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …
3. Trigger: …; expected failure behavior: …; negative/boundary test: …; invariant: …; reviewer-first path: …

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

- **base_sha (at first reviewable head):** …
- **head_sha (first reviewable head):** …
- **Cutoff SHA (single final base cutoff):** …
- **Head-change class since reviewed head:** `none` / `substantive` / `pure base sync` / `unclassified`
- **Pure base-sync patch-id equivalence:** old patch-id …; new patch-id …; equivalent: yes/no/not applicable
- **Targeted independent review for pure base sync:** named reviewer …; checked base delta, overlapping files, and conflict resolution …

<!-- Link the negative/boundary test or CI result for each acceptance trap above;
missing evidence blocks ready-to-merge. If the patch-id cannot be proved equal,
treat the head as substantive. -->

<!-- Exact commands and results. Required before ready-to-merge:

just check
cargo build --workspace

Include CI run URL and the exact head SHA. After merging current master,
rerun both commands and update this section. -->

- [ ] `just check`
- [ ] `cargo build --workspace`
- [ ] Emo exact-head hosted CI green on the final head commit
- [ ] Emo current-base-plus-head hosted CI green on the final candidate
- [ ] Current `master` merged and non-regression gate rerun
- [ ] Fresh independent exact-head review complete; unresolved review threads clear
- [ ] GitHub-required check status recorded separately (live 2026-12-06: `Greptile Security` only)

<!-- Emo's exact-head/integration CI, just check, unresolved-thread, and independent
review gates are non-waivable project policy; they are not all GitHub-required
checks. Draft status and Greptile blockers remain separate. -->

## Independent review focus

<!-- Name the reviewer and the highest-risk paths. Link findings and responses.
Do not mark your own review as independent. -->

## Docs, guards, and rollout

<!-- Docs/index/ADR/baseline updates; guard links; rollout and rollback. -->

## Follow-up backlog

<!-- Owner and verification for accepted risk or deferred work. -->

🤖 Generated with [Claude Code](https://claude.com/claude-code)
