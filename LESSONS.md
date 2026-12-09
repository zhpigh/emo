# Lessons

## `Seen N×` convention

Use `Seen N×` for a repeated, harmless event that should be observable without
producing one log line per occurrence. Examples: a duplicate platform message
id, a retry with the same correlation id, or repeated suppressed heartbeats.

Rules:

1. Count only within the relevant in-memory scope and reset when that scope is
   intentionally recreated (for example daemon restart).
2. Never include the event body, secret, or full payload in the aggregate log.
3. Keep bounded counters and expiry so dedupe state cannot grow without limit.
4. If the event is not actually known to be a duplicate, say `retry` or
   `possible duplicate`; do not assert `Seen` prematurely.

Current use: Feishu suppresses duplicate `message_id` values and logs
`Seen {count}× duplicate Feishu event`; DingTalk suppresses duplicate `msgId`
values and logs `Seen {count}× duplicate DingTalk event`; QQ suppresses
duplicate event `id` values and logs `Seen {count}× duplicate QQ event`; WeCom
suppresses duplicate `msgid` values and logs `Seen {count}× duplicate WeCom
event`.

## Process test fixtures

- Seen 2×: the broken MCP server fixture failed the `initialize` assertion on
  Linux CI. A child that exits immediately can close stdin before the probe
  writes, so the probe may fail at the write rather than the response read.
  For a missing-response test, have the child read the request before exiting
  and assert the exact missing-response error.

## Executing a freshly copied binary

- **Seen 3×** on hosted Linux CI (runs 47997895184, 48104492992, and 48209187459;
  three runs, four `ubuntu-latest` job occurrences): `crates/emo-cli/tests/setup_binary.rs`
  failed at the `Command::output()` unwrap with `ETXTBSY` ("Text file busy")
  right after the `emo` binary was put on disk with `std::fs::copy`. The job id
  is what pins an occurrence down: run 47997895184 jobs 147245629156 and
  147245629210, run 48104492992 job 147612422508, and run 48209187459 job
  147980754408.
  Two of those runs were re-run afterwards, so their final conclusions read as
  something else: run 48104492992 ended `cancelled` (the macOS FFI job was
  cancelled, the re-run completion gate passed), and run 48209187459's second
  attempt failed on the checkout identity assertion rather than on this test.
  `gh run view <run> --log-failed` serves only a run's latest attempt, so on
  those two runs it reports no `ETXTBSY` at all; the job ids above are the
  reliable pointer.
  The kernel rule behind that error is confirmed by a positive control: Linux
  refuses to `exec` a file whose inode still has an open writer.
  The exact mechanism that makes the failure intermittent was not isolated. An
  independent stress measurement on real Linux could not tell the
  copy-onto-the-final-path form and the copy-to-a-staging-path-then-`rename`
  form apart, so `rename` is not known to remove the race, and the earlier
  claim that the rename publishes an inode that is no longer held open for
  writing is not established by that measurement.
  The staging-then-`rename` form is kept because it has not been shown to be
  worse than copying straight onto the final path, which makes it the
  conservative shape while the mechanism is unknown; it is not a proven fix.
  Never rely on a retry, a sleep, or on ignoring `ETXTBSY`.

## Test readiness

- **Seen 6×** across 200 full WeCom suite runs in the PR #13 review (4 at
  base, 2 at the reviewed head): a TCP accept was mistaken for a subscribed
  session. Wait for the channel's connected state before injecting a frame,
  and assert the expected reconnect before shutdown.
- **Seen 2×** in X PR #32 review: paused-clock polling regressions first
  asserted the advanced cursor instead of the persisted pre-request replay
  checkpoint, then clock advances were found to race the poller's next sleep
  registration. Assert the documented checkpoint semantics and advance only
  until the expected request is observed.

## YAML mutation validation

- **Seen 5×** in exact-head Harness reviews: validation accepted configuration that
  setup later mutated through root merges, document-root aliases, consumer-equivalent
  YAML 1.1 key collisions (including single-letter boolean aliases), or inherited
  includes. Validate the complete effective-configuration and mutation-observation
  path, including tagged roots,
  consumer key identities, and include-bearing ancestors, and add a hermetic
  no-write regression for every accepted shape that could propagate or override an
  insertion.

## SQLite shutdown and benchmark scans

Seen 2× or more: benchmark CLI tests failed before guard evaluation when the
canary scan raced with SQLite sidecar cleanup. Aborting the async waiter does
not stop a running `spawn_blocking` write. Stop taking new events, wait for
started writes before releasing the home lock, and keep the canary scan
fail-closed rather than skipping files that disappear.

## Same-name Harness entry replacement

- **Seen 2×** in the Claude Code and Codex install contracts: the renderer
  replaced an existing same-named `emo` entry instead of failing closed, so a
  rerun could silently rewrite a user's own MCP server entry — changing the
  command, dropping `env.EMO_HOME`, or removing approval and tool-filter
  fields. Every client now refuses a differing entry with
  `existing emo entry differs; review it manually`. Claude Code and Codex
  preserve the exact original bytes for a matching entry. Test conflicts and
  reruns offline, and keep a typed conflict error separate from an unsupported
  or uninitialized config so setup can enforce `--strict` before writing.

## Setup permission replay

- **Seen 9×** in isolated setup reruns: guide creation honored `umask 077`,
  but the unchanged-content path assigned the planned `0644` mode. Treat
  planned permissions as a ceiling for existing targets; test both unchanged
  and replaced bytes without changing the test runner's process-wide umask.
  Undo only actual mutations: the plan is not the preimage, and another
  writer's edit after commit is not ours to roll back.

## Ambiguous client configs

- **Seen 1×** in setup: an alternate config file or a sibling runtime/local
  layer made the default behavior abort the whole run, so a healthy client
  next to one ambiguous client was never configured. Detect ambiguity before
  planning a client's writes; by default isolate that client, report the
  reason without echoing configuration contents, and keep writing the healthy
  clients. Expose an explicit `--strict` that preserves the fail-closed
  behavior before any write, and recheck under the setup lock so a layer
  introduced after planning still fails before the first write.

## Verifying against a base that does not compile

- **Seen 2×** on integration base `4ef5bee`: `emo-daemon`, `emo-api` and
  `emo-cli` each failed to compile, so a change touching `emo-cli` could
  not be type-checked or tested at all. Confirm the base break first by
  stashing the local change and rebuilding, then patch the base locally and
  only for the duration of the check, and revert the patch before
  committing. Keep the break inventory in the seam note so the integration
  owner sees exactly what is not this change's defect. When the machine also
  has a single heavy compile slot reserved by the integrator, do not contend
  for it: run only static checks (`rustfmt --check`, `bash -n`,
  `git diff --check`) and use branch-scoped hosted CI for the build/test
  evidence. Never commit the temporary base patches.

## Releasing a flock home lock

Seen 2× or more: a second `start()` on one home failed with `emo-daemon is
already running for this home` after the first daemon had already shut down.
A `flock` lock belongs to its open file description, so a child that inherits
the locked descriptor across `fork` keeps the lock alive for as long as it is
between `fork` and `exec`. Closing the descriptor does not release it. Unlock
the description explicitly before closing it, and assert that a replacement
owner acquires the home immediately after shutdown.

Two traps when testing this. `Command::spawn` returns only after the child
has exec'd, so a child parked in `pre_exec` needs its own thread plus a
handshake byte, and the caller must release the child before joining that
thread. And a test that parks the child in `pre_exec` inherits *every*
descriptor the parent has open, so the parent must not hold descriptors that
the test asserts on afterwards.
