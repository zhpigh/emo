# Plugin installation and lifecycle

## Local commands

```sh
emo plugin list
emo plugin info feishu
emo plugin install ./target/plugin-packages/feishu
emo-daemon stop
emo plugin enable feishu
# stop the daemon again before either mutation
emo plugin disable feishu
emo plugin remove feishu
```

All commands accept global `--home <path>` or `EMO_HOME`.

| Command | Safety behavior |
| --- | --- |
| `list` | Revalidates every installed manifest and executable; one corrupt package fails the listing rather than being silently ignored |
| `info` | Revalidates one package and prints its manifest plus effective enabled state |
| `install <local-dir>` | Copies only `plugin.json` and the declared entrypoint into a staging directory, revalidates, then atomically renames; installs disabled |
| `enable <id>` | Requires the daemon lock, proving the daemon and its plugin children are stopped; creates the enabled marker |
| `disable <id>` | Requires the daemon lock, proving the daemon and its plugin children are stopped; removes a regular enabled marker, or quarantines a malformed marker without deleting its contents |
| `remove <id>` | Requires a disabled plugin and the daemon lock, then removes the package directory |

There is no network install source. A package cannot supply an installer,
post-install hook, shell command, URL, or lifecycle script.

## Restart semantics, not hot reload

The first slice deliberately uses restart-based configuration:

1. Install packages while the daemon may run; they start disabled.
2. Stop `emo-daemon` before changing enabled state or removing a package.
3. Enable, disable, or remove packages as needed. The CLI takes the same
   exclusive daemon lock while changing state, which prevents a concurrent
   daemon start from racing the mutation.
4. Start `emo-daemon` so it reconstructs the enabled channel set.

The daemon takes that exclusive lock **before** it discovers enabled plugins
and holds it through channel construction and startup. Discovery therefore
runs under the lock, not before it: a concurrent `emo plugin enable|disable|
remove` either completes before the daemon owns the home or fails because the
daemon already owns it. The daemon can never observe a half-applied plugin
state, and it never discovers plugins before it owns the home.

`emo plugin enable`, `emo plugin disable`, and `emo plugin remove` fail if the
daemon is running. They never change an enabled marker or unlink an executable
from under a live plugin process. A running process is stopped and joined by
daemon shutdown before the lock is released.

A non-regular `enabled` marker is never treated as enabled and does not prevent
daemon startup or package inspection. Run `emo plugin disable <id>` while the
daemon is stopped to quarantine it as `.enabled.malformed-*`; emo renames the
marker rather than recursively deleting operator-controlled content or following
a symlink. Inspect or move the quarantined content yourself before retrying
`emo plugin enable <id>` or `emo plugin remove <id>`.

Hot reload is not implemented. Adding it later requires an IPC command that
quiesces sends, stops and joins the old child, validates the new package, and
only then publishes the replacement. File watching alone is not sufficient.

## Lazy startup and shutdown

- `PluginManager::enabled_channels` validates only enabled channel packages and
  constructs channel objects but does not spawn processes. Disabled packages
  and valid enabled Harness plugins cannot block channel construction.
- `PluginChannel::connect` revalidates the package and required credentials but
  does not spawn. The first `next_event` or `send_text` request spawns the child.
- Process existence and platform connectivity are separate. A newly spawned
  child is not reported as connected. Channel protocol v2 reports explicit
  connectivity for idle polls; legacy v1 null polls fail closed as non-connected.
  A validated inbound event or successful send confirms connectivity, while
  errors, child exit, and shutdown clear it.
- A disabled plugin has no child process and no significant retained runtime
  memory.
- Shutdown first interrupts in-flight I/O, then sends a best-effort `shutdown`
  frame, terminates, and joins the child within a bounded interval. If the
  request lock is stuck, an independent child handle still enforces termination
  before daemon lock release. The host never force-kills unrelated processes.
- Harness plugins are one-shot processes for a single setup plan and are
  stopped after the response.

## Failure handling

