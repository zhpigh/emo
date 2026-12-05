# Independent review checklist

Use this checklist for every PR. Check an item only when the diff and evidence
support it; use N/A only with a short reason. Findings should be classified as
confirmed, plausible, or rejected and prioritized P0–P3:

- **P0:** immediate compromise or data loss; blocks merge.
- **P1:** serious security, correctness, or availability defect; blocks merge.
- **P2:** bounded defect or missing guard; fix or explicitly accept with owner.
- **P3:** cleanup or documentation improvement.

## 1. Fail-closed configuration

- [ ] Missing, malformed, empty, or unsupported security-relevant configuration
      denies the operation instead of selecting a permissive fallback.
- [ ] Unknown configuration fields are rejected where typo-silent behavior would
      weaken a boundary (`deny_unknown_fields` or an equivalent strict parser).
- [ ] Optional defaults are documented and do not widen channel, recipient,
      filesystem, network, or desktop access.
- [ ] Partial environment-variable reads and credential construction errors do
      not leave usable secret bytes behind or expose them in errors.
- [ ] Negative tests cover the fail-closed path, not only the valid path.

## 2. Queue acknowledgement and confirmation order

- [ ] A frame, callback, or message is acknowledged only after the bounded
      queue accepts it.
- [ ] Resume cursors, dedupe reservations, and sequence numbers advance only
      after successful enqueue; full queues can replay rather than silently
      lose the item.
- [ ] Failure paths roll back reservations and return a retryable or explicit
      error without committing a false success.
- [ ] Queue capacity, backpressure, and drop/replay behavior are tested.
- [ ] ACK writes and other socket operations are bounded so a stalled peer
      cannot pin the task indefinitely.

## 3. Credential zeroization and redaction

- [ ] Secrets use a zeroizing/redacting wrapper and never derive a debug value
      that reveals bytes.
- [ ] Tokens, app secrets, signed URLs, authorization headers, and capability
      files are absent from logs, errors, fixtures, reports, and test artifacts.
- [ ] Transport errors remove URLs and headers before crossing a trust boundary.
- [ ] Redirects cannot forward credentials to an unapproved host.
- [ ] Canary tests exercise real daemon/client paths, including error paths.

## 4. CLI, daemon, and MCP wiring

- [ ] CLI and MCP request/response types match the daemon IPC contract.
- [ ] New commands require the daemon capability and apply the same policy,
      size, rate, and channel/conversation checks as existing commands.
- [ ] Error categories and status semantics remain distinct end to end.
- [ ] Setup and onboarding fail closed when a required binary, store, socket,
      or MCP handshake is unavailable.
- [ ] Lock ordering and startup sequencing preserve the single-daemon model.
- [ ] Help text, installed guides, subsystem docs, and privacy canaries cover
      the new surface.

## 5. MIME and boundary parsing

- [ ] Every inbound body, header, filename, mention, attachment key, and ID is
      treated as untrusted data.
- [ ] Parsers enforce byte, header, part, depth, and collection limits before
      allocation or expensive work.
- [ ] CR, LF, CRLF, NUL, bare carriage returns, duplicate headers, and encoded
      values cannot inject headers or terminate a protocol early.
- [ ] Truncation and slicing use character boundaries; malformed UTF-8 or
      offsets fail closed without panicking.
- [ ] Attachment digests bind the bytes actually sent, not caller-supplied labels.
- [ ] Reply targets come from validated conversation identity, not an
      attacker-controlled `Message-ID` or cached target alone.

## 6. Candidate effective report

- [ ] Benchmark and guard reports identify the exact commit, schema, machine,
      scenario, variant, sample count, and canary result.
- [ ] The report exposes the effective thresholds, exclusions, tolerance, and
      selected baseline/candidate values used by the decision.
- [ ] Baseline and candidate have the same scenario and schema; missing, null,
      malformed, stale-schema, or mismatched metrics fail closed.
