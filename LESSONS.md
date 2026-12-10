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

- **Seen at least 6×** on hosted Linux CI -- six failing jobs across five runs:
  job 147233445266 (run 47994200574), jobs 147245629156 and 147245629210
  (run 47997895184), job 147612422508 (run 48104492992), job 147980754408
  (run 48209187459), and job 147996628995 (run 48213872196). Each one failed
  at `crates/emo-cli/tests/setup_binary.rs:70` with
  `Os { code: 26, kind: ExecutableFileBusy, message: "Text file busy" }`, and
  in every one of those six checkouts the file still had no `install_executable`
  helper -- it was the original `std::fs::copy` straight onto the final path.
  Line 70 is the `.unwrap()` of the `Command::output()` call, i.e. the line
  that reports the failed `exec`; the copy itself is line 52 and it **succeeded**
  -- the copy is what leaves the writer counted, so the failure shows up on the
  later `exec`, not on the copy.
  This count is a **lower bound, not a total**. The scan is exhaustive for
  2026-12-08 00:00Z to 2026-12-09 03:00Z only. The 2026-12-05 (the day the
  test landed) to 2026-12-08 window was **not** fully scanned: 38 logs were
  grepped with no hits, but 77 more were never grepped. After 2026-12-09
  03:00Z the coverage is a spot check (12 failure jobs, no hits) that does not
  extend past 2026-12-10.
  Finding these six needs the **attempt-scoped** job endpoint.
  `repos/zhpigh/emo/actions/runs/<run_id>/jobs` returns only the *last*
  attempt's jobs and silently drops earlier ones, so it undercounts. Use
  `repos/zhpigh/emo/actions/runs/<run_id>/attempts/<n>/jobs?per_page=100`.
  Run 48209187459 has two attempts: the plain endpoint returns attempt 2's
  five jobs, whose one failure (job 147986064377) is **not** an `ETXTBSY`
  case -- its log contains zero `ExecutableFileBusy`, and a case-insensitive
  grep of "busy" hits **zero** times in it, so the words "Text file busy" and
  "file busy" never appear there. What does appear is the spelling "etxtbsy",
  twice, both times in the `git clone` output listing the branch name
  `fix/setup-binary-etxtbsy`. That job failed in the checkout
  identity check (`actual_checkout_sha` did not match `EXPECTED_SHA`) and ran
  no test step at all. The real `ETXTBSY` failure in that run is
  attempt 1's job 147980754408. Match on the panic signature
  (`kind: ExecutableFileBusy` or `Text file busy (os error 26)`), not on a
  case-insensitive grep of "etxtbsy": the branch name alone matches it.
  Enumerate the attempts by **probing**
  `attempts/1`, `attempts/2`, ... and stopping at the first 404: there is no
  endpoint that lists a run's attempts, and `GET .../runs/<id>/attempts`
  returns 404, so a scan that tries to read an attempt count falls back to
  attempt 1 only -- which is exactly the incomplete case above.
  The six commits those jobs checked out -- read with the contents API by
  ref, which is reliable, unlike grepping a sha out of a job log, where
  several shas appear and the wrong one can be picked -- are
  `6fb5e9d39db6293ad1ebe5af322e32f00555e86e` (job 147233445266),
  `f5d37ff3d63b20a3ae72ca59bc25b4734ccec21b` (job 147245629156, which
  checked out the merge ref `refs/remotes/pull/75/merge`),
  `2cf8bd706dc7534fb0b5f958f9da602b26e79316` (job 147245629210),
  `72ed76c9ab1846f02fc6ae82da8e65071afc12ea` (job 147612422508, which
  checked out the merge ref `refs/remotes/pull/82/merge`),
  `d6f105e74b10303c2f196480f08000195dc3173f` (job 147980754408, which
  checked out the merge ref `refs/remotes/pull/89/merge`) and
  `491c2c8b81394649d54f941c263488596f5cb37e` (job 147996628995). All six
  carry the same `setup_binary.rs` blob,
  `308ca3fb9d7f2a79998bfb078e246f20bcc0cb2d`, which contains no
  `install_executable`; in it line 70 is the `.unwrap()` of
  `Command::output()` and line 52 is the `std::fs::copy`.
  Linux refuses to `exec` an inode whose per-inode write count is still above
  zero, and `close()` does not release that count synchronously: it goes
  through `fput()`, which defers `__fput()` -- the function that calls
  `put_write_access()` -- to task work that is not ordered against the
  following spawn. So the copy's writer can still be counted when the child
  `execve`s the file.
  **Copying to a staging path and renaming it into place does not fix this.**
  A rename only changes the name; it does not change the inode's write count,
  and the count is still released in the deferred `__fput`. Independent
  measurements on real ext4 agree on the relative result, and differ in the
  absolute rate:
  - 24 concurrent threads, 9600 attempts per shape, 13.7 MB source, copy
    primitive `std::fs::copy` (which on Linux goes through
    `copy_file_range`): `copy` failed 39.8% of the time and `copy` +
    `rename` failed 39.3% -- the same rate.
  - 24 concurrent threads, 3 rounds of 3600 attempts per shape, 68 KB
    source, on a different machine and with a different copy primitive:
    `copy` failed 1.78% / 1.86% / 1.89%, and `copy` + `rename` failed
    2.06% / 1.58% / 2.56% -- again the same rate, an order of magnitude
    lower. (This is a *different* measurement from the 68 KB row of the
    sweep table below, which is 2400 attempts per shape on the sweep's own
    harness; the two 68 KB figures come from different harnesses and are not
    expected to agree.)

  The absolute failure rate **depends on the measurement conditions** (source
  file size, copy primitive, source type, concurrency, machine) and is **not
  a property of the code shape**. A sweep over the source size -- same
  harness, same ext4 volume, same 24-way concurrency, 24 × 100 = 2400
  attempts per shape -- gave:

  | source size | `copy` | `copy` + `rename` | `hard_link` |
  | --- | --- | --- | --- |
  | 68 KB | 1.62% | 1.75% | **0.00%** |
  | 512 KB | 9.71% | 10.08% | **0.00%** |
  | 2 MB | 8.62% | 7.75% | **0.00%** |
  | 4.5 MB | 6.29% | 6.12% | **0.00%** |

  That sweep varies the source size, but it does **not** isolate it: its
  sources are `/bin/true` padded with zeroes rather than real ELF binaries
  (only the first four bytes are ELF magic; the page layout differs), it
  used a copy primitive that is a plain `read`/`write` loop, and the ext4
  volume was 95% full while it ran. A separate measurement on a different
  machine, with real ELF sources of 4.5 MB and 20 MB and a copy primitive of
  `std::fs::copy` (which on Linux goes through `copy_file_range`), gave
  49.500% and 26.458% for `copy`, and 42.479% for `copy` + `rename`, with
  `hard_link` at 0.000%.
  So the source size is **one main cause but not all of it**: at the same
  4.5 MB size the two measurements differ by about 8x for the `copy` pair
  (49.500% against 6.29%) and about 7x for the `copy` + `rename` pair
  (42.479% against 6.12%), and that remaining difference is **not
  determined**. The copy primitive, the source type and
  the volume's fullness are all still candidates for it -- an earlier
  attempt to rule the copy primitive out was based on a mistaken premise and
  is **not** a result. These numbers are **not interchangeable** and none of
  them is the failure rate of a code shape.
  **The one result that holds under every measurement condition is that
  `copy` and `copy` + `rename` always fail at comparable rates, while
  `hard_link` is always exactly 0.** That is the conclusion the fix rests
  on.
  To put a binary on disk for execution, either hard link it (no inode is
  written at all, so there is no writer to race) or, when the two paths are
  on different filesystems, copy it in a child process and wait for that
  child before executing: the child has exited and run the deferred `__fput`
  by the time `wait` returns, so the published inode has no outstanding
  writer. That is an ordering guarantee, not a retry or a sleep.
  Never rely on a retry, a sleep, or on ignoring `ETXTBSY`. The `rename`
  itself is not the hazard -- what hurts is a live writer on the published
  path -- but do not rely on a rename either, because in the in-process copy
  it renames an inode that still has its writer counted.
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