| Condition | Result |
| --- | --- |
| Incompatible manifest/API/protocol/core version | Rejected before install or spawn |
| SHA-256 mismatch or modified installed executable | Rejected before install, listing, or spawn |
| Symlinked, non-regular, or reserved-root entrypoint | Rejected |
| Duplicate installed id | Rejected; existing package is not overwritten |
| Missing required credential variable | Terminal runtime failure with the variable name only; no value is logged |
| Invalid credential/config response | Terminal runtime failure; child stopped and channel remains non-connected |
| `connect_failed` response | Channel remains non-connected; bounded exponential-backoff retry |
| Oversized request | Request fails before spawn/write; an existing child is left healthy |
| Oversized or malformed response | Child is stopped; caller receives a generic error |
| Timeout or malformed response | Child is stopped; caller receives a generic error. A malformed inbound message restarts the channel pump instead of terminating it |
| Child crash | Isolated from daemon and other plugins; bounded restart budget applies |
| Validation or spawn failure | Charged before validation/spawn; permanent package failures are terminal |
| Repeated restart beyond budget | Channel fails closed until the daemon restarts after any needed repair |
| Duplicate inbound message id after daemon acceptance | Dropped by host-side bounded deduplication |
| Inbound message rejected by the daemon | Id remains unacknowledged and is retryable on platform redelivery |
| Malformed enabled marker (directory, symlink, or other non-regular file) | Package fails closed as disabled; startup, `list`, and `info` remain available. Explicit `disable` quarantines the marker by rename, preserving its contents or symlink target; `enable` and `remove` require recovery first |
| Enable/disable/remove while daemon runs | Rejected by the daemon lock |

Requests are serialized per plugin, providing backpressure instead of an
unbounded queue. The daemon's existing size, rate, and destination policies
remain in force. The v1 host caps frames at 2 MiB, including the newline, and
charges every startup validation/spawn attempt plus bounded channel-operation
failure to three attempts within a 60-second window. Retries use exponential
backoff from 100 ms, capped at 1 second. Permanent package and credential
failures become terminal immediately rather than rehashing or respawning.

### Staged adapters

The adapters the frozen base loaded from the environment remain independently
buildable and tested, but this slice does not yet ship runtime plugin wrappers
for them. If their legacy environment configuration is present, `emo-daemon`
emits a value-free migration warning and does not load a static fallback.
Install and enable a reviewed plugin wrapper once one is available; do not infer
runtime support from the presence of the adapter crate.

The staged set is one shared table (`STAGED_CHANNEL_ADAPTERS` in
`emo-plugin-host`), so the diagnostic cannot drift from the adapters the base
used to load:

| Channel | Configuration variables |
| --- | --- |
| `dingtalk` | `EMO_DINGTALK_CLIENT_ID`, `EMO_DINGTALK_CLIENT_SECRET`, `EMO_DINGTALK_ROBOT_CODE` |
| `discord` | `EMO_DISCORD_BOT_TOKEN`, `EMO_DISCORD_MESSAGE_CONTENT` |
| `qq` | `EMO_QQ_APP_ID`, `EMO_QQ_CLIENT_SECRET` |
| `slack` | `EMO_SLACK_APP_TOKEN`, `EMO_SLACK_BOT_TOKEN` |
| `telegram` | `EMO_TELEGRAM_BOT_TOKEN` |
| `viber` | `EMO_VIBER_BOT_TOKEN`, `EMO_VIBER_SENDER_NAME`, `EMO_VIBER_ALLOWED_RECEIVERS` |
| `googlechat` | `EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE`, `EMO_GOOGLE_CHAT_SPACES` |
| `matrix` | `EMO_MATRIX_ACCESS_TOKEN`, `EMO_MATRIX_HOMESERVER`, `EMO_MATRIX_ROOMS` |
| `mastodon` | `EMO_MASTODON_BASE_URL`, `EMO_MASTODON_ACCESS_TOKEN` |
| `messenger` | `EMO_MESSENGER_PAGE_ACCESS_TOKEN`, `EMO_MESSENGER_PAGE_ID` |
| `wechat` | `EMO_WECHAT_DESKTOP`, `EMO_WECHAT_DESKTOP_APP_PATH` |

The warning is emitted once per configured staged adapter that no enabled
plugin already provides. Feishu and WeCom are absent from the table on purpose:
both ship a runtime plugin wrapper, so they never need a staged-adapter
warning.

## Installation rollback

Installation uses a sibling staging directory and never exposes a partially
copied package. Validation after copying must reproduce the source manifest
exactly. On any failure the staging directory is removed and no target package
is published. Because an existing id is rejected rather than replaced,
rollback never needs to overwrite a working installation. Upgrade is future
work and should use a staged generation plus explicit rollback.
