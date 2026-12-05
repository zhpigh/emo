# Orca worker interruption recovery

## Scope and current hook

This is a narrow development-process recovery contract. It does not change emo
runtime code, dispatch a second worker, or automate worker supervision.

**Native escalation is the current recovery hook.** Orca has no worker-stopped
event. Do not create polling automation, a watch script, or a claimed
worker-failure webhook. Act only when native escalation, a coordinator message,
or an explicit owner request provides a recovery trigger.

Silence, a startup timeout, or `unverifiable` liveness does **not** mean the
worker exited. Unknown liveness never authorizes an automatic stop, release,
retry, abandonment, or replacement.

## Read-only triage

On escalation, first run both commands for the affected Dispatch:

```sh
orca orchestration worker-show --dispatch <dispatch-id> --full --json
orca orchestration worker-read --dispatch <dispatch-id> --source auto --limit 40 --json
```

Confirm, from the evidence rather than assumptions:

- Task and Run identity;
- worker `state` and `stage`;
- liveness (`live`, `exited`, or `unverifiable`);
- `terminalState` / resource release state;
- `lastError` or `lastFailure` and the failure kind;
- the last verified output and whether the original task is complete.

`worker-read` may fail for a Dispatch that never started. Record that result;
it is not permission to invent progress or to retry blindly.

The repository helper performs a read-only inspection and reports disk and
retry-chain evidence. It probes the CLI filesystem before checking for the
`orca` executable or requiring `jq`, so local disk evidence is still printed
when the Orca CLI is unavailable; it then exits nonzero without querying Orca.
It only suggests continuation or release when the snapshot supports it:

```sh
scripts/dev/worker-recovery.sh --dispatch <dispatch-id>
scripts/dev/worker-recovery.sh --help
```

It prints worker state, liveness, terminal state, `dispatch.hostScope`,
`failureCount`, `retryOfDispatchId`, and an error category such as `ENOSPC`.
Raw Orca errors and transcripts may contain credentials, so the helper never
prints them. Worker and Dispatch lifecycle evidence must agree; a ready worker
on a failed Dispatch is escalation-only. The ready/dispatched naming pair is the
normal active-assignment exception. It probes `worker-read` availability with a
one-row limit and discards both output streams. It reports `df -Pk` space for the CLI's current
filesystem; for a remote dispatch, check the failing filesystem on that host.

The helper never prints `worker-start`: one Dispatch snapshot cannot establish
that the cause changed, that the attempt is the newest in its chain, or that
its original placement is still usable. `below-limit` describes only the
reported count, not permission to retry. The coordinator verifies these
conditions separately. A release suggestion is limited to a locally owned,
settled failed start with confirmed exit and a reclaimable terminal. Remote or
ambiguous release cases go back to the coordinator. No suggested command is
executed. The contract tests verify that only the read-only `worker-show` and
`worker-read` Orca commands are invoked, and include a hermetic `PATH` fixture
with no `orca` executable that still requires local disk evidence and a safe
nonzero exit:

```sh
scripts/dev/test-worker-recovery.sh
```

## Host fault and ENOSPC

For `hostFault`, `ENOSPC`, or “No space left on device”, run `df -h` first and
identify the filesystem that is full. Report available space and mount point
before proposing recovery.

If space is insufficient, report the available space and mount point, then wait
for explicit owner approval before any cleanup. Without that approval, stop and
report; notification alone is not approval. Cleanup is limited to
emo-generated, confirmed-idle Rust `target` directories or temporary review
build caches whose owner and contents are known. Never delete source,
credentials, chat records, Orca coordination state, user data, or an active
worker workspace. Do not clean a path merely because its name looks temporary.
If no path is confirmed emo-generated and idle, stop and report the blocker.

Disk space recovery does not itself prove the worker stopped. Re-run the
read-only triage after the cause changes.

## Recovery decision table

| Confirmed state | Next action | Guard |
| --- | --- | --- |
| Consistent active assignment (`state=ready`, Dispatch `dispatched`), liveness `exited` | Continue the original task with `orca orchestration send --to dispatch:<id>` | Read recent output first; do not start a duplicate or repeat completed work. |
| Worker/Dispatch lifecycle conflict or unknown evidence | Stop and report; use escalation only | A ready worker on a failed Dispatch is not a recoverable active assignment. |
| Settled failed start, confirmed exit, `terminalState=reclaimable` | Use `orca orchestration worker-release --dispatch <id>` on the owning Orca before replacing resources | Verify ownership and that the worker is not live or ready; follow `release_pending` / `release_unknown` receipts exactly. Never substitute `terminal close`. |
| Failed start, resources released, cause changed, breaker not open | Coordinator retries the **same Task** with `worker-start --retry-of` | Verify the newest failed Dispatch and repeat the original host, worktree placement, and agent. If any are unknown, stop and report. |
| Liveness `unverifiable`, silence, or timeout | Report uncertainty and gather more evidence | Do not infer exit or perform automatic recovery. |
| Worker `live` or still `ready` | Do not duplicate it | Use native escalation or coordinator mail when intervention is needed. |
| Retry-chain breaker open | Stop automatic retries and report | Only an explicit owner request may reopen the same Task; never create a new Task/Run to bypass the breaker. |

Continue a confirmed interrupted, exited assignment without creating a new
Task:

```sh
orca orchestration send --to dispatch:<dispatch-id> \
  --subject "Continue interrupted task" \
  --body "Continue the original task from the last verified state; do not repeat completed work."
```

For a reclaimable failed start, release before replacing its resources:

```sh
orca orchestration worker-release --dispatch <failed-dispatch-id>
```

After the coordinator verifies that the cause changed and the breaker is not
open, retry the same Task from its Run home. Use `--environment local` only
for a verified local placement, or `--on <original-paired-server>` for a
verified paired-server placement:

```text
orca orchestration worker-start --task <same-task-id> --retry-of <newest-failed-dispatch-id> --worktree <same-placement> --agent <same-agent> --environment local
orca orchestration worker-start --task <same-task-id> --retry-of <newest-failed-dispatch-id> --worktree <same-placement> --agent <same-agent> --on <original-paired-server>
```

`--retry-of` does not inherit placement. Verify `dispatch.hostScope` and the
original start options or receipt, including any repo selector needed for a
new worktree. If placement, cause change, or retry-chain evidence cannot be
verified, stop and report rather than falling back to the local host.

## Breaker and ownership

A single `--retry-of` chain permits at most **three failed starts**. After the
third failure the Dispatch circuit-breaks and the Task fails. Stop automatic
retries and report the cause, evidence, and unresolved blocker. Do not create a
new Task or Run, reset the count, or restart to route around it. Only an
explicit owner request may reopen the same Task through its Run's coordinator;
the broken Dispatch and its failure count remain in history.

Record the following on the task item for **every** interruption and recovery
attempt, including unsuccessful ones:

1. Dispatch, Task, Run, and observed time;
2. state, liveness, terminal state, and failure kind;
3. `worker-show` / `worker-read` evidence and any uncertainty;
4. disk evidence when host fault or ENOSPC is involved;
5. action taken (or explicitly “none”) and why it was authorized;
6. result, remaining blocker, and next owner decision;
7. whether the retry-chain breaker advanced or opened.

Repeated failures enter the [Development RSI](development-rsi.md) backlog. Add a
guard, checklist item, or ADR when the same failure class recurs; do not hide it
in chat history alone.