## Probing a platform's `stat` spelling

- **Seen 1×** on `master`: `scripts/dev/test-release-package.sh` collected the
  inspected package's state with
  `find ... -exec stat -f '%N %m' {} \; 2>/dev/null | sort || find ... -exec stat -c '%n %Y' {} \; | sort`.
  Two defects stacked. On GNU, `stat -f` is short for `--file-system`, so
  `stat -f '%N %m'` prints a five-line snapshot of the filesystem instead of
  the file's name and mtime; the `Blocks: Free` and `Inodes: Free` counters
  move whenever another process allocates space, so the read-only assertion
  reported a modification that never happened. And the `||` fallback never
  ran, because `find ... -exec ... \;` swallows the utility's failure -- find
  exits 0 even when the utility fails -- so the left side of the pipeline
  always succeeded and the GNU `-c` spelling was dead code.
  Two lessons. First, the BSD and GNU spellings for the same fact are not
  interchangeable, so pick one by probing, and make the probe check the
  **output shape** rather than only the exit status: a GNU filesystem
  snapshot is five lines and starts with `File: "..."`, so a shape check
  rejects it. Second, do not hide a checked command's exit status behind a
  pipe. Note the reason precisely: under `set -o pipefail` a pipeline reports
  the **rightmost non-zero** status, so `cmd | sort || fallback` *does* run
  the fallback when `cmd` fails (measured: `(exit 7) | sort` returns 7 with
  pipefail on and 0 with it off). The fallback is unreachable when the left
  side swallows its own failure, which `find -exec ... ;` does. The `+` form
  propagates the failure instead (`find ... -exec false {} \;` exits 0,
  `... {} +` exits 1, on BSD find, GNU findutils and BusyBox find alike), so
  use it and check the status yourself: capture the output, check the status,
  then sort the captured text.
  A read-only assertion is only worth its cost if it can still fail. Prove it
  with a negative control: a checker that changes only an mtime, and a
  checker that adds a file. Then check that the controls are not vacuous by
  running deliberately weakened variants. Measured, on macOS and on Linux:
  comparing **file names only** is caught, and a comparison that **always
  succeeds** is caught, but comparing **mtimes only** is *not* caught by
  those two controls -- both mutate in a way that survives dropping the file
  names, so a name-blind comparison still sees them. State which weakened
  variants are caught and which are not; do not claim all of them are.
  Finally, keep the granularity limit in view: `%Y` and `%m` are whole
  seconds, so rewriting an existing file's **contents** within the same
  second is invisible to this assertion. That limit is inherent to the
  whole-second format and is not introduced by any one change to it; the
  assertion proves that the file set and the mtimes did not change, not
  that the contents are byte-identical. BSD `stat -f` has no sub-second
  format at all (`stat -f '%y'` is `bad format` on macOS), so a portable
  sub-second check would need a different mechanism.
