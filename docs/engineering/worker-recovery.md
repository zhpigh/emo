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

The repository helper performs the same bounded read-only inspection and adds
disk evidence and a suggested next command:

```sh
scripts/dev/worker-recovery.sh --dispatch <dispatch-id>
scripts/dev/worker-recovery.sh --help
```

It prints `state`, `liveness`, `terminalState`, `lastError`, worker-read
availability, `df -h` space for the current filesystem, and one suggested
command. The suggestion is **never executed**. The helper has no delete,
cleanup, retry, release, stop, or send option. Its contract tests use a mock
Orca command and prove that only the read-only `worker-show` and `worker-read`
Orca commands are invoked:

```sh
scripts/dev/test-worker-recovery.sh
```

## Host fault and ENOSPC

For `hostFault`, `ENOSPC`, or “No space left on device”, run `df -h` first and
identify the filesystem that is full. Report available space and mount point
before proposing recovery.

If space is insufficient, tell the owner before cleanup. Cleanup is limited to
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
| `state=ready`, liveness `exited` | Continue the original task with `orca orchestration send --to dispatch:<id>` | Read recent output first; do not start a duplicate or repeat completed work. |
| Failed start with `terminalState=reclaimable` | Run `orca orchestration worker-release --dispatch <id>` first | Confirm the failed start and ownership; follow `release_pending` / `release_unknown` receipts exactly. Never substitute `terminal close`. |
| Failed start, resources released, cause changed | Retry the **same Task** with `worker-start --retry-of` | Use the newest failed Dispatch and repeat the original placement and agent. |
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

After the failure cause changes, retry the same Task:

```sh
orca orchestration worker-start \
  --task <same-task-id> \
  --retry-of <newest-failed-dispatch-id> \
  --worktree <same-placement> \
  --agent <same-agent> \
  --environment local
```

`--retry-of` requires `--task` and does not inherit placement. Repeat the
original worktree selector and agent; do not silently move the work. A retry
against an unchanged cause is not recovery.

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
