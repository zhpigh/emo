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

- **Seen 3×** on hosted Linux CI (runs 47997895184 job 147245629210,
  48104492992 job 147612422508, and 48209187459 job 147980754408): the
  `crates/emo-cli/tests/setup_binary.rs` test that copies the built `emo`
  binary and then executes it failed at the `Command::output()` unwrap with
  `ETXTBSY` ("Text file busy"). Linux refuses to `exec` an inode whose
  per-inode write count is still above zero, and `close()` does not release
  that count synchronously: it goes through `fput()`, which defers `__fput()`
  -- the function that calls `put_write_access()` -- to task work that is not
  ordered against the following spawn. So the copy's writer can still be
  counted when the child `execve`s the file.
  **Copying to a staging path and renaming it into place does not fix this.**
  A rename only changes the name; it does not change the inode's write count,
  and the count is still released in the deferred `__fput`. Measured on real
  ext4 at 24 threads, `copy` failed 39.8% of the time and `copy` + `rename`
  failed 39.3% -- the same rate.
  To put a binary on disk for execution, either hard link it (no inode is
  written at all, so there is no writer to race) or, when the two paths are
  on different filesystems, copy it in a child process and wait for that
  child before executing: the child has exited and run the deferred `__fput`
  by the time `wait` returns, so the published inode has no outstanding
  writer. That is an ordering guarantee, not a retry or a sleep.
  Never rely on a retry, a sleep, on ignoring `ETXTBSY`, or on a rename.
  Beware of symlinks too: on Linux `current_exe()` resolves a symlink to its
  target, which moves a sibling-binary lookup to the build directory and can
  silently change what the test verifies.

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