- [ ] A pass cannot be emitted from a partial metric map or a defaulted value.
- [ ] Report output remains metadata-only and is scanned before publication.

## 7. Strict schemas and `deny_unknown_fields`

- [ ] Config, guard, baseline, report, and other machine-readable boundary types
      reject unknown fields when a typo could change security or gating meaning.
- [ ] Forward compatibility is explicit: either versioned and rejected, or
      intentionally ignored with a documented reason.
- [ ] Tests prove unknown fields, duplicate fields where relevant, wrong types,
      and missing required values are rejected.

## 8. Canary coverage

- [ ] Canaries cover daemon logs, CLI/MCP output, temporary files, captured
      stdout/stderr, report artifacts, and the store/home directory.
- [ ] Encoded forms used by the real path, including padded and unpadded
      base64, are scanned.
- [ ] Canary tests traverse the same IPC and channel path as production rather
      than only calling a helper directly.
- [ ] A single canary hit fails the run and redacts the canary from diagnostics.
- [ ] New channels and new output surfaces extend the canary inventory.

## 9. Current-HEAD merge gate and non-regression

- [ ] The PR head SHA being merged is recorded; local HEAD and CI refer to that
      exact SHA.
- [ ] Current `master` is merged into the PR branch before final review; the PR
      is not behind and GitHub reports `MERGEABLE` / `CLEAN`.
- [ ] A branch that is behind, `CONFLICTING`, or `DIRTY` is not merged; resolve
      the base first and rerun the gate.
- [ ] `just check` passes after the merge.
- [ ] `cargo build --workspace` passes after the merge.
- [ ] The required status check `Completion gate and workspace build` is green
      on the current head, not merely green on an earlier commit.
- [ ] Cross-channel, setup, store architecture, and docs tests still pass.
- [ ] Any conflict resolution that changes behavior receives focused review.
- [ ] Pushing a new commit invalidates old CI/review evidence; all required
      checks and independent review are rerun on the new head.
- [ ] Any approval on an older head is treated as stale and re-reviewed (and
      stale approvals are dismissed by GitHub when the owner action is enabled).
- [ ] Unresolved review threads are zero before merge.
- [ ] High-risk changes name an independent reviewer in the PR; self-review is
      not sufficient.
- [ ] The read-only readiness inspector was run, or its N/A reason is recorded:
      [`scripts/dev/check-merge-readiness.sh`](../../scripts/dev/check-merge-readiness.sh).
- [ ] GitHub ruleset/branch-protection enforcement is verified, not assumed;
      pending administrator steps are tracked in
      [branch-protection.md](branch-protection.md).

## 10. Product invariants and data handling

- [ ] One resident daemon owns all channel connections; CLI/MCP stay stateless.
- [ ] Channel traffic remains outbound-only; no webhook/public relay was added
      without an explicit architecture decision.
- [ ] No message body/text/content/payload column or artifact was added.
- [ ] Logs and tests contain references and metadata only.
- [ ] No telemetry or credential was introduced.
- [ ] WeChat and WeCom remain separate channel ids, configs, credentials,
      destinations, docs, and status semantics.

## 11. Worker interruption recovery

- [ ] Recovery changes are read-only by default and do not add polling or claim a
      worker-stopped event/webhook.
- [ ] Silence or `unverifiable` liveness is not treated as confirmed exit.
- [ ] ENOSPC handling checks `df -h` first; any cleanup is owner-approved,
      emo-generated, and confirmed idle.
- [ ] Retries keep the same Task and placement, happen only after the cause
      changes, and never bypass the three-failed-start breaker.

## 12. Review evidence

- [ ] The PR states exact verification commands and results.
- [ ] Negative and boundary tests are linked to the failure class they prevent.
- [ ] Independent findings have a response and a confirming review after fixes.
- [ ] Remaining risk is documented with an owner and follow-up.
- [ ] Repeated findings produce a guard, ADR, baseline, or owned checklist item.
